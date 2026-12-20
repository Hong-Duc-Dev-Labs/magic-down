use crate::i18n::{Locale, TextKey, tr};
use crate::icons::AppIcon;
use gpui::{App, Hsla, Rgba, WindowAppearance, hsla, rgb};
use gpui_component::ThemeMode as ComponentThemeMode;
use magicdown_protocol::{DownloadCategory, DownloadStatus, ThemeMode};
use std::borrow::Cow;
use std::time::{SystemTime, UNIX_EPOCH};

pub const FONT_UI: &str = "Geist";
pub const FONT_MONO: &str = "Geist Mono";

/// One step of the type scale: font size and line box, both in logical px.
///
/// gpui's default leading is 1.618 (prose leading), which made 12 px data float in a 19.4 px
/// box; every token fixes its own line height so dense rows and popups align predictably.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TypeToken {
    pub size: f32,
    pub line_height: f32,
}

/// Type scale. Roles, not literals:
/// - `CAPTION` 11/16: column headers, group labels, counts, chips, status bar.
/// - `BODY` 12/18: metadata, table cells, form values, buttons.
/// - `BODY_STRONG` 13/18: filenames (list rows and every popup), nav items, dialog titles.
/// - `TITLE` 16/22: the completion headline and modal titles; outranks any filename.
/// - `DISPLAY` 18/25: the section heading above the download table.
///
/// Leading stays >= 1.35 so stacked Vietnamese diacritics never clip.
pub mod type_scale {
    use super::TypeToken;
    pub const CAPTION: TypeToken = TypeToken {
        size: 11.0,
        line_height: 16.0,
    };
    pub const BODY: TypeToken = TypeToken {
        size: 12.0,
        line_height: 18.0,
    };
    pub const BODY_STRONG: TypeToken = TypeToken {
        size: 13.0,
        line_height: 18.0,
    };
    pub const TITLE: TypeToken = TypeToken {
        size: 16.0,
        line_height: 22.0,
    };
    pub const DISPLAY: TypeToken = TypeToken {
        size: 18.0,
        line_height: 25.0,
    };
}

/// Applies the type-scale tokens to any styled element.
pub trait TypographyExt: gpui::Styled + Sized {
    fn type_token(self, token: TypeToken) -> Self {
        self.text_size(gpui::px(token.size))
            .line_height(gpui::px(token.line_height))
    }
    fn type_caption(self) -> Self {
        self.type_token(type_scale::CAPTION)
    }
    fn type_body(self) -> Self {
        self.type_token(type_scale::BODY)
    }
    fn type_body_strong(self) -> Self {
        self.type_token(type_scale::BODY_STRONG)
    }
    fn type_title(self) -> Self {
        self.type_token(type_scale::TITLE)
    }
    fn type_display(self) -> Self {
        self.type_token(type_scale::DISPLAY)
    }
}

impl<E: gpui::Styled> TypographyExt for E {}

/// Registers bundled Geist & Geist Mono variable TTF fonts into GPUI's text system.
pub fn register_bundled_fonts(cx: &mut App) {
    let _ = cx.text_system().add_fonts(vec![
        Cow::Borrowed(include_bytes!("../assets/fonts/Geist.ttf")),
        Cow::Borrowed(include_bytes!("../assets/fonts/GeistMono.ttf")),
    ]);
}

/// Catppuccin design tokens: Mocha for dark, Latte for light.
///
/// Every field starts from a Catppuccin color (https://catppuccin.com/palette/):
/// `bg`=base, `sidebar`=mantle, `surface`=surface0, `surface_elevated`=surface1,
/// `border`=surface1, `border_subtle`=surface0, `accent`=mauve, `accent_hover`=lavender
/// (Mocha) / blue (Latte, darkened for on-accent AA), `ok`=green, `warn`=peach,
/// `cyan`=sky (Mocha) / teal (Latte), `track`=surface0 (Mocha) / surface1 (Latte).
/// Text levels (`text` > `text_secondary` > `text_muted`) are AA-corrected where the raw
/// Latte/Mocha values fall under 4.5:1 on `surface_elevated` or composited selected rows;
/// Latte keeps three distinct levels instead of aliasing muted to secondary.
/// `accent_text`=readable accent foreground (Mocha lavender / latte violet-800, >= 4.5:1 on
/// every surface), `danger` is likewise lifted/darkened for small text on every surface.
///
/// `on_accent` is the foreground for filled accent/status surfaces: crust on Mocha, base on
/// Latte (Latte crust measures 4.09:1 on Latte mauve, under the 4.5:1 floor).
/// `ok_text` / `warn_text` / `cyan_text` are those hues blended toward `text` when the raw
/// Catppuccin color fails 4.5:1 against the darkest surface (`surface_elevated`).
#[derive(Debug, Clone, Copy)]
pub struct AppPalette {
    pub bg: Hsla,
    pub sidebar: Hsla,
    pub surface: Hsla,
    pub surface_elevated: Hsla,
    pub surface_hover: Hsla,
    pub surface_selected: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub text: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    /// Accent-colored text and icons: clears 4.5:1 on `bg`, `sidebar`, `surface` and
    /// `surface_elevated` in both flavors (unlike `accent_hover`, which is tuned as a fill).
    pub accent_text: Hsla,
    pub accent_soft: Hsla,
    /// Focus indicator (WCAG 2.4.7 / 1.4.11): >= 3:1 against every surface a control can
    /// sit on (`bg`, `surface`, `surface_elevated`, `sidebar`). Drawn as a 2 px outer ring,
    /// so it never changes the control's layout box.
    pub focus_ring: Hsla,
    pub ok: Hsla,
    pub ok_soft: Hsla,
    pub cyan: Hsla,
    pub warn: Hsla,
    pub danger: Hsla,
    pub track: Hsla,
    /// Foreground drawn on filled accent/danger/status surfaces (Catppuccin crust or base).
    pub on_accent: Hsla,
    /// WCAG-corrected status hues for chip text and small status icons (>= 4.5:1 on `bg`).
    pub ok_text: Hsla,
    pub warn_text: Hsla,
    pub cyan_text: Hsla,
}

/// Windows system colors (`GetSysColor`, as 0xRRGGBB) read while high contrast is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemColors {
    pub window: u32,
    pub window_text: u32,
    pub highlight: u32,
    pub highlight_text: u32,
    pub gray_text: u32,
    pub button_face: u32,
    pub hot_light: u32,
}

/// Minimum contrast for normal text (WCAG 2.1 AA).
const TEXT_CONTRAST: f32 = 4.5;

impl AppPalette {
    /// Palette for an already-resolved theme preference (`System` never reaches this).
    pub fn for_mode(mode: ThemeMode) -> Self {
        match mode {
            ThemeMode::Light => Self::light(),
            ThemeMode::Dark | ThemeMode::System => Self::dark(),
        }
    }

    /// Palette for the persisted preference, resolving `System` from the window appearance so the
    /// app palette and gpui-component's theme always agree.
    pub fn for_setting(mode: ThemeMode, appearance: WindowAppearance) -> Self {
        Self::for_mode(effective_theme_mode(mode, appearance))
    }

    /// What every view paints with: the Windows high-contrast system colors while high contrast
    /// is on (whatever the theme setting), otherwise the Catppuccin flavor for the setting.
    pub fn resolve(mode: ThemeMode, appearance: WindowAppearance) -> Self {
        match crate::platform::high_contrast_colors() {
            Some(system) => Self::high_contrast(system),
            None => Self::for_setting(mode, appearance),
        }
    }

    /// High-contrast palette built only from system colors: text/background from
    /// `COLOR_WINDOWTEXT`/`COLOR_WINDOW`, selection and accents from `COLOR_HIGHLIGHT` with
    /// `COLOR_HIGHLIGHTTEXT` on top, links from `COLOR_HOTLIGHT`, and opaque `WINDOWTEXT` borders
    /// (the Catppuccin borders are ~1.2:1). Status hues collapse to window text, as Windows'
    /// own high-contrast rules ask; icons still tell statuses apart.
    pub fn high_contrast(system: SystemColors) -> Self {
        let bg: Hsla = rgb(system.window).into();
        let text: Hsla = rgb(system.window_text).into();
        let highlight: Hsla = rgb(system.highlight).into();
        let highlight_text: Hsla = rgb(system.highlight_text).into();
        let link: Hsla = rgb(system.hot_light).into();
        let face: Hsla = rgb(system.button_face).into();
        Self {
            bg,
            sidebar: bg,
            surface: bg,
            surface_elevated: face,
            surface_hover: highlight.opacity(0.25),
            surface_selected: highlight.opacity(0.45),
            border: text,
            border_subtle: text,
            text,
            text_secondary: text,
            text_muted: text,
            accent: highlight,
            accent_hover: link,
            accent_text: link,
            accent_soft: highlight.opacity(0.25),
            // Custom system highlights may be too close to the window background.
            focus_ring: readable(highlight, bg, text, 3.0),
            ok: highlight,
            ok_soft: highlight.opacity(0.25),
            cyan: highlight,
            warn: highlight,
            danger: highlight,
            track: rgb(system.gray_text).into(),
            on_accent: highlight_text,
            ok_text: text,
            warn_text: text,
            cyan_text: text,
        }
    }

    /// Catppuccin Mocha.
    pub fn dark() -> Self {
        let bg: Hsla = rgb(0x1e1e2e).into(); // base
        let text: Hsla = rgb(0xcdd6f4).into(); // text
        let mauve: Hsla = rgb(0xcba6f7).into(); // mauve
        let green: Hsla = rgb(0xa6e3a1).into(); // green
        let peach: Hsla = rgb(0xfab387).into(); // peach
        let sky: Hsla = rgb(0x89dceb).into(); // sky
        Self {
            bg,
            sidebar: rgb(0x181825).into(),          // mantle
            surface: rgb(0x313244).into(),          // surface0
            surface_elevated: rgb(0x45475a).into(), // surface1
            surface_hover: tint(0x6c7086, 0.10),    // overlay0
            // Kept low enough that muted text clears AA on a selected row of `surface`.
            surface_selected: mauve.opacity(0.12),
            border: rgb(0x45475a).into(),        // surface1
            border_subtle: rgb(0x313244).into(), // surface0
            text,
            text_secondary: rgb(0xbac2de).into(), // subtext1
            // Lifted from subtext0 so muted text clears 4.5:1 on surface1 and selected rows
            // while staying visibly dimmer than subtext1.
            text_muted: rgb(0xb1b8d1).into(),
            accent: mauve,
            accent_hover: rgb(0xb4befe).into(), // lavender
            accent_text: rgb(0xb4befe).into(),  // lavender (7.03:1 on surface, 5.10 on elevated)
            accent_soft: mauve.opacity(0.16),
            focus_ring: mauve,
            ok: green,
            ok_soft: green.opacity(0.14),
            cyan: sky,
            warn: peach,
            // Red lifted for small text on surface1/selected rows (AA 4.5:1).
            danger: rgb(0xf7a8be).into(),
            track: rgb(0x313244).into(),     // surface0
            on_accent: rgb(0x11111b).into(), // crust
            ok_text: readable(green, bg, text, TEXT_CONTRAST),
            warn_text: readable(peach, bg, text, TEXT_CONTRAST),
            cyan_text: readable(sky, bg, text, TEXT_CONTRAST),
        }
    }

    /// Catppuccin Latte, darkened where needed so every text token clears AA 4.5:1 on the
    /// darkest Latte surface (`surface_elevated`) and on selected rows, with a distinct
    /// text > secondary > muted hierarchy.
    pub fn light() -> Self {
        let bg: Hsla = rgb(0xeff1f5).into(); // base
        let surface_elevated: Hsla = rgb(0xbcc0cc).into(); // surface1 (worst text surface)
        let text: Hsla = rgb(0x34374d).into(); // text, darkened from 4c4f69 for AA on surface1
        let text_secondary: Hsla = rgb(0x40435a).into(); // subtext1-derived, AA on surface1
        let text_muted: Hsla = rgb(0x494c63).into(); // distinct muted level, AA on surface1
        let mauve: Hsla = rgb(0x8839ef).into(); // mauve
        let green: Hsla = rgb(0x40a02b).into(); // green
        let peach: Hsla = rgb(0xfe640b).into(); // peach
        let teal: Hsla = rgb(0x179299).into(); // teal
        Self {
            bg,
            sidebar: rgb(0xe6e9ef).into(),          // mantle
            surface: rgb(0xccd0da).into(),          // surface0
            surface_elevated,
            surface_hover: tint(0x9ca0b0, 0.12),    // overlay0
            // Kept low enough that muted text clears AA on a selected row of `surface`.
            surface_selected: mauve.opacity(0.12),
            border: rgb(0xbcc0cc).into(),        // surface1
            border_subtle: rgb(0xccd0da).into(), // surface0
            text,
            text_secondary,
            text_muted,
            accent: mauve,
            // Blue darkened so `on_accent` clears 4.5:1 on the hovered primary button.
            accent_hover: rgb(0x1a5de0).into(),
            // violet-800: clears 4.5:1 on every Latte surface, including surface_elevated.
            accent_text: rgb(0x5b21b6).into(),
            accent_soft: mauve.opacity(0.16),
            // Latte mauve is only 2.98:1 on surface1; violet-700 clears 3:1 on every surface.
            focus_ring: rgb(0x6d28d9).into(),
            ok: green,
            ok_soft: green.opacity(0.14),
            cyan: teal,
            warn: peach,
            // Crimson darkened: red is small text on surfaces and a filled destructive button.
            danger: rgb(0x921f41).into(),
            track: rgb(0xbcc0cc).into(),     // surface1
            on_accent: rgb(0xeff1f5).into(), // base (4.79:1 on mauve)
            // Status text must clear AA on the worst surface too (rows/modals sit on
            // surface/surface_elevated, not only base).
            ok_text: readable(green, surface_elevated, text, TEXT_CONTRAST + 0.1),
            warn_text: readable(peach, surface_elevated, text, TEXT_CONTRAST + 0.1),
            cyan_text: readable(teal, surface_elevated, text, TEXT_CONTRAST + 0.1),
        }
    }

    /// Pseudo-black backdrop behind modal dialogs: crust on Mocha, text on Latte.
    pub fn scrim(&self) -> Hsla {
        if self.is_dark() {
            self.on_accent.opacity(0.72)
        } else {
            self.text.opacity(0.45)
        }
    }

    pub fn is_dark(&self) -> bool {
        self.bg.l < 0.5
    }

    /// Secondary/meta text drawn directly on `surface` (popup cards, headers): Catppuccin
    /// `subtext1` is only 4.05:1 on Latte surface0, so light uses `text` (5.17:1) while dark
    /// keeps `text_secondary` (7.10:1). Both are existing palette tokens, never a new hex.
    pub fn readable_secondary(&self) -> Hsla {
        if self.is_dark() {
            self.text_secondary
        } else {
            self.text
        }
    }

    /// Disabled filled-button background: the neutral surface, never a washed-out accent.
    pub fn disabled_bg(&self) -> Hsla {
        self.surface
    }

    /// Disabled filled-button foreground: readable on [`Self::disabled_bg`] without opacity.
    pub fn disabled_fg(&self) -> Hsla {
        self.readable_secondary()
    }
}

/// Opaque Catppuccin hex at the given alpha.
fn tint(hex: u32, alpha: f32) -> Hsla {
    Hsla::from(rgb(hex)).opacity(alpha)
}

/// WCAG 2.1 relative luminance of an sRGB color (alpha ignored).
pub fn relative_luminance(color: Hsla) -> f32 {
    fn channel(value: f32) -> f32 {
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    }
    let srgb = Rgba::from(color);
    0.2126 * channel(srgb.r) + 0.7152 * channel(srgb.g) + 0.0722 * channel(srgb.b)
}

/// WCAG 2.1 contrast ratio between two opaque colors (range 1.0..=21.0).
pub fn contrast_ratio(a: Hsla, b: Hsla) -> f32 {
    let (a, b) = (relative_luminance(a), relative_luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Blends `fg` toward `anchor` until it clears `min_ratio` against `bg`.
///
/// Catppuccin Latte's green, peach and teal are mid-luminance and miss 4.5:1 on base; status
/// text keeps the hue but darkens toward the flavor's `text` color only as far as needed.
fn readable(fg: Hsla, bg: Hsla, anchor: Hsla, min_ratio: f32) -> Hsla {
    if contrast_ratio(fg, bg) >= min_ratio {
        return fg;
    }
    let (from, to) = (Rgba::from(fg), Rgba::from(anchor));
    for step in 1..=32 {
        let t = step as f32 / 32.0;
        let candidate = Hsla::from(Rgba {
            r: from.r + (to.r - from.r) * t,
            g: from.g + (to.g - from.g) * t,
            b: from.b + (to.b - from.b) * t,
            a: 1.0,
        });
        if contrast_ratio(candidate, bg) >= min_ratio {
            return candidate;
        }
    }
    anchor
}

/// Resolves the persisted theme preference against the live window appearance.
///
/// `ThemeMode::System` must follow Windows; mapping it to dark unconditionally is what made
/// gpui-component inputs invisible on a light Windows with the app's dark theme.
pub fn effective_theme_mode(mode: ThemeMode, appearance: WindowAppearance) -> ThemeMode {
    match mode {
        ThemeMode::Light => ThemeMode::Light,
        ThemeMode::Dark => ThemeMode::Dark,
        ThemeMode::System => match appearance {
            WindowAppearance::Light | WindowAppearance::VibrantLight => ThemeMode::Light,
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ThemeMode::Dark,
        },
    }
}

/// gpui-component's mode for the persisted preference, so `Theme::change` and [`AppPalette`]
/// can never drift apart.
pub fn component_theme_mode(mode: ThemeMode, appearance: WindowAppearance) -> ComponentThemeMode {
    match effective_theme_mode(mode, appearance) {
        ThemeMode::Light => ComponentThemeMode::Light,
        ThemeMode::Dark | ThemeMode::System => ComponentThemeMode::Dark,
    }
}

/// Cache key for the gpui-component theme.
///
/// The system colors are part of the key on purpose: `(mode, high_contrast)` alone would treat
/// every dark high-contrast scheme (Night sky, Aquatic, …) as already applied, leaving inputs
/// and checkboxes painted with the previous scheme's colors while the views repaint.
pub fn component_theme_key(
    mode: ThemeMode,
    appearance: WindowAppearance,
    system: Option<SystemColors>,
) -> (ComponentThemeMode, Option<SystemColors>) {
    let target = match system {
        // High contrast: follow the system background's lightness, not the app setting.
        Some(system) => {
            if AppPalette::high_contrast(system).is_dark() {
                ComponentThemeMode::Dark
            } else {
                ComponentThemeMode::Light
            }
        }
        None => component_theme_mode(mode, appearance),
    };
    (target, system)
}

/// gpui-component's widget colors for a [`AppPalette`].
///
/// `Theme::change` resets its colors to the bundled shadcn greys, so every control (inputs,
/// dropdowns, checkboxes, radio, tabs, lists, tables, scrollbars, dialogs, buttons) is remapped
/// onto the Catppuccin tokens right after the mode change.
pub fn component_theme(palette: AppPalette) -> gpui_component::ThemeColor {
    use gpui_component::ThemeColor;
    let transparent = hsla(0., 0., 0., 0.);
    ThemeColor {
        accent: palette.accent_soft,
        accent_foreground: palette.text,
        accordion: palette.surface,
        accordion_hover: palette.surface_hover,
        background: palette.bg,
        border: palette.border,
        group_box: palette.surface,
        group_box_foreground: palette.text,
        caret: palette.accent,
        chart_1: palette.accent,
        chart_2: palette.cyan_text,
        chart_3: palette.ok_text,
        chart_4: palette.warn_text,
        chart_5: palette.danger,
        danger: palette.danger,
        danger_active: palette.danger.opacity(0.8),
        danger_foreground: palette.on_accent,
        danger_hover: palette.danger.opacity(0.9),
        description_list_label: palette.surface,
        description_list_label_foreground: palette.text_secondary,
        drag_border: palette.accent,
        drop_target: palette.accent_soft,
        foreground: palette.text,
        info: palette.cyan_text,
        info_active: palette.cyan_text.opacity(0.8),
        info_foreground: palette.on_accent,
        info_hover: palette.cyan_text.opacity(0.9),
        input: palette.border,
        link: palette.accent_text,
        link_active: palette.accent_text,
        link_hover: palette.accent_text,
        list: palette.bg,
        list_active: palette.surface_selected,
        list_active_border: palette.accent,
        list_even: palette.surface.opacity(0.5),
        list_head: palette.surface,
        list_hover: palette.surface_hover,
        muted: palette.surface,
        // Placeholders (`Input` uses muted_foreground on `background`/`bg`): subtext1 clears
        // 4.5:1 in both flavors while text_muted sits at 4.37:1 on Latte base.
        muted_foreground: palette.text_secondary,
        popover: palette.surface_elevated,
        popover_foreground: palette.text,
        primary: palette.accent,
        primary_active: palette.accent_hover,
        primary_foreground: palette.on_accent,
        primary_hover: palette.accent_hover,
        progress_bar: palette.accent,
        ring: palette.focus_ring,
        scrollbar: transparent,
        scrollbar_thumb: palette.text_muted.opacity(0.55),
        scrollbar_thumb_hover: palette.text_muted,
        secondary: palette.surface,
        secondary_active: palette.surface_elevated,
        secondary_foreground: palette.text,
        secondary_hover: palette.surface_elevated,
        selection: palette.accent.opacity(0.28),
        sidebar: palette.sidebar,
        sidebar_accent: palette.surface_selected,
        sidebar_accent_foreground: palette.text,
        sidebar_border: palette.border,
        sidebar_foreground: palette.text_secondary,
        sidebar_primary: palette.accent,
        sidebar_primary_foreground: palette.on_accent,
        skeleton: palette.surface_elevated,
        slider_bar: palette.accent,
        slider_thumb: palette.bg,
        success: palette.ok_text,
        success_foreground: palette.on_accent,
        success_hover: palette.ok_text.opacity(0.9),
        success_active: palette.ok_text.opacity(0.8),
        bullish: palette.ok,
        bearish: palette.danger,
        switch: palette.surface_elevated,
        switch_thumb: palette.bg,
        tab: transparent,
        tab_active: palette.surface,
        tab_active_foreground: palette.text,
        tab_bar: palette.surface,
        tab_bar_segmented: palette.surface_elevated,
        tab_foreground: palette.text_secondary,
        table: palette.bg,
        table_active: palette.surface_selected,
        table_active_border: palette.accent,
        table_even: palette.surface.opacity(0.5),
        table_head: palette.surface,
        table_head_foreground: palette.text_secondary,
        table_hover: palette.surface_hover,
        table_row_border: palette.border,
        title_bar: palette.sidebar,
        title_bar_border: palette.border,
        tiles: palette.surface,
        warning: palette.warn_text,
        warning_active: palette.warn_text.opacity(0.8),
        warning_hover: palette.warn_text.opacity(0.9),
        warning_foreground: palette.on_accent,
        overlay: palette.scrim(),
        window_border: palette.border,
        red: palette.danger,
        red_light: palette.danger.opacity(0.35),
        green: palette.ok,
        green_light: palette.ok.opacity(0.35),
        blue: palette.accent_hover,
        blue_light: palette.accent_hover.opacity(0.35),
        yellow: palette.warn,
        yellow_light: palette.warn.opacity(0.35),
        magenta: palette.accent,
        magenta_light: palette.accent.opacity(0.35),
        cyan: palette.cyan,
        cyan_light: palette.cyan.opacity(0.35),
    }
}

/// Pushes [`component_theme`] into gpui-component's global theme. Must run after `Theme::change`,
/// which otherwise restores the default grey palette.
pub fn apply_component_theme(palette: AppPalette, cx: &mut App) {
    let theme = gpui_component::Theme::global_mut(cx);
    theme.colors = component_theme(palette);
    // Scrollbars (sidebar, lists, settings) appear on hover instead of always or only while
    // scrolling, so a scrollable region is discoverable without adding permanent chrome.
    theme.scrollbar_show = gpui_component::scroll::ScrollbarShow::Hover;
}

/// Clamped progress fraction, `None` when the total size is unknown (indeterminate bar).
///
/// The fraction is never fabricated from `downloaded_bytes` alone: a server that sent no
/// Content-Length must not render as a permanent 0%.
pub fn progress_fraction(downloaded_bytes: u64, total_bytes: Option<u64>) -> Option<f32> {
    match total_bytes {
        Some(total) if total > 0 => {
            Some((downloaded_bytes as f64 / total as f64).clamp(0.0, 1.0) as f32)
        }
        _ => None,
    }
}

/// The single percent formatter for the list, progress card and inspector.
///
/// Rounding rule: **floor to one decimal, computed from integer bytes**, and never `100.0%`
/// before completion (an unfinished transfer caps at `99.9%`, so a merging or 99.95% row can
/// never read as done). A completed download is exactly `100.0%`, even when the total was never
/// known. An unknown or zero total on an unfinished download is `"—"`.
pub fn format_percent(downloaded_bytes: u64, total_bytes: Option<u64>, completed: bool) -> String {
    if completed {
        return "100.0%".to_string();
    }
    match total_bytes {
        Some(total) if total > 0 => {
            let permille = (downloaded_bytes as u128 * 1000 / total as u128).min(999) as u64;
            format!("{}.{}%", permille / 10, permille % 10)
        }
        _ => "—".to_string(),
    }
}

/// Size column: the known total, or `"—"` — never the downloaded byte count.
pub fn format_total_size(total_bytes: Option<u64>) -> String {
    total_bytes
        .map(format_bytes)
        .unwrap_or_else(|| "—".to_string())
}

/// Progress subline: `"downloaded / total"`, or downloaded bytes alone when the total is unknown.
pub fn format_progress_bytes(downloaded_bytes: u64, total_bytes: Option<u64>) -> String {
    match total_bytes {
        Some(total) => format!(
            "{} / {}",
            format_bytes(downloaded_bytes),
            format_bytes(total)
        ),
        None => format_bytes(downloaded_bytes),
    }
}

/// Catppuccin accent sequence for multi-segment File Map and per-connection progress bars.
pub fn prism_segment_color(index: u8, palette: AppPalette) -> Hsla {
    let spectrum = [
        palette.accent,
        palette.cyan_text,
        palette.ok_text,
        palette.warn_text,
        palette.accent_hover,
        palette.danger,
        palette.text_secondary,
        palette.cyan,
    ];
    spectrum[index as usize % spectrum.len()]
}

/// Category icon + Catppuccin accent tint for file-type tiles and sidebar items.
pub fn category_visual(
    cat: DownloadCategory,
    palette: AppPalette,
) -> (AppIcon, Hsla, Hsla, &'static str) {
    match cat {
        DownloadCategory::Videos => (
            AppIcon::Video,
            palette.accent,
            palette.accent_soft,
            "Videos",
        ),
        DownloadCategory::Music => (
            AppIcon::MusicNote,
            palette.danger,
            palette.danger.opacity(0.15),
            "Music",
        ),
        DownloadCategory::Documents => (
            AppIcon::BookOpen,
            palette.accent_text,
            palette.accent_text.opacity(0.15),
            "Documents",
        ),
        DownloadCategory::Archives => (
            AppIcon::Archive,
            palette.warn_text,
            palette.warn.opacity(0.15),
            "Compressed",
        ),
        DownloadCategory::Programs => (
            AppIcon::SquareTerminal,
            palette.ok_text,
            palette.ok.opacity(0.15),
            "Programs",
        ),
        DownloadCategory::Other => (
            AppIcon::File,
            palette.text_muted,
            palette.text_muted.opacity(0.13),
            "Other",
        ),
    }
}

/// Status icon + semantic color + clean display label.
pub fn status_visual(status: DownloadStatus, palette: AppPalette) -> (AppIcon, Hsla, &'static str) {
    match status {
        DownloadStatus::Downloading => (AppIcon::ArrowDown, palette.accent_text, "Downloading"),
        DownloadStatus::Probing => (AppIcon::LoaderCircle, palette.cyan_text, "Connecting"),
        DownloadStatus::Merging => (AppIcon::LoaderCircle, palette.cyan_text, "Finalizing"),
        DownloadStatus::Queued => (AppIcon::Calendar, palette.text_muted, "Queued"),
        DownloadStatus::Paused => (AppIcon::Minus, palette.warn_text, "Paused"),
        DownloadStatus::Completed => (AppIcon::CircleCheck, palette.ok_text, "Completed"),
        DownloadStatus::Failed => (AppIcon::TriangleAlert, palette.danger, "Failed"),
        DownloadStatus::Cancelled => (AppIcon::CircleX, palette.text_muted, "Cancelled"),
    }
}

pub fn category_label(locale: Locale, cat: DownloadCategory) -> &'static str {
    let key = match cat {
        DownloadCategory::Videos => TextKey::CatVideos,
        DownloadCategory::Music => TextKey::CatMusic,
        DownloadCategory::Documents => TextKey::CatDocuments,
        DownloadCategory::Archives => TextKey::CatArchives,
        DownloadCategory::Programs => TextKey::CatPrograms,
        DownloadCategory::Other => TextKey::CatOther,
    };
    tr(locale, key)
}

pub fn status_label(locale: Locale, status: DownloadStatus) -> &'static str {
    let key = match status {
        DownloadStatus::Downloading => TextKey::StatusDownloading,
        DownloadStatus::Probing => TextKey::StatusConnecting,
        DownloadStatus::Merging => TextKey::StatusFinalizing,
        DownloadStatus::Queued => TextKey::StatusQueued,
        DownloadStatus::Paused => TextKey::StatusPaused,
        DownloadStatus::Completed => TextKey::StatusCompleted,
        DownloadStatus::Failed => TextKey::StatusFailed,
        DownloadStatus::Cancelled => TextKey::StatusCancelled,
    };
    tr(locale, key)
}

pub fn extract_domain(url: &str) -> String {
    let without_scheme = url.split_once("://").map(|(_, rest)| rest).unwrap_or(url);
    let host_port = without_scheme.split('/').next().unwrap_or(without_scheme);
    let host = host_port.split(':').next().unwrap_or(host_port);
    if host.is_empty() {
        "direct".to_string()
    } else {
        host.to_string()
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else {
        format!("{:.2} GB", b / GB)
    }
}

pub fn format_speed(bps: u64) -> String {
    if bps == 0 {
        return "0 B/s".to_string();
    }
    format!("{}/s", format_bytes(bps))
}

/// Localized compact duration, the one formatter behind every ETA and elapsed time (list ETA
/// column, progress card, completion card). Two most significant units, the second
/// zero-padded: EN `45s`, `1m 48s`, `2h 05m`, `3d 04h`; VI `45s`, `1ph 48s`, `2g 05ph`,
/// `3 ngày 04g`. Units come from the `DurSec`/`DurMin`/`DurHour`/`DurDay` keys so both locales
/// share one shape and stay narrow enough for the fixed ETA column.
pub fn format_duration(secs: u64, locale: Locale) -> String {
    let unit = |key| tr(locale, key);
    let (sec, min, hour, day) = (
        unit(TextKey::DurSec),
        unit(TextKey::DurMin),
        unit(TextKey::DurHour),
        unit(TextKey::DurDay),
    );
    if secs < 60 {
        format!("{secs}{sec}")
    } else if secs < 3600 {
        format!("{}{min} {:02}{sec}", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}{hour} {:02}{min}", secs / 3600, (secs % 3600) / 60)
    } else {
        format!("{}{day} {:02}{hour}", secs / 86_400, (secs % 86_400) / 3600)
    }
}

/// ETA cell: the localized duration, or `"—"` when the daemon has no estimate.
pub fn format_eta(secs: Option<u64>, locale: Locale) -> String {
    secs.map(|s| format_duration(s, locale))
        .unwrap_or_else(|| "—".to_string())
}

/// "Added" column, localized ("Just now", "5m ago" / "Vừa xong", "5ph trước").
pub fn format_relative_time(created_at_ms: i64, locale: Locale) -> String {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(created_at_ms);
    format_relative_time_at(created_at_ms, now_ms, locale)
}

/// Pure core of [`format_relative_time`] with an explicit clock, for tests.
pub fn format_relative_time_at(created_at_ms: i64, now_ms: i64, locale: Locale) -> String {
    let diff_secs = ((now_ms - created_at_ms) / 1000).max(0) as u64;
    if diff_secs < 60 {
        return tr(locale, TextKey::TimeJustNow).to_string();
    }
    let (value, key) = if diff_secs < 3600 {
        (diff_secs / 60, TextKey::DurMin)
    } else if diff_secs < 86_400 {
        (diff_secs / 3600, TextKey::DurHour)
    } else {
        (diff_secs / 86_400, TextKey::DurDay)
    };
    format!(
        "{value}{} {}",
        tr(locale, key),
        tr(locale, TextKey::TimeAgoSuffix)
    )
    .trim_end()
    .to_string()
}

/// Human-readable free disk space ("2.7 TB", "640 GB").
pub fn format_free_space(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if b >= TB {
        format!("{:.1} TB", b / TB)
    } else if b >= GB {
        format!("{:.0} GB", b / GB)
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else {
        format!("{:.0} KB", b / KB)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two dark high-contrast schemes must not share a cache key: otherwise the widgets keep
    /// the previous scheme's colors after the system switches.
    #[test]
    fn high_contrast_schemes_get_their_own_component_theme_key() {
        let night = SystemColors {
            window: 0x000000,
            window_text: 0xffffff,
            highlight: 0x1aebff,
            highlight_text: 0x000000,
            gray_text: 0x3ff23f,
            button_face: 0x000000,
            hot_light: 0xffff00,
        };
        let aquatic = SystemColors {
            window: 0x000080,
            window_text: 0xffffff,
            highlight: 0x00ffff,
            highlight_text: 0x000000,
            gray_text: 0x00ff00,
            button_face: 0x000080,
            hot_light: 0xffff00,
        };
        let night_key =
            component_theme_key(ThemeMode::Dark, WindowAppearance::Dark, Some(night));
        let aquatic_key =
            component_theme_key(ThemeMode::Dark, WindowAppearance::Dark, Some(aquatic));
        assert_ne!(night_key, aquatic_key);
        assert_eq!(night_key.1, Some(night));
        // Turning high contrast off returns to the persisted setting's mode.
        let plain = component_theme_key(ThemeMode::Light, WindowAppearance::Dark, None);
        assert_eq!(plain, (ComponentThemeMode::Light, None));
        // The same scheme twice is the same key (no needless `Theme::change`).
        assert_eq!(
            night_key,
            component_theme_key(ThemeMode::Light, WindowAppearance::Light, Some(night))
        );
    }

    #[test]
    fn system_theme_follows_the_window_appearance() {
        assert_eq!(
            effective_theme_mode(ThemeMode::System, WindowAppearance::Light),
            ThemeMode::Light
        );
        assert_eq!(
            effective_theme_mode(ThemeMode::System, WindowAppearance::VibrantDark),
            ThemeMode::Dark
        );
        // An explicit preference never follows the OS.
        assert_eq!(
            effective_theme_mode(ThemeMode::Dark, WindowAppearance::Light),
            ThemeMode::Dark
        );
        assert_eq!(
            effective_theme_mode(ThemeMode::Light, WindowAppearance::Dark),
            ThemeMode::Light
        );
    }

    #[test]
    fn component_theme_mode_always_matches_the_palette() {
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::System] {
            for appearance in [WindowAppearance::Light, WindowAppearance::Dark] {
                let expected = match effective_theme_mode(mode, appearance) {
                    ThemeMode::Light => ComponentThemeMode::Light,
                    ThemeMode::Dark | ThemeMode::System => ComponentThemeMode::Dark,
                };
                assert_eq!(component_theme_mode(mode, appearance), expected);
                assert_eq!(
                    AppPalette::for_setting(mode, appearance).bg,
                    match expected {
                        ComponentThemeMode::Light => AppPalette::light().bg,
                        ComponentThemeMode::Dark => AppPalette::dark().bg,
                    }
                );
            }
        }
    }

    fn hex(color: Hsla) -> u32 {
        let rgb = Rgba::from(color);
        ((rgb.r * 255.0).round() as u32) << 16
            | ((rgb.g * 255.0).round() as u32) << 8
            | (rgb.b * 255.0).round() as u32
    }

    /// Alpha-composites `fg` (its `a`) over an opaque `bg`, as the GPU blends rows.
    fn over(fg: Hsla, bg: Hsla) -> Hsla {
        let fg = Rgba::from(fg);
        let bg = Rgba::from(bg);
        let a = fg.a;
        Hsla::from(Rgba {
            r: fg.r * a + bg.r * (1.0 - a),
            g: fg.g * a + bg.g * (1.0 - a),
            b: fg.b * a + bg.b * (1.0 - a),
            a: 1.0,
        })
    }

    #[test]
    fn palette_uses_the_catppuccin_reference_hexes() {
        let dark = AppPalette::dark();
        assert_eq!(hex(dark.bg), 0x1e1e2e); // base
        assert_eq!(hex(dark.sidebar), 0x181825); // mantle
        assert_eq!(hex(dark.surface), 0x313244); // surface0
        assert_eq!(hex(dark.surface_elevated), 0x45475a); // surface1
        assert_eq!(hex(dark.border), 0x45475a); // surface1
        assert_eq!(hex(dark.text), 0xcdd6f4); // text
        assert_eq!(hex(dark.text_secondary), 0xbac2de); // subtext1
        // AA-corrected levels derived from Catppuccin subtext0/red (see palette_contrast tests).
        assert_eq!(hex(dark.text_muted), 0xb1b8d1);
        assert_eq!(hex(dark.accent), 0xcba6f7); // mauve
        assert_eq!(hex(dark.accent_hover), 0xb4befe); // lavender
        assert_eq!(hex(dark.accent_text), 0xb4befe); // lavender
        assert_eq!(hex(dark.ok), 0xa6e3a1); // green
        assert_eq!(hex(dark.warn), 0xfab387); // peach
        assert_eq!(hex(dark.cyan), 0x89dceb); // sky
        assert_eq!(hex(dark.danger), 0xf7a8be); // red lifted for AA on surface1
        assert_eq!(hex(dark.track), 0x313244); // surface0
        assert_eq!(hex(dark.on_accent), 0x11111b); // crust
        assert_eq!(hex(dark.focus_ring), 0xcba6f7); // mauve

        let light = AppPalette::light();
        assert_eq!(hex(light.bg), 0xeff1f5); // base
        assert_eq!(hex(light.sidebar), 0xe6e9ef); // mantle
        assert_eq!(hex(light.surface), 0xccd0da); // surface0
        assert_eq!(hex(light.surface_elevated), 0xbcc0cc); // surface1
        assert_eq!(hex(light.border), 0xbcc0cc); // surface1
        // AA-corrected Latte levels: text/secondary/muted stay distinct and clear 4.5:1 on
        // surface1 and selected rows (official #4c4f69/#5c5f77 measure 4.39/3.44 there).
        assert_eq!(hex(light.text), 0x34374d);
        assert_eq!(hex(light.text_secondary), 0x40435a);
        assert_eq!(hex(light.text_muted), 0x494c63);
        assert_eq!(hex(light.accent), 0x8839ef); // mauve
        assert_eq!(hex(light.accent_hover), 0x1a5de0); // blue darkened for on_accent AA
        assert_eq!(hex(light.accent_text), 0x5b21b6); // violet-800
        assert_eq!(hex(light.ok), 0x40a02b); // green
        assert_eq!(hex(light.warn), 0xfe640b); // peach
        assert_eq!(hex(light.cyan), 0x179299); // teal
        assert_eq!(hex(light.danger), 0x921f41); // crimson darkened for AA on surface1
        assert_eq!(hex(light.track), 0xbcc0cc); // surface1
        assert_eq!(hex(light.on_accent), 0xeff1f5); // base
        assert_eq!(hex(light.focus_ring), 0x6d28d9); // violet-700
    }

    #[test]
    fn palette_text_clears_wcag_contrast_against_its_background() {
        for (name, palette) in [
            ("mocha", AppPalette::dark()),
            ("latte", AppPalette::light()),
        ] {
            assert!(
                contrast_ratio(palette.text, palette.bg) >= 4.5,
                "{name} text"
            );
            assert!(
                contrast_ratio(palette.text_secondary, palette.bg) >= 4.5,
                "{name} text_secondary"
            );
            assert!(
                contrast_ratio(palette.text_muted, palette.bg) >= 4.5,
                "{name} text_muted on bg"
            );
            // Every text token must clear AA 4.5:1 on every surface it can sit on, including
            // translucent selected and hovered rows composited over surface/bg/sidebar.
            let selected_on_surface = over(palette.surface_selected, palette.surface);
            let selected_on_bg = over(palette.surface_selected, palette.bg);
            let selected_on_sidebar = over(palette.surface_selected, palette.sidebar);
            let hovered_on_surface = over(palette.surface_hover, palette.surface);
            let surfaces = [
                ("bg", palette.bg),
                ("sidebar", palette.sidebar),
                ("surface", palette.surface),
                ("surface_elevated", palette.surface_elevated),
                ("selected/surface", selected_on_surface),
                ("selected/bg", selected_on_bg),
                ("selected/sidebar", selected_on_sidebar),
                ("hover/surface", hovered_on_surface),
            ];
            for (label, surface) in surfaces {
                for (role, fg) in [
                    ("text", palette.text),
                    ("text_secondary", palette.text_secondary),
                    ("text_muted", palette.text_muted),
                    ("readable_secondary", palette.readable_secondary()),
                    ("accent_text", palette.accent_text),
                    ("ok_text", palette.ok_text),
                    ("warn_text", palette.warn_text),
                    ("cyan_text", palette.cyan_text),
                    ("danger", palette.danger),
                ] {
                    let ratio = contrast_ratio(fg, surface);
                    assert!(
                        ratio >= 4.5,
                        "{name} {role} on {label}: {ratio:.2}:1"
                    );
                }
            }
            // The three text levels stay visibly distinct (Latte used to alias muted=secondary).
            assert_ne!(palette.text_secondary, palette.text_muted);
            assert!(
                contrast_ratio(palette.text, palette.bg)
                    > contrast_ratio(palette.text_secondary, palette.bg)
                    && contrast_ratio(palette.text_secondary, palette.bg)
                        > contrast_ratio(palette.text_muted, palette.bg),
                "{name} text hierarchy collapsed"
            );
            // Disabled primary buttons: surface background + readable muted text, no opacity.
            assert!(
                contrast_ratio(palette.disabled_fg(), palette.disabled_bg()) >= 4.5,
                "{name} disabled button text on disabled_bg: {:.2}:1",
                contrast_ratio(palette.disabled_fg(), palette.disabled_bg())
            );
            for (label, foreground) in [
                ("accent", palette.accent),
                ("danger", palette.danger),
                ("ok_text", palette.ok_text),
                ("warn_text", palette.warn_text),
                ("cyan_text", palette.cyan_text),
            ] {
                assert!(
                    contrast_ratio(foreground, palette.bg) >= 4.5,
                    "{name} {label} on bg"
                );
            }
            for (label, fill) in [
                ("accent", palette.accent),
                ("accent_hover", palette.accent_hover),
                ("danger", palette.danger),
                ("ok_text", palette.ok_text),
                ("warn_text", palette.warn_text),
                ("cyan_text", palette.cyan_text),
            ] {
                assert!(
                    contrast_ratio(palette.on_accent, fill) >= 4.5,
                    "{name} on_accent over {label}"
                );
            }
        }
    }

    #[test]
    fn focus_ring_is_visible_on_every_surface() {
        // WCAG 1.4.11 non-text contrast: the ring is the only focus indicator.
        for (name, palette) in [
            ("mocha", AppPalette::dark()),
            ("latte", AppPalette::light()),
        ] {
            for (label, surface) in [
                ("bg", palette.bg),
                ("surface", palette.surface),
                ("surface_elevated", palette.surface_elevated),
                ("sidebar", palette.sidebar),
            ] {
                let ratio = contrast_ratio(palette.focus_ring, surface);
                assert!(ratio >= 3.0, "{name} focus ring on {label}: {ratio:.2}:1");
            }
        }
        let hc = AppPalette::high_contrast(SystemColors {
            window: 0x000000,
            window_text: 0xffffff,
            highlight: 0x1aebff,
            highlight_text: 0x000000,
            gray_text: 0x3ff23f,
            button_face: 0x000000,
            hot_light: 0xffff00,
        });
        assert!(contrast_ratio(hc.focus_ring, hc.bg) >= 3.0);
    }

    #[test]
    fn system_mode_resolves_the_palette_through_the_window_appearance() {
        assert_eq!(
            AppPalette::for_setting(ThemeMode::System, WindowAppearance::Light).bg,
            AppPalette::light().bg
        );
        assert_eq!(
            AppPalette::for_setting(ThemeMode::System, WindowAppearance::Dark).bg,
            AppPalette::dark().bg
        );
        // `for_mode` only ever sees a resolved mode; System defaults to dark.
        assert_eq!(
            AppPalette::for_mode(ThemeMode::System).bg,
            AppPalette::dark().bg
        );
    }

    #[test]
    fn component_theme_mirrors_the_app_palette() {
        for palette in [AppPalette::dark(), AppPalette::light()] {
            let colors = component_theme(palette);
            assert_eq!(colors.background, palette.bg);
            assert_eq!(colors.foreground, palette.text);
            assert_eq!(colors.border, palette.border);
            assert_eq!(colors.input, palette.border);
            assert_eq!(colors.primary, palette.accent);
            assert_eq!(colors.primary_foreground, palette.on_accent);
            assert_eq!(colors.ring, palette.focus_ring);
            assert_eq!(colors.popover, palette.surface_elevated);
            assert_eq!(colors.list_hover, palette.surface_hover);
            assert_eq!(colors.list_active, palette.surface_selected);
            assert_eq!(colors.sidebar, palette.sidebar);
            assert_eq!(colors.progress_bar, palette.accent);
            assert_eq!(colors.switch, palette.surface_elevated);
            assert_eq!(colors.success, palette.ok_text);
        }
        assert!(AppPalette::dark().is_dark());
        assert!(!AppPalette::light().is_dark());
    }

    #[test]
    fn unknown_total_size_is_indeterminate() {
        assert_eq!(progress_fraction(512, None), None);
        assert_eq!(progress_fraction(512, Some(0)), None);
        assert_eq!(format_percent(512, None, false), "—");
        assert_eq!(format_total_size(None), "—");
        assert_eq!(format_total_size(Some(1024)), "1.0 KB");
        assert_eq!(format_progress_bytes(512, None), "512 B");
        assert_eq!(progress_fraction(512, Some(1024)), Some(0.5));
        assert_eq!(format_percent(512, Some(1024), false), "50.0%");
    }

    #[test]
    fn percent_floors_to_one_decimal_and_never_reads_done_early() {
        // Floor, not round: 99.95% is still 99.9%.
        assert_eq!(format_percent(9_995, Some(10_000), false), "99.9%");
        assert_eq!(format_percent(1, Some(3), false), "33.3%");
        assert_eq!(format_percent(1, Some(2_000), false), "0.0%");
        assert_eq!(format_percent(2, Some(3), false), "66.6%");
        // A merging row with every byte on disk is not done yet.
        assert_eq!(format_percent(10_000, Some(10_000), false), "99.9%");
        // Completion is exactly 100.0%, known total or not.
        assert_eq!(format_percent(10_000, Some(10_000), true), "100.0%");
        assert_eq!(format_percent(0, None, true), "100.0%");
        assert_eq!(format_percent(5, Some(0), false), "—");
        // Huge files do not overflow the integer math.
        assert_eq!(format_percent(u64::MAX / 2, Some(u64::MAX), false), "49.9%");
    }

    #[test]
    fn durations_are_localized_with_two_units() {
        assert_eq!(format_duration(45, Locale::En), "45s");
        assert_eq!(format_duration(108, Locale::En), "1m 48s");
        assert_eq!(format_duration(7_500, Locale::En), "2h 05m");
        assert_eq!(format_duration(273_600, Locale::En), "3d 04h");
        assert_eq!(format_duration(45, Locale::Vi), "45s");
        assert_eq!(format_duration(108, Locale::Vi), "1ph 48s");
        assert_eq!(format_duration(7_500, Locale::Vi), "2g 05ph");
        assert_eq!(format_duration(273_600, Locale::Vi), "3 ngày 04g");
        assert_eq!(format_eta(None, Locale::Vi), "—");
        assert_eq!(format_eta(Some(108), Locale::En), "1m 48s");
    }

    #[test]
    fn relative_time_is_localized() {
        let now = 10_000_000_000;
        assert_eq!(
            format_relative_time_at(now - 5_000, now, Locale::En),
            "Just now"
        );
        assert_eq!(
            format_relative_time_at(now - 5_000, now, Locale::Vi),
            "Vừa xong"
        );
        assert_eq!(
            format_relative_time_at(now - 300_000, now, Locale::En),
            "5m ago"
        );
        assert_eq!(
            format_relative_time_at(now - 300_000, now, Locale::Vi),
            "5ph trước"
        );
        assert_eq!(
            format_relative_time_at(now - 7_200_000, now, Locale::Vi),
            "2g trước"
        );
        assert_eq!(
            format_relative_time_at(now - 259_200_000, now, Locale::Vi),
            "3 ngày trước"
        );
        // A clock skew never prints a negative age.
        assert_eq!(
            format_relative_time_at(now + 60_000, now, Locale::En),
            "Just now"
        );
    }

    #[test]
    fn high_contrast_palette_takes_text_background_and_selection_from_the_system() {
        // Windows "High Contrast Black" (Aquatic-like) system colors.
        let system = SystemColors {
            window: 0x000000,
            window_text: 0xffffff,
            highlight: 0x1aebff,
            highlight_text: 0x000000,
            gray_text: 0x3ff23f,
            button_face: 0x000000,
            hot_light: 0xffff00,
        };
        let hc = AppPalette::high_contrast(system);
        assert_eq!(hex(hc.bg), 0x000000);
        assert_eq!(hex(hc.text), 0xffffff);
        assert_eq!(hex(hc.text_muted), 0xffffff);
        assert_eq!(hex(hc.accent), 0x1aebff);
        assert_eq!(hex(hc.on_accent), 0x000000);
        assert_eq!(hex(hc.border), 0xffffff);
        let selection = hc.surface_selected;
        assert_eq!(
            (selection.h, selection.s, selection.l),
            (hc.accent.h, hc.accent.s, hc.accent.l)
        );
        assert!(contrast_ratio(hc.text, hc.bg) >= 7.0);
        assert!(contrast_ratio(hc.on_accent, hc.accent) >= 4.5);
    }

    #[test]
    fn type_scale_ranks_title_over_filename_and_keeps_vi_leading() {
        use type_scale::*;
        assert!(TITLE.size > BODY_STRONG.size);
        assert!(BODY_STRONG.size > BODY.size && BODY.size > CAPTION.size);
        for token in [CAPTION, BODY, BODY_STRONG, TITLE, DISPLAY] {
            let ratio = token.line_height / token.size;
            assert!((1.35..=1.5).contains(&ratio), "{token:?} leading {ratio}");
        }
    }
}

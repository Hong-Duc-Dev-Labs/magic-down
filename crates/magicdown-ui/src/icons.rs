//! Application icon set and asset source.
//!
//! Icons are [Keyline Icons](https://github.com/keyline-icons/keyline-icons) (MIT),
//! stroke style, vendored under `assets/icons/keyline/` (see the LICENSE there).
//! Every file is a 24x24 SVG with `stroke="currentColor"`, so `.text_color(...)`
//! tints it exactly like the previous Lucide set.

use std::borrow::Cow;

use gpui::{AssetSource, Hsla, Result, SharedString, Styled, px};
use gpui_component::{Icon, IconNamed};

/// Icon size for inline glyphs beside `text_xs`/`text_sm` copy.
pub const ICON_SM: f32 = 14.0;
/// Icon size for standalone toolbar buttons and dialog headers.
pub const ICON_MD: f32 = 16.0;
/// Icon size for empty states and preview tiles.
pub const ICON_LG: f32 = 20.0;

macro_rules! app_icons {
    ($($variant:ident => $file:literal),+ $(,)?) => {
        /// Every icon the UI draws itself. Variants map one-to-one to a vendored file.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum AppIcon {
            $($variant),+
        }

        impl AppIcon {
            /// Asset path served by [`AppAssets`].
            pub const fn asset_path(self) -> &'static str {
                match self {
                    $(Self::$variant => concat!("icons/keyline/", $file, ".svg")),+
                }
            }
        }

        impl IconNamed for AppIcon {
            fn path(self) -> SharedString {
                self.asset_path().into()
            }
        }

        const KEYLINE_ICONS: &[(&str, &[u8])] = &[
            $((concat!("icons/keyline/", $file, ".svg"),
              include_bytes!(concat!("../assets/icons/keyline/", $file, ".svg")))),+
        ];
    };
}

app_icons! {
    Archive => "archive",
    ArrowDown => "arrow-down",
    BookOpen => "book-open",
    Calendar => "calendar",
    ChartPie => "chart-pie",
    Check => "check",
    ChevronDown => "chevron-down",
    ChevronRight => "chevron-right",
    ChevronUp => "chevron-up",
    ChevronsUpDown => "chevrons-up-down",
    CircleCheck => "circle-check",
    CircleX => "circle-x",
    Close => "x",
    Copy => "copy",
    Delete => "delete",
    ExternalLink => "square-arrow-up-right",
    File => "file",
    Folder => "folder",
    FolderOpen => "folder-open",
    Frame => "frame",
    Globe => "globe",
    Info => "info",
    LayoutDashboard => "layout-dashboard",
    LoaderCircle => "loader-circle",
    Minus => "minus",
    Moon => "moon",
    MusicNote => "music-note",
    Palette => "palette",
    PanelBottom => "panel-bottom",
    PanelBottomOpen => "panel-bottom-open",
    Plus => "plus",
    Redo => "redo",
    Search => "search",
    Settings => "settings",
    SlidersHorizontal => "sliders-horizontal",
    SquareTerminal => "square-terminal",
    Sun => "sun",
    TriangleAlert => "triangle-alert",
    Video => "video",
}

/// The single icon render helper: fixed pixel size, theme color, `currentColor` SVG.
pub fn app_icon(icon: AppIcon, size: f32, color: impl Into<Hsla>) -> Icon {
    Icon::new(icon).size(px(size)).text_color(color)
}

/// App assets: the vendored Keyline set, plus everything gpui-component ships
/// (window chrome, input adornments, scrollbars).
pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = KEYLINE_ICONS.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(*bytes)));
        }
        gpui_component_assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths: Vec<SharedString> = KEYLINE_ICONS
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| name.starts_with(path))
            .map(SharedString::from)
            .collect();
        paths.extend(gpui_component_assets::Assets.list(path)?);
        Ok(paths)
    }
}

//! Keyboard reachability and control naming for the desktop UI.
//!
//! gpui 0.2.2 has no AccessKit integration (see `docs/accessibility.md`), so a real UI
//! Automation tree is out of reach. What this module guarantees today:
//!
//! - every interactive control gets a *stable* `FocusHandle` (created once per control id and
//!   reused across frames, so a repaint never drops the user's focus),
//! - it is a Tab stop in a deliberate order (the [`Surface`] bands below),
//! - it carries a localized name, used as the hover tooltip and kept in the manifest that a
//!   future AccessKit adapter will read,
//! - focus is drawn as a 2 px `palette.focus_ring` ring (>= 3:1 on every surface),
//! - `Space`/`Enter` activate it, and the table's global `Space` binding excludes it (see
//!   `shortcuts::TABLE_BINDING_CONTEXT`).

use crate::i18n::{Locale, TextKey, tr};
use crate::shortcuts;
use crate::state::AppState;
use crate::theme::AppPalette;
use gpui::*;
use gpui_component::input::InputState;
use gpui_component::tooltip::Tooltip;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

/// Where a control lives. The numeric band keeps Tab order across surfaces deliberate:
/// sidebar -> toolbar -> banners -> filters -> table -> inspector, dialogs after the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Surface {
    Sidebar,
    Toolbar,
    Banner,
    Filters,
    Table,
    Inspector,
    Status,
    AddDialog,
    EditDialog,
    GrabberDialog,
    QueueDialog,
    SettingsDialog,
}

impl Surface {
    pub const fn base(self) -> isize {
        match self {
            Surface::Sidebar => 1_000,
            Surface::Toolbar => 2_000,
            Surface::Banner => 3_000,
            Surface::Filters => 4_000,
            Surface::Table => 5_000,
            Surface::Inspector => 40_000,
            Surface::Status => 50_000,
            Surface::AddDialog => 60_000,
            Surface::EditDialog => 70_000,
            Surface::GrabberDialog => 80_000,
            Surface::QueueDialog => 90_000,
            Surface::SettingsDialog => 100_000,
        }
    }
}

/// Name shown to the user (tooltip today, UI Automation name after the upgrade).
#[derive(Debug, Clone, Copy)]
pub enum ControlName {
    Key(TextKey),
    Literal(&'static str),
}

impl ControlName {
    pub fn resolve(self, loc: Locale) -> SharedString {
        match self {
            ControlName::Key(key) => tr(loc, key).into(),
            ControlName::Literal(text) => text.into(),
        }
    }
}

/// One keyboard-reachable control, independent of the element that renders it.
#[derive(Debug, Clone, Copy)]
pub struct ControlDef {
    pub id: &'static str,
    pub name: ControlName,
    pub surface: Surface,
    /// Offset inside the surface band. Body controls keep 0 and rely on render order; footer
    /// actions use 800-899 (after the body) and a dialog's close X uses 900 (last).
    pub offset: isize,
}

impl ControlDef {
    pub const fn tab_index(self) -> isize {
        self.surface.base() + self.offset
    }
}

const fn control_def(id: &'static str, name: ControlName, surface: Surface) -> ControlDef {
    ControlDef {
        id,
        name,
        surface,
        offset: 0,
    }
}

const fn control_def_at(
    id: &'static str,
    name: ControlName,
    surface: Surface,
    offset: isize,
) -> ControlDef {
    ControlDef {
        id,
        name,
        surface,
        offset,
    }
}

/// Every static control id in the main window and its dialogs.
///
/// Dynamic ids (rows, filter pills, queue rows, media formats) are named at their call site
/// with [`ControlExt::a11y_dyn`]; they are not listed here.
pub const CONTROLS: &[ControlDef] = &[
    // Sidebar: sections, categories and queues are dynamic; these four are static chrome.
    control_def(
        "sb-manage-queues",
        ControlName::Key(TextKey::ManageQueues),
        Surface::Sidebar,
    ),
    control_def(
        "sb-open-grabber",
        ControlName::Key(TextKey::SiteGrabber),
        Surface::Sidebar,
    ),
    control_def(
        "sidebar-theme-btn",
        ControlName::Key(TextKey::ToggleTheme),
        Surface::Sidebar,
    ),
    control_def(
        "sidebar-settings-btn",
        ControlName::Key(TextKey::SettingsTitle),
        Surface::Sidebar,
    ),
    control_def_at(
        "speed-card",
        ControlName::Key(TextKey::CopySpeed),
        Surface::Sidebar,
        300,
    ),
    control_def(
        "status-bar",
        ControlName::Key(TextKey::CopyStatus),
        Surface::Status,
    ), // Toolbar.
    control_def(
        "btn-add-url",
        ControlName::Key(TextKey::AddUrl),
        Surface::Toolbar,
    ),
    control_def(
        "tb-resume-all",
        ControlName::Key(TextKey::ResumeAll),
        Surface::Toolbar,
    ),
    control_def(
        "tb-pause-all",
        ControlName::Key(TextKey::PauseAll),
        Surface::Toolbar,
    ),
    control_def(
        "tb-delete-sel",
        ControlName::Key(TextKey::DeleteSelected),
        Surface::Toolbar,
    ),
    control_def(
        "tb-queues",
        ControlName::Key(TextKey::QueuesAndSchedules),
        Surface::Toolbar,
    ),
    control_def(
        "tb-grabber",
        ControlName::Key(TextKey::SiteGrabber),
        Surface::Toolbar,
    ),
    control_def(
        "tb-toggle-inspector",
        ControlName::Key(TextKey::ToggleInspector),
        Surface::Toolbar,
    ),
    control_def(
        "tb-settings",
        ControlName::Key(TextKey::SettingsTitle),
        Surface::Toolbar,
    ),
    control_def(
        "win-min",
        ControlName::Key(TextKey::MinimizeWindow),
        Surface::Toolbar,
    ),
    control_def(
        "win-max",
        ControlName::Key(TextKey::MaximizeWindow),
        Surface::Toolbar,
    ),
    control_def(
        "win-close",
        ControlName::Key(TextKey::CloseWindow),
        Surface::Toolbar,
    ),
    // Banners.
    control_def(
        "btn-post-exec-now",
        ControlName::Key(TextKey::ExecuteNow),
        Surface::Banner,
    ),
    control_def(
        "btn-post-cancel",
        ControlName::Key(TextKey::CancelAction),
        Surface::Banner,
    ),
    control_def(
        "btn-clip-add",
        ControlName::Key(TextKey::AddToDownloads),
        Surface::Banner,
    ),
    control_def(
        "btn-clip-dismiss",
        ControlName::Key(TextKey::Dismiss),
        Surface::Banner,
    ),
    // Filter pills (static ids; the label is the filter name).
    control_def(
        "pill-all",
        ControlName::Key(TextKey::FilterAll),
        Surface::Filters,
    ),
    control_def(
        "pill-active",
        ControlName::Key(TextKey::FilterActive),
        Surface::Filters,
    ),
    control_def(
        "pill-waiting",
        ControlName::Key(TextKey::FilterWaiting),
        Surface::Filters,
    ),
    control_def(
        "pill-completed",
        ControlName::Key(TextKey::FilterCompleted),
        Surface::Filters,
    ),
    control_def(
        "pill-failed",
        ControlName::Key(TextKey::FilterFailed),
        Surface::Filters,
    ),
    // Table: retry is the only static control; rows and row actions are dynamic.
    control_def(
        "btn-daemon-retry",
        ControlName::Key(TextKey::RetryBtn),
        Surface::Table,
    ),
    // Inspector.
    control_def(
        "insp-tab-connections",
        ControlName::Key(TextKey::TabConnections),
        Surface::Inspector,
    ),
    control_def(
        "insp-tab-speed",
        ControlName::Key(TextKey::TabSpeed),
        Surface::Inspector,
    ),
    control_def(
        "insp-tab-info",
        ControlName::Key(TextKey::TabInfo),
        Surface::Inspector,
    ),
    control_def(
        "insp-profile",
        ControlName::Key(TextKey::ProfileLabel),
        Surface::Inspector,
    ),
    control_def(
        "insp-edit",
        ControlName::Key(TextKey::EditAction),
        Surface::Inspector,
    ),
    control_def(
        "insp-open-folder",
        ControlName::Key(TextKey::OpenFolder),
        Surface::Inspector,
    ),
    control_def(
        "insp-collapse",
        ControlName::Key(TextKey::CollapseInspector),
        Surface::Inspector,
    ),
    control_def(
        "insp-collapse-empty",
        ControlName::Key(TextKey::CollapseInspector),
        Surface::Inspector,
    ),
    control_def(
        "btn-verify-sha256",
        ControlName::Key(TextKey::VerifySha256),
        Surface::Inspector,
    ),
    // Add dialog. Body controls sort by render order; footer actions and the close X are last.
    control_def(
        "add-tab-single",
        ControlName::Key(TextKey::TabSingleUrl),
        Surface::AddDialog,
    ),
    control_def(
        "add-tab-batch",
        ControlName::Key(TextKey::TabBatchImport),
        Surface::AddDialog,
    ),
    control_def(
        "btn-probe-url",
        ControlName::Key(TextKey::Probe),
        Surface::AddDialog,
    ),
    control_def(
        "btn-probe-media",
        ControlName::Key(TextKey::Media),
        Surface::AddDialog,
    ),
    control_def(
        "add-note-toggle",
        ControlName::Key(TextKey::AddNoteLabel),
        Surface::AddDialog,
    ),
    control_def(
        "form-browse-dir",
        ControlName::Key(TextKey::CaptureBrowse),
        Surface::AddDialog,
    ),
    control_def(
        "form-category-select",
        ControlName::Key(TextKey::AddCategoryLabel),
        Surface::AddDialog,
    ),
    control_def(
        "toggle-start-now",
        ControlName::Key(TextKey::StartImmediately),
        Surface::AddDialog,
    ),
    control_def(
        "add-error-copy",
        ControlName::Key(TextKey::CopyDetailsBtn),
        Surface::AddDialog,
    ),
    control_def(
        "btn-expand-batch",
        ControlName::Key(TextKey::ExpandPreview),
        Surface::AddDialog,
    ),
    control_def(
        "btn-queue-batch",
        ControlName::Key(TextKey::AddBatchBtn),
        Surface::AddDialog,
    ),
    control_def(
        "btn-import-list",
        ControlName::Key(TextKey::ImportBtn),
        Surface::AddDialog,
    ),
    control_def(
        "btn-export-json",
        ControlName::Key(TextKey::ExportJsonBtn),
        Surface::AddDialog,
    ),
    control_def(
        "btn-export-txt",
        ControlName::Key(TextKey::ExportTxtBtn),
        Surface::AddDialog,
    ),
    control_def_at(
        "cancel-add-btn",
        ControlName::Key(TextKey::Cancel),
        Surface::AddDialog,
        800,
    ),
    control_def_at(
        "submit-download",
        ControlName::Key(TextKey::Download),
        Surface::AddDialog,
        810,
    ),
    control_def_at(
        "close-add-modal-x",
        ControlName::Key(TextKey::CloseDialog),
        Surface::AddDialog,
        900,
    ),
    // Edit dialog. Destructive confirms sort after their switch; footer after the body.
    control_def(
        "edit-clear-cookies",
        ControlName::Literal("Clear stored cookies"),
        Surface::EditDialog,
    ),
    control_def(
        "edit-clear-headers",
        ControlName::Literal("Clear all stored extra headers"),
        Surface::EditDialog,
    ),
    control_def(
        "edit-reset",
        ControlName::Literal("Reset download progress"),
        Surface::EditDialog,
    ),
    control_def_at(
        "edit-clear-cookies-cancel",
        ControlName::Key(TextKey::Cancel),
        Surface::EditDialog,
        500,
    ),
    control_def_at(
        "edit-clear-cookies-confirm",
        ControlName::Key(TextKey::ConfirmBtn),
        Surface::EditDialog,
        510,
    ),
    control_def_at(
        "edit-clear-headers-cancel",
        ControlName::Key(TextKey::Cancel),
        Surface::EditDialog,
        520,
    ),
    control_def_at(
        "edit-clear-headers-confirm",
        ControlName::Key(TextKey::ConfirmBtn),
        Surface::EditDialog,
        530,
    ),
    control_def_at(
        "edit-reset-cancel",
        ControlName::Key(TextKey::Cancel),
        Surface::EditDialog,
        540,
    ),
    control_def_at(
        "edit-reset-confirm",
        ControlName::Key(TextKey::ConfirmBtn),
        Surface::EditDialog,
        550,
    ),
    control_def(
        "edit-error-copy",
        ControlName::Key(TextKey::CopyDetailsBtn),
        Surface::EditDialog,
    ),
    control_def(
        "edit-restart-download",
        ControlName::Key(TextKey::ErrRestartAction),
        Surface::EditDialog,
    ),
    control_def_at(
        "edit-cancel",
        ControlName::Key(TextKey::EditCancel),
        Surface::EditDialog,
        800,
    ),
    control_def_at(
        "edit-save",
        ControlName::Key(TextKey::EditSave),
        Surface::EditDialog,
        810,
    ),
    control_def_at(
        "edit-close",
        ControlName::Key(TextKey::CloseDialog),
        Surface::EditDialog,
        900,
    ),
    // Site grabber.
    control_def(
        "btn-scan-site",
        ControlName::Key(TextKey::ScanSite),
        Surface::GrabberDialog,
    ),
    control_def(
        "grab-same-domain",
        ControlName::Key(TextKey::SameDomainOnly),
        Surface::GrabberDialog,
    ),
    control_def(
        "grab-select-all",
        ControlName::Key(TextKey::SelectAll),
        Surface::GrabberDialog,
    ),
    control_def(
        "grab-deselect-all",
        ControlName::Key(TextKey::DeselectAll),
        Surface::GrabberDialog,
    ),
    control_def_at(
        "btn-close-grabber",
        ControlName::Key(TextKey::Close),
        Surface::GrabberDialog,
        800,
    ),
    control_def_at(
        "btn-download-grabbed",
        ControlName::Key(TextKey::DownloadSelected),
        Surface::GrabberDialog,
        810,
    ),
    control_def_at(
        "close-grabber-x",
        ControlName::Key(TextKey::CloseDialog),
        Surface::GrabberDialog,
        900,
    ),
    // Queue & scheduler.
    control_def_at(
        "btn-save-queue",
        ControlName::Key(TextKey::SaveQueue),
        Surface::QueueDialog,
        700,
    ),
    control_def_at(
        "btn-add-schedule",
        ControlName::Key(TextKey::AddScheduleRule),
        Surface::QueueDialog,
        710,
    ),
    control_def_at(
        "btn-close-queue-modal",
        ControlName::Key(TextKey::Close),
        Surface::QueueDialog,
        800,
    ),
    control_def_at(
        "close-queue-modal-x",
        ControlName::Key(TextKey::CloseDialog),
        Surface::QueueDialog,
        900,
    ),
    // Settings.
    control_def(
        "btn-test-notif",
        ControlName::Key(TextKey::TestNotificationBtn),
        Surface::SettingsDialog,
    ),
    control_def(
        "open-dl-folder-btn",
        ControlName::Key(TextKey::OpenFolder),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-save-pac",
        ControlName::Key(TextKey::SavePacBtn),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-save-proxy",
        ControlName::Literal("Save proxy"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-save-aria2-port",
        ControlName::Literal("Save port"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-save-aria2-token",
        ControlName::Literal("Save token"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-clear-aria2-token",
        ControlName::Literal("Clear token"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-copy-aria2-endpoint",
        ControlName::Literal("Copy endpoint"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-copy-aria2-token",
        ControlName::Literal("Copy token"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-copy-mcp-config",
        ControlName::Literal("Copy MCP config"),
        Surface::SettingsDialog,
    ),
    control_def(
        "copy-pairing-token",
        ControlName::Literal("Copy pairing token"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-update-extension",
        ControlName::Literal("Update extension"),
        Surface::SettingsDialog,
    ),
    control_def(
        "open-chrome-ext-dir",
        ControlName::Key(TextKey::OpenFolder),
        Surface::SettingsDialog,
    ),
    control_def(
        "open-firefox-ext-dir",
        ControlName::Key(TextKey::OpenFolder),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-repair-nmh",
        ControlName::Literal("Repair native host"),
        Surface::SettingsDialog,
    ),
    control_def(
        "refresh-media-tools",
        ControlName::Literal("Refresh tool status"),
        Surface::SettingsDialog,
    ),
    control_def(
        "open-tools-dir",
        ControlName::Key(TextKey::OpenFolder),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-check-updates",
        ControlName::Literal("Check for updates"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-install-update",
        ControlName::Literal("Install update"),
        Surface::SettingsDialog,
    ),
    control_def(
        "btn-skip-update",
        ControlName::Literal("Skip this version"),
        Surface::SettingsDialog,
    ),
    control_def(
        "theme-card-dark",
        ControlName::Literal("Dark theme (Mocha)"),
        Surface::SettingsDialog,
    ),
    control_def(
        "theme-card-light",
        ControlName::Literal("Light theme (Latte)"),
        Surface::SettingsDialog,
    ),
    control_def(
        "aria2-enabled",
        ControlName::Literal("aria2 RPC"),
        Surface::SettingsDialog,
    ),
    control_def(
        "sec-local-net",
        ControlName::Literal("Allow local network access"),
        Surface::SettingsDialog,
    ),
    control_def(
        "sec-mcp-enabled",
        ControlName::Literal("Model Context Protocol server"),
        Surface::SettingsDialog,
    ),
    control_def(
        "upd-auto-check",
        ControlName::Literal("Check for updates automatically"),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-autostart",
        ControlName::Literal("Auto-start with Windows"),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-confirm-ui",
        ControlName::Literal("Confirm browser downloads in UI"),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-clipboard",
        ControlName::Literal("Pre-fill Add URL from clipboard"),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-clip-monitor",
        ControlName::Key(TextKey::ClipboardMonitorLabel),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-toast-notif",
        ControlName::Key(TextKey::ToastNotificationsLabel),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-sound-notif",
        ControlName::Key(TextKey::SoundNotificationsLabel),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-popup-capture",
        ControlName::Key(TextKey::LabelCapturePopup),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-popup-progress",
        ControlName::Key(TextKey::LabelProgressPopup),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-popup-completion",
        ControlName::Key(TextKey::LabelCompletionPopup),
        Surface::SettingsDialog,
    ),
    control_def(
        "gen-popup-completion-autohide",
        ControlName::Key(TextKey::LabelCompletionAutoHide),
        Surface::SettingsDialog,
    ),
    control_def_at(
        "close-settings-x",
        ControlName::Key(TextKey::CloseDialog),
        Surface::SettingsDialog,
        900,
    ),
];

pub fn def(id: &str) -> Option<&'static ControlDef> {
    CONTROLS.iter().find(|control| control.id == id)
}

/// One stable focus handle per control id. Lives in `AppState` so a repaint never replaces the
/// handle that currently owns focus (which would silently drop it).
#[derive(Default)]
pub struct ControlHandles {
    handles: RefCell<HashMap<String, FocusHandle>>,
}

impl ControlHandles {
    /// Returns the handle for `id`, refreshing its tab position. `tab_stop` is false for
    /// controls behind an open dialog: the main window must not take Tab back.
    pub fn handle(&self, cx: &App, id: &str, tab_index: isize, tab_stop: bool) -> FocusHandle {
        let mut handles = self.handles.borrow_mut();
        let entry = handles
            .entry(id.to_string())
            .or_insert_with(|| cx.focus_handle());
        let updated = entry.clone().tab_index(tab_index).tab_stop(tab_stop);
        *entry = updated.clone();
        updated
    }
}

/// Focus ring style: a 2 px ring in `palette.focus_ring` (>= 3:1 on every surface).
///
/// gpui 0.2.2's Windows shadow shader produces zero alpha for a zero-blur `BoxShadow`, so a
/// shadow-based ring is invisible. Applying a 2 px border paints the ring inside the element's
/// bounds without changing the layout size.
pub fn focus_ring_style(style: StyleRefinement, palette: AppPalette) -> StyleRefinement {
    style.border_2().border_color(palette.focus_ring)
}

/// Only the input should participate in traversal. GPUI updates shared metadata too,
/// so restore the input flag after marking the frame copy as a non-stop.
pub fn frame_handle(cx: &App, input: &Entity<InputState>) -> FocusHandle {
    let input_handle = input.read(cx).focus_handle(cx);
    let frame = input_handle.clone().tab_stop(false);
    let _ = input_handle.tab_stop(true);
    frame
}

/// Wraps a bordered text-field box with the same focus ring as every other control. The
/// wrapper tracks the gpui-component `InputState`'s own focus handle, so click-to-focus,
/// Tab and programmatic focus all light the same 2 px ring.
pub fn input_frame(cx: &App, palette: AppPalette, input: &Entity<InputState>, frame: Div) -> Div {
    let handle = frame_handle(cx, input);
    frame
        .track_focus(&handle)
        .focus(move |style| focus_ring_style(style, palette))
}

/// Keyboard behavior + focus styling shared by every control. Both a bare `Div` and an
/// already-`Stateful` div can start the chain; the result is always `Stateful<Div>` because
/// a controllable element needs a stable id.
pub trait ControlExt: Sized {
    /// A control listed in [`CONTROLS`].
    fn a11y(
        self,
        state: &Entity<AppState>,
        cx: &App,
        loc: Locale,
        palette: AppPalette,
        id: &'static str,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div>;

    /// A control whose id/name are built at runtime (rows, queue rows, format pills).
    fn a11y_dyn(
        self,
        state: &Entity<AppState>,
        cx: &App,
        palette: AppPalette,
        id: SharedString,
        name: SharedString,
        tab_index: isize,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div>;

    /// Native window controls: focus, ring, name and Enter/Space, but no click handler. The
    /// platform handles their mouse press itself (a synthetic click would toggle twice).
    fn a11y_key(
        self,
        state: &Entity<AppState>,
        cx: &App,
        loc: Locale,
        palette: AppPalette,
        id: &'static str,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div>;

    /// Keyboard-only activation: focus, ring, name and Enter/Space, but no click handler.
    /// Used by the native window controls, whose mouse press the platform already handles
    /// (a second synthetic click would toggle maximize twice).
    fn a11y_key_only(
        self,
        state: &Entity<AppState>,
        cx: &App,
        palette: AppPalette,
        id: SharedString,
        name: SharedString,
        tab_index: isize,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div>;
}

impl ControlExt for Div {
    fn a11y(
        self,
        state: &Entity<AppState>,
        cx: &App,
        loc: Locale,
        palette: AppPalette,
        id: &'static str,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        self.id(id)
            .a11y(state, cx, loc, palette, id, tab_stop, activate)
    }

    fn a11y_dyn(
        self,
        state: &Entity<AppState>,
        cx: &App,
        palette: AppPalette,
        id: SharedString,
        name: SharedString,
        tab_index: isize,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        self.id(id.clone())
            .a11y_dyn(state, cx, palette, id, name, tab_index, tab_stop, activate)
    }

    fn a11y_key(
        self,
        state: &Entity<AppState>,
        cx: &App,
        loc: Locale,
        palette: AppPalette,
        id: &'static str,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        self.id(id)
            .a11y_key(state, cx, loc, palette, id, tab_stop, activate)
    }

    fn a11y_key_only(
        self,
        state: &Entity<AppState>,
        cx: &App,
        palette: AppPalette,
        id: SharedString,
        name: SharedString,
        tab_index: isize,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Stateful<Div> {
        self.id(id.clone())
            .a11y_key_only(state, cx, palette, id, name, tab_index, tab_stop, activate)
    }
}

impl ControlExt for Stateful<Div> {
    fn a11y_key(
        self,
        state: &Entity<AppState>,
        cx: &App,
        loc: Locale,
        palette: AppPalette,
        id: &'static str,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        let (name, tab_index) = match def(id) {
            Some(control) => (control.name.resolve(loc), control.tab_index()),
            None => {
                debug_assert!(false, "a11y: control {id} missing from CONTROLS");
                (id.into(), Surface::Table.base())
            }
        };
        self.a11y_key_only(
            state,
            cx,
            palette,
            id.into(),
            name,
            tab_index,
            tab_stop,
            activate,
        )
    }

    fn a11y(
        self,
        state: &Entity<AppState>,
        cx: &App,
        loc: Locale,
        palette: AppPalette,
        id: &'static str,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        // An id missing from the manifest is a programming error; fall back to the id itself
        // so a typo can never make a control unreachable.
        let (name, tab_index) = match def(id) {
            Some(control) => (control.name.resolve(loc), control.tab_index()),
            None => {
                debug_assert!(false, "a11y: control {id} missing from CONTROLS");
                (id.into(), Surface::Table.base())
            }
        };
        self.a11y_dyn(
            state,
            cx,
            palette,
            id.into(),
            name,
            tab_index,
            tab_stop,
            activate,
        )
    }

    fn a11y_dyn(
        self,
        state: &Entity<AppState>,
        cx: &App,
        palette: AppPalette,
        id: SharedString,
        name: SharedString,
        tab_index: isize,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        let activate: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(activate);
        let on_click = activate.clone();
        self.a11y_key_only(
            state,
            cx,
            palette,
            id,
            name,
            tab_index,
            tab_stop,
            move |window, cx| on_click(window, cx),
        )
        .on_click(move |_, window, cx| activate(window, cx))
    }

    fn a11y_key_only(
        self,
        state: &Entity<AppState>,
        cx: &App,
        palette: AppPalette,
        id: SharedString,
        name: SharedString,
        tab_index: isize,
        tab_stop: bool,
        activate: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        let handle = state.read(cx).controls.handle(cx, &id, tab_index, tab_stop);
        let on_key: Rc<dyn Fn(&mut Window, &mut App)> = Rc::new(activate);
        let tip = name;
        self.min_w(px(24.))
            .min_h(px(24.))
            .track_focus(&handle)
            .key_context(shortcuts::CONTROL_CONTEXT)
            .cursor_pointer()
            .focus(move |style| focus_ring_style(style, palette))
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
            .on_key_down(move |ev: &KeyDownEvent, window, cx| {
                if handle.is_focused(window) && shortcuts::is_activation_key(&ev.keystroke.key) {
                    cx.stop_propagation();
                    on_key(window, cx);
                }
            })
    }
}

#[cfg(test)]
mod tests {
    // Explicit imports: a glob import brings the whole GPUI builder surface into the test
    // module, which makes rustc exhaust its recursion budget on `#[test]`.
    use super::{CONTROLS, Surface, def};
    use crate::i18n::Locale;

    #[test]
    fn every_manifest_control_is_named_in_both_locales() {
        for control in CONTROLS {
            for loc in [Locale::En, Locale::Vi] {
                let name = control.name.resolve(loc);
                assert!(!name.trim().is_empty(), "{} has no name", control.id);
            }
        }
    }

    #[test]
    fn manifest_ids_are_unique_and_tab_indices_are_stable() {
        let mut seen = std::collections::HashSet::new();
        for control in CONTROLS {
            assert!(
                seen.insert(control.id),
                "duplicate control id {}",
                control.id
            );
            assert_eq!(control.tab_index(), control.surface.base() + control.offset);
        }
    }

    #[test]
    fn tab_order_is_deliberate_per_surface() {
        let index = |id: &str| def(id).expect(id).tab_index();

        // Dialogs sort after the window, so opening one cannot leave Tab behind the scrim.
        let window_max = CONTROLS
            .iter()
            .filter(|c| {
                matches!(
                    c.surface,
                    Surface::Sidebar
                        | Surface::Toolbar
                        | Surface::Banner
                        | Surface::Filters
                        | Surface::Table
                        | Surface::Inspector
                        | Surface::Status
                )
            })
            .map(|c| c.tab_index())
            .max()
            .unwrap();
        let dialog_min = CONTROLS
            .iter()
            .filter(|c| {
                matches!(
                    c.surface,
                    Surface::AddDialog
                        | Surface::EditDialog
                        | Surface::GrabberDialog
                        | Surface::QueueDialog
                        | Surface::SettingsDialog
                )
            })
            .map(|c| c.tab_index())
            .min()
            .unwrap();
        assert!(dialog_min > window_max);

        // Footer actions follow the body; the close X follows every action.
        assert!(index("cancel-add-btn") < index("submit-download"));
        assert!(index("cancel-add-btn") > index("btn-probe-url"));
        for control in CONTROLS.iter().filter(|c| {
            c.surface == Surface::AddDialog && c.offset == 0 && c.id != "close-add-modal-x"
        }) {
            assert!(
                index(control.id) < index("cancel-add-btn"),
                "{} should precede the footer",
                control.id
            );
        }
        assert!(index("close-add-modal-x") > index("submit-download"));

        // Destructive confirmations in the edit dialog are separated from their switches and
        // from the footer's primary action.
        for (toggle, confirm, cancel) in [
            (
                "edit-clear-cookies",
                "edit-clear-cookies-confirm",
                "edit-clear-cookies-cancel",
            ),
            (
                "edit-clear-headers",
                "edit-clear-headers-confirm",
                "edit-clear-headers-cancel",
            ),
            ("edit-reset", "edit-reset-confirm", "edit-reset-cancel"),
        ] {
            assert!(index(confirm) > index(toggle));
            assert!(index(cancel) > index(toggle));
            assert!(index(confirm) > index(cancel));
            assert!(index("edit-save") > index(confirm));
        }
        assert!(index("edit-save") > index("edit-cancel"));

        // Grabber: bulk download follows Close, which follows the body; X is last.
        assert!(index("btn-download-grabbed") > index("btn-close-grabber"));
        assert!(index("close-grabber-x") > index("btn-download-grabbed"));

        // Queue dialog: save/add follow the queue list, close follows them, X is last.
        assert!(index("btn-save-queue") > index("close-queue-modal-x") - 1000);
        assert!(index("btn-close-queue-modal") > index("btn-add-schedule"));
        assert!(index("close-queue-modal-x") > index("btn-close-queue-modal"));

        // Settings: the close X is the last stop in the dialog.
        assert!(index("close-settings-x") > index("gen-autostart"));
    }

    #[test]
    fn table_rows_sort_after_filters_and_before_the_inspector() {
        // Mirrors the dynamic index used by `download_list.rs`.
        let row = Surface::Table.base() + 10;
        assert!(row > Surface::Filters.base());
        assert!(row < Surface::Inspector.base());
        let third_action = Surface::Table.base() + 10 + 3;
        assert!(third_action < Surface::Inspector.base());
    }
}

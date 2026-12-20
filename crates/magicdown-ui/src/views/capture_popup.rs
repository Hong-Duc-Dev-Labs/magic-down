use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, app_icon};
use crate::ipc_client::IpcClient;
use crate::placement::PopupRectKey;
use crate::platform::{apply_centered_popup, free_bytes, pick_folder, reassert_popup_topmost};
use crate::state::{AppState, RequestKind};
use crate::text_metrics::{BODY_ADVANCE, BODY_STRONG_ADVANCE, wrapped_lines};
use crate::theme::{
    AppPalette, FONT_MONO, FONT_UI, TypographyExt, category_label, category_visual, extract_domain,
    format_bytes, format_free_space,
};
use crate::views::form_fields;
use crate::views::popup_header::PopupHeader;
use gpui::prelude::FluentBuilder;
use gpui::*;
use gpui_component::input::{InputEvent, InputState};
use gpui_component::scroll::{Scrollbar, ScrollbarShow};
use gpui_component::tooltip::Tooltip;
use magicdown_protocol::{DaemonCommand, DownloadCategory, PendingAddPayload};
use std::path::PathBuf;
use std::rc::Rc;

/// Fixed design size of the capture card (logical px).
pub const CAPTURE_POPUP_SIZE: (f32, f32) = (660.0, 600.0);
/// Narrow/short layout the dialog must stay usable at (clamped work areas and manual resize).
pub const CAPTURE_POPUP_MIN_WIDTH: f32 = 520.0;
pub const CAPTURE_POPUP_MIN_HEIGHT: f32 = 460.0;

const BODY_PAD_X: f32 = 20.0;
const BODY_PAD_Y: f32 = 20.0;
const CARD_PAD: f32 = 12.0;
const CARD_GAP: f32 = 8.0;
const CARD_CHIP_ROW: f32 = 20.0;
const CARD_ICON_ROW_MIN: f32 = 38.0;
const FIELD_LABEL: f32 = 18.0;
const FIELD_BOX: f32 = 34.0;
const FIELD_STACK_GAP: f32 = 6.0;
const FIELD_HEIGHT: f32 = FIELD_LABEL + FIELD_STACK_GAP + FIELD_BOX; // 58
const CATEGORY_HEIGHT: f32 = 32.0;
const REMEMBER_HEIGHT: f32 = 18.0;
const DESCRIPTION_NOTE: f32 = 64.0;
const LINE_HEIGHT: f32 = 18.0;
const ERROR_CHROME: f32 = 8.0;
const BODY_GAP: f32 = 12.0;
const FIELD_GAP: f32 = 6.0;
const FRAME: f32 = 2.0;
const HEADER_HEIGHT: f32 = crate::views::popup_header::POPUP_HEADER_HEIGHT;
const FOOTER_HEIGHT: f32 = 54.0;
const CATEGORY_MENU_TOP: f32 = 34.0;
/// Measured height of the six-row category menu (entries 30 px each + gaps + padding/border).
const CATEGORY_MENU_HEIGHT: f32 = 236.0;
const MENU_BOTTOM_GAP: f32 = 8.0;

// Footer button minimum widths: fit the wider of the EN/VI labels with padding and slack,
// so flex-wrap moves whole actions to the next line instead of squeezing their text.
const DOWNLOAD_LATER_MIN_WIDTH: f32 = 132.0;
const CANCEL_MIN_WIDTH: f32 = 72.0;
const START_DOWNLOAD_MIN_WIDTH: f32 = 160.0;
/// Left split button's chevron segment (px_2 + 11 px chevron + left border).
const QUEUE_CHEVRON_WIDTH: f32 = 2.0 + 16.0 + 11.0;
const FOOTER_GAP: f32 = 8.0; // gap_2

/// Heights of the scroll body's stacked rows and their total content height (including the
/// body padding) at `popup_width`.
struct BodyStack {
    children: Vec<f32>,
    content_height: f32,
}

fn measure_body_stack(
    popup_width: f32,
    pending: &PendingAddPayload,
    loc: Locale,
    description_open: bool,
    url_attempted: bool,
    url_value: &str,
    capture_error: Option<&str>,
) -> BodyStack {
    let name = pending
        .filename_hint
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| pending.url.clone());
    let card_inner = popup_width - FRAME - 2.0 * BODY_PAD_X - FRAME - 2.0 * CARD_PAD;
    let name_width = (card_inner - CARD_ICON_ROW_MIN - 2.0 * 10.0 - 80.0).max(120.0);
    let name_lines = wrapped_lines(&name, name_width, BODY_STRONG_ADVANCE);
    let info_card_height = FRAME
        + 2.0 * CARD_PAD
        + (name_lines as f32 * LINE_HEIGHT).max(CARD_ICON_ROW_MIN)
        + CARD_GAP
        + CARD_CHIP_ROW;

    let body_inner = (popup_width - FRAME - 2.0 * BODY_PAD_X).max(120.0);
    let url_trimmed = url_value.trim();
    let invalid_url = !url_trimmed.is_empty() && !form_fields::is_valid_download_url(url_trimmed);
    let inline_error = if (url_attempted && url_trimmed.is_empty()) || invalid_url {
        Some(tr(loc, TextKey::InvalidUrlInline))
    } else {
        None
    };
    let url_height = FIELD_HEIGHT
        + inline_error.map_or(0.0, |message| {
            FIELD_GAP
                + ERROR_CHROME
                + wrapped_lines(message, body_inner, BODY_ADVANCE) as f32 * LINE_HEIGHT
        });

    let mut children: Vec<f32> = vec![url_height];
    if let Some(message) = capture_error {
        children.push(
            ERROR_CHROME + wrapped_lines(message, body_inner, BODY_ADVANCE) as f32 * LINE_HEIGHT,
        );
    }
    children.extend([
        FIELD_HEIGHT,
        info_card_height,
        FIELD_HEIGHT,
        CATEGORY_HEIGHT,
        REMEMBER_HEIGHT,
        FIELD_LABEL
            + if description_open {
                FIELD_STACK_GAP + DESCRIPTION_NOTE
            } else {
                0.0
            },
    ]);
    let content_height = 2.0 * BODY_PAD_Y
        + children.iter().sum::<f32>()
        + BODY_GAP * children.len().saturating_sub(1) as f32;
    BodyStack {
        children,
        content_height,
    }
}

/// Visible height of the scroll body between the fixed header and footer.
fn body_viewport_height(window_height: f32) -> f32 {
    (window_height - FRAME - HEADER_HEIGHT - FOOTER_HEIGHT).max(0.0)
}

/// Largest valid body scroll offset; zero when the content fits.
fn max_body_scroll(window_height: f32, content_height: f32) -> f32 {
    (content_height - body_viewport_height(window_height)).max(0.0)
}

/// Content height for the capture dialog: the 660x600 design height plus the exact stack of
/// wrapped content (info-card filename, validation/daemon errors, expanded description) and
/// room for the category menu so it never clips or overlaps the fixed footer. The shell
/// centers the dialog and clamps this to the monitor work area; if capped, the body scrolls.
pub fn desired_height(
    pending: &PendingAddPayload,
    loc: Locale,
    description_open: bool,
    url_attempted: bool,
    url_value: &str,
    capture_error: Option<&str>,
    category_menu_open: bool,
) -> f32 {
    let stack = measure_body_stack(
        CAPTURE_POPUP_SIZE.0,
        pending,
        loc,
        description_open,
        url_attempted,
        url_value,
        capture_error,
    );
    let children = &stack.children;
    let fitted = FRAME + HEADER_HEIGHT + stack.content_height + FOOTER_HEIGHT;

    // Category menu: its absolute bottom edge must stay above the fixed footer.
    let menu_window = if category_menu_open {
        // Children: [url, error?, filename, card, folder, category, remember, description].
        let category_index = if capture_error.is_some() { 5 } else { 4 };
        let category_top = BODY_PAD_Y
            + children[..category_index].iter().sum::<f32>()
            + BODY_GAP * category_index as f32;
        let menu_bottom = category_top + CATEGORY_MENU_TOP + CATEGORY_MENU_HEIGHT;
        FRAME + HEADER_HEIGHT + menu_bottom + MENU_BOTTOM_GAP + FOOTER_HEIGHT
    } else {
        0.0
    };
    CAPTURE_POPUP_SIZE.1.max(fitted).max(menu_window)
}

// Tab order for popup A: URL field -> body fields -> footer actions -> close X. The shared
// add-dialog control band starts at 60_000, so the footer sits above the body and the X last.
pub const CAPTURE_CANCEL_TAB_INDEX: isize = Surface::AddDialog.base() + 800;
pub const CAPTURE_START_TAB_INDEX: isize = Surface::AddDialog.base() + 810;
pub const CAPTURE_CLOSE_TAB_INDEX: isize = Surface::AddDialog.base() + 900;

/// Capture confirmation as its own frameless, always-on-top window (popup `A`), matching the
/// floating progress (`B`) and completion (`C`) popups instead of an in-app modal.
pub struct CapturePopupView {
    state: Entity<AppState>,
    ipc: IpcClient,
    pending: PendingAddPayload,
    url_input: Entity<InputState>,
    filename_input: Entity<InputState>,
    dir_input: Entity<InputState>,
    note_input: Entity<InputState>,
    category: DownloadCategory,
    /// Default folder last auto-applied for `category`; a user-typed folder must survive a
    /// category change (only an untouched autofilled value follows the new category).
    auto_dir: String,
    /// True once the folder field was edited/retyped/picked; stays true even if the text
    /// matches the auto-filled folder, so the daemon gets the explicit destination.
    dir_dirty: bool,
    remember_folder: bool,
    /// The user pressed Start with an unusable address; keep the inline error visible even
    /// when the field is empty.
    url_attempted: bool,
    description_open: bool,
    category_menu_open: bool,
    queue_menu_open: bool,
    queue_id: Option<String>,
    free_bytes: Option<u64>,
    /// Last applied full popup rect + scale; any change (height, work area, taskbar, DPI,
    /// monitor) re-places the dialog.
    applied_rect: Option<PopupRectKey>,
    /// Scroll state of the body so its slim scrollbar stays visible whenever content overflows.
    body_scroll: ScrollHandle,
    focus_handle: FocusHandle,
    close_focus: FocusHandle,
    cancel_focus: FocusHandle,
    start_focus: FocusHandle,
    _observe: Subscription,
    _input_subs: Vec<Subscription>,
}

impl CapturePopupView {
    pub fn new(
        state: Entity<AppState>,
        ipc: IpcClient,
        pending: PendingAddPayload,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let category = pending.category;
        let save_dir = if pending.save_dir.as_os_str().is_empty() {
            state.read(cx).capture_dir_for_pending(category)
        } else {
            pending.save_dir.to_string_lossy().to_string()
        };
        let url = pending.url.clone();
        let loc = state.read(cx).locale();
        let url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx);
            input.set_value(url, window, cx);
            input
        });
        let filename_hint = pending.filename_hint.clone().unwrap_or_default();
        let filename_input = cx.new(|cx| {
            let loc = state.read(cx).locale();
            let mut input =
                InputState::new(window, cx).placeholder(tr(loc, TextKey::AddFilenamePlaceholder));
            if !filename_hint.is_empty() {
                input.set_value(filename_hint.clone(), window, cx);
            }
            input
        });
        let dir_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(r"C:\Users\You\Downloads");
            input.set_value(save_dir.clone(), window, cx);
            input
        });
        let note_input = cx.new(|cx| {
            InputState::new(window, cx)
                .multi_line(true)
                .placeholder(tr(loc, TextKey::CaptureDescriptionPlaceholder))
        });
        let focus_handle = cx.focus_handle();
        // The dialog is an activating window (unlike the B/C cards): put the caret in the URL
        // field so typing lands there immediately.
        url_input.update(cx, |input, cx| input.focus(window, cx));
        let observe = cx.observe_in(&state, window, |this, _, window, cx| {
            this.sync_height(window, cx);
            cx.notify();
        });
        // Taskbar / work-area / DPI changes can happen while the dialog sits idle with no
        // daemon event, so re-check its full placement twice a second while it is open.
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(500))
                    .await;
                if this
                    .update_in(cx, |view, window, cx| view.sync_height(window, cx))
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        // Enter in a single-line field = Start download (the description keeps Enter for newlines).
        let mut subs: Vec<Subscription> = [&url_input, &filename_input, &dir_input]
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, ev: &InputEvent, window, cx| {
                    if matches!(ev, InputEvent::PressEnter { .. }) {
                        this.submit(true, window, cx);
                    }
                })
            })
            .collect();
        // Live URL validation: disable Start and reflow the inline error as the user types.
        subs.push(cx.subscribe_in(
            &url_input,
            window,
            |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.sync_height(window, cx);
                    cx.notify();
                }
            },
        ));
        // Any folder edit that leaves the auto-filled baseline marks the field dirty (sticky,
        // so returning to the same text still counts as an explicit user choice).
        subs.push(cx.subscribe_in(
            &dir_input,
            window,
            |this, _, ev: &InputEvent, _window, cx| {
                if matches!(ev, InputEvent::Change) {
                    let value = this.dir_input.read(cx).value().trim().to_string();
                    if value != this.auto_dir.trim() {
                        this.dir_dirty = true;
                    }
                    cx.notify();
                }
            },
        ));
        Self {
            state,
            ipc,
            pending,
            url_input,
            filename_input,
            dir_input,
            note_input,
            category,
            auto_dir: save_dir.clone(),
            dir_dirty: false,
            remember_folder: false,
            url_attempted: false,
            description_open: false,
            category_menu_open: false,
            queue_menu_open: false,
            queue_id: None,
            free_bytes: free_bytes(&save_dir),
            applied_rect: None,
            body_scroll: ScrollHandle::new(),
            focus_handle,
            close_focus: cx.focus_handle(),
            cancel_focus: cx
                .focus_handle()
                .tab_stop(true)
                .tab_index(CAPTURE_CANCEL_TAB_INDEX),
            start_focus: cx
                .focus_handle()
                .tab_stop(true)
                .tab_index(CAPTURE_START_TAB_INDEX),
            _observe: observe,
            _input_subs: subs,
        }
    }

    fn sync_height(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let st = self.state.read(cx);
        let loc = st.locale();
        let capture_error = st.capture_error.clone();
        let url = self.url_input.read(cx).value().to_string();
        let height = desired_height(
            &self.pending,
            loc,
            self.description_open,
            self.url_attempted,
            &url,
            capture_error.as_deref(),
            self.category_menu_open,
        );
        self.applied_rect =
            apply_centered_popup(window, CAPTURE_POPUP_SIZE.0, height, self.applied_rect);
    }

    fn refresh_free_space(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dir = self.dir_input.read(cx).value().to_string();
        self.free_bytes = free_bytes(&dir);
        let _ = window;
        cx.notify();
    }

    fn select_category(
        &mut self,
        category: DownloadCategory,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.category = category;
        self.category_menu_open = false;
        if !self.dir_dirty {
            let next = self.state.read(cx).capture_dir_for_pending(category);
            self.auto_dir = next.clone();
            self.dir_input
                .update(cx, |input, cx| input.set_value(next.clone(), window, cx));
            self.free_bytes = free_bytes(&next);
        }
        self.sync_height(window, cx);
        cx.notify();
    }

    fn cancel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.ipc.send(DaemonCommand::DiscardPendingAdd {
            pending_add_id: self.pending.pending_add_id.clone(),
        });
        self.state.update(cx, |s, cx| {
            s.clear_pending_add();
            cx.notify();
        });
    }

    fn submit(&mut self, start_immediately: bool, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.url_input.read(cx).value().trim().to_string();
        if !form_fields::is_valid_download_url(&url) {
            // Never confirm with a different address than the one on screen: keep the dialog
            // open and show why Start did nothing.
            self.url_attempted = true;
            self.sync_height(window, cx);
            cx.notify();
            return;
        }
        let dir = self.dir_input.read(cx).value().trim().to_string();
        // Leaving the auto-filled folder untouched sends no explicit dir, so daemon category
        // rules (and remembered category folders) can choose the destination. A retyped or
        // picked folder is explicit even when its text equals the displayed default.
        let explicit_dir = if !self.dir_dirty && dir == self.auto_dir.trim() {
            String::new()
        } else {
            dir.clone()
        };
        let note = self.note_input.read(cx).value().trim().to_string();
        let filename = self.filename_input.read(cx).value().trim().to_string();
        let (remember, category, queue_id, mut settings) = {
            let st = self.state.read(cx);
            (
                self.remember_folder,
                self.category,
                self.queue_id.clone(),
                st.settings.clone(),
            )
        };
        // One confirm at a time: repeated Enter/double-click while the first command is in
        // flight is ignored until its Ack/Error arrives.
        let claimed = self.state.update(cx, |s, cx| {
            let claimed = s.begin_capture_confirm();
            if claimed {
                s.capture_error = None;
                cx.notify();
            }
            claimed
        });
        if !claimed {
            return;
        }
        if remember && !dir.is_empty() {
            settings
                .category_dirs
                .insert(category.as_str().to_string(), PathBuf::from(&dir));
            self.ipc.send(DaemonCommand::UpdateSettings(settings));
        }
        self.ipc.send_correlated(
            RequestKind::CaptureConfirm,
            0,
            confirm_pending_add_command(
                &self.pending,
                url,
                filename,
                explicit_dir,
                note,
                category,
                queue_id,
                start_immediately,
            ),
        );
        cx.notify();
    }
}

/// Builds the confirm command from the dialog's live field values. Pure so the
/// "what you see is what downloads" mapping is testable without a window.
#[allow(clippy::too_many_arguments)]
fn confirm_pending_add_command(
    pending: &PendingAddPayload,
    url: String,
    filename: String,
    dir: String,
    note: String,
    category: DownloadCategory,
    queue_id: Option<String>,
    start_immediately: bool,
) -> DaemonCommand {
    DaemonCommand::ConfirmPendingAdd {
        pending_add_id: pending.pending_add_id.clone(),
        url: Some(url),
        filename_override: (!filename.is_empty()).then_some(filename),
        save_dir: (!dir.is_empty()).then(|| PathBuf::from(dir)),
        category: Some(category),
        connections: None,
        start_immediately,
        task_kind: Some(pending.task_kind.clone()),
        note: (!note.is_empty()).then_some(note),
        queue_id,
    }
}

impl Render for CapturePopupView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let st = self.state.read(cx);
        let loc = st.locale();
        let palette = AppPalette::resolve(st.settings.theme, window.appearance());
        let queues = st.queues.clone();
        let capture_error = st.capture_error.clone();

        let pending = &self.pending;
        let host = pending
            .source_host
            .clone()
            .filter(|h| !h.is_empty())
            .unwrap_or_else(|| extract_domain(&pending.url));
        let mime = pending.mime.clone().unwrap_or_default();
        let size_label = pending
            .total_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "—".to_string());
        let resumable = pending.resumable == Some(true);
        let source_line = match (&pending.source_label, &pending.source_host) {
            (Some(label), Some(host)) if !label.is_empty() && !host.is_empty() => {
                format!("{label} · {host}")
            }
            (Some(label), _) if !label.is_empty() => label.clone(),
            (_, Some(host)) if !host.is_empty() => host.clone(),
            _ => host.clone(),
        };
        let free_label = self.free_bytes.map(|bytes| {
            format!(
                "{} {}",
                format_free_space(bytes),
                tr(loc, TextKey::CaptureFreeSuffix)
            )
        });
        let (cat_icon, cat_color, cat_tint, _) = category_visual(self.category, palette);
        let category = self.category;
        let remember = self.remember_folder;
        let description_open = self.description_open;
        let category_menu_open = self.category_menu_open;
        let queue_menu_open = self.queue_menu_open;
        let selected_queue = self.queue_id.clone();
        let note_input = self.note_input.clone();

        let cancel_view = cx.entity().downgrade();
        let header = PopupHeader {
            id: "capture-popup-header",
            icon: AppIcon::ArrowDown,
            tile_fg: palette.accent_text,
            tile_bg: palette.accent_soft,
            title: tr(loc, TextKey::CaptureDialogTitle).into(),
            subtitle: Some(source_line.clone().into()),
            close_label: tr(loc, TextKey::PopupClose),
            close_focus: self.close_focus.clone(),
            close_tab_index: CAPTURE_CLOSE_TAB_INDEX,
            on_close: Rc::new(move |window: &mut Window, cx: &mut App| {
                let _ = cancel_view.update(cx, |this, cx| this.cancel(window, cx));
            }),
        }
        .render(palette, window);
        let cancel_focused = self.cancel_focus.is_focused(window);
        let start_focused = self.start_focus.is_focused(window);

        let url_value = self.url_input.read(cx).value().to_string();
        let confirming = st.capture_confirming;
        let can_submit = form_fields::is_valid_download_url(&url_value) && !confirming;
        let copy_button = {
            let url_copy = pending.url.clone();
            let url_tip = pending.url.clone();
            let state_for = self.state.clone();
            div()
                .w(px(30.))
                .h(px(30.))
                .rounded_lg()
                .bg(palette.bg)
                .border_1()
                .border_color(palette.border)
                .hover(move |s| s.bg(palette.surface_hover))
                .flex()
                .items_center()
                .justify_center()
                .a11y_dyn(
                    &state_for,
                    cx,
                    palette,
                    SharedString::from("capture-copy-url"),
                    tr(loc, TextKey::CopyUrl).into(),
                    Surface::AddDialog.base() + 40,
                    true,
                    move |_, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(url_copy.clone()));
                    },
                )
                .tooltip(move |window, cx| {
                    Tooltip::new(url_tip.clone()).build(window, cx)
                })
                .child(app_icon(AppIcon::Copy, 13.0, palette.text_secondary))
                .into_any_element()
        };
        let view_for_toggle = cx.entity().downgrade();
        let on_category_toggle = move |window: &mut Window, cx: &mut App| {
            let _ = view_for_toggle.update(cx, |this, cx| {
                this.category_menu_open = !this.category_menu_open;
                this.queue_menu_open = false;
                this.sync_height(window, cx);
                cx.notify();
            });
        };
        let view_for_select = cx.entity().downgrade();
        let on_category_select = move |category, window: &mut Window, cx: &mut App| {
            let _ =
                view_for_select.update(cx, |this, cx| this.select_category(category, window, cx));
        };

        let queue_entries = queues.into_iter().map(|q| {
            let qid = q.id.clone();
            let is_selected = selected_queue.as_deref() == Some(q.id.as_str());
            let state_for = self.state.clone();
            let view = cx.entity().downgrade();
            let queue_name = q.name.clone();
            div()
                .px_2()
                .py_1p5()
                .rounded_md()
                .type_body()
                .text_color(if is_selected {
                    palette.accent_text
                } else {
                    palette.readable_secondary()
                })
                .hover(move |s| s.bg(palette.surface_hover))
                .a11y_dyn(
                    &state_for,
                    cx,
                    palette,
                    SharedString::from(format!("capture-queue-{}", q.id)),
                    q.name.clone().into(),
                    Surface::AddDialog.base() + 30,
                    true,
                    move |window, cx| {
                        let _ = view.update(cx, |this, cx| {
                            this.queue_id = Some(qid.clone());
                            this.queue_menu_open = false;
                            this.submit(false, window, cx);
                        });
                    },
                )
                .child(queue_name)
        });

        div()
            .id("capture-popup-window")
            .size_full()
            .font_family(FONT_UI)
            .track_focus(&self.focus_handle)
            // Capture phase, so the focused text field cannot swallow it: Esc closes an open menu
            // first, then cancels the dialog.
            .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if ev.keystroke.key != "escape" {
                    return;
                }
                cx.stop_propagation();
                if this.category_menu_open || this.queue_menu_open {
                    this.category_menu_open = false;
                    this.queue_menu_open = false;
                    this.sync_height(window, cx);
                    cx.notify();
                } else {
                    this.cancel(window, cx);
                }
            }))
            // Enter on a focused footer action activates it; Enter with no field focused starts.
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
                if !matches!(ev.keystroke.key.as_str(), "enter" | "space") {
                    return;
                }
                if this.cancel_focus.is_focused(window) {
                    cx.stop_propagation();
                    this.cancel(window, cx);
                } else if this.start_focus.is_focused(window)
                    || (ev.keystroke.key == "enter" && this.focus_handle.is_focused(window))
                {
                    cx.stop_propagation();
                    this.submit(true, window, cx);
                }
            }))
            .child(
                div()
                    .size_full()
                    .rounded_xl()
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    // Shared popup header (drag handle, title/subtitle, 32px close target)
                    .child(header)
                    // Scrollable body: fixed header/footer stay visible while wrapped content
                    // scrolls when the work area caps the dialog height. The slim scrollbar
                    // stays visible whenever the content overflows, so a row cut at the footer
                    // boundary always reads as "more below".
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(
                                div()
                                    .id("capture-body")
                                    .size_full()
                                    .track_scroll(&self.body_scroll)
                                    .overflow_y_scroll()
                                    .child(
                        div()
                            .p_5()
                            .flex()
                            .flex_col()
                            .gap_3()
                            // Shared add-form fields: URL, file name, folder, category, note.
                            .child(form_fields::url_field(
                                cx,
                                loc,
                                palette,
                                TextKey::CaptureAddressLabel,
                                &self.url_input,
                                &url_value,
                                true,
                                self.url_attempted,
                                Some(copy_button),
                            ))
                            .children(capture_error.map(|message| {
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
                            .child(form_fields::filename_field(
                                cx,
                                loc,
                                palette,
                                &self.filename_input,
                            ))
                            // Info card
                            .child(
                                div()
                                    .p_3()
                                    .rounded_lg()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border_subtle)
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2p5()
                                            .child(
                                                div()
                                                    .w(px(38.))
                                                    .h(px(38.))
                                                    .rounded_lg()
                                                    .bg(cat_tint)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(app_icon(cat_icon, 18.0, cat_color)),
                                            )
                                            .child(
                                                div()
                                                    .id("capture-filename")
                                                    .flex_1()
                                                    .min_w_0()
                                                    .whitespace_normal()
                                                    .type_body_strong()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.text)
                                                    .tooltip({
                                                        let tip = pending
                                                            .filename_hint
                                                            .clone()
                                                            .unwrap_or_else(|| pending.url.clone());
                                                        move |window, cx| {
                                                            Tooltip::new(tip.clone())
                                                                .build(window, cx)
                                                        }
                                                    })
                                                    .child(
                                                        pending
                                                            .filename_hint
                                                            .clone()
                                                            .unwrap_or_else(|| pending.url.clone()),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .type_body()
                                                    .font_family(FONT_MONO)
                                                    .text_color(palette.readable_secondary())
                                                    .child(size_label),
                                            ),
                                    )
                                    // Wraps instead of clipping: a long CDN host moves to the next
                                    // line and the free-space warning always stays visible.
                                    .child(
                                        div()
                                            .flex()
                                            .flex_wrap()
                                            .items_center()
                                            .gap_1p5()
                                            .children(resumable.then(|| {
                                                capture_chip(
                                                    "capture-chip-resume",
                                                    tr(loc, TextKey::CaptureResumable).to_string(),
                                                    palette.ok_text,
                                                    palette.ok_soft,
                                                    Some(AppIcon::Check),
                                                )
                                            }))
                                            .children((!mime.is_empty()).then(|| {
                                                capture_chip(
                                                    "capture-chip-mime",
                                                    mime.clone(),
                                                    palette.text_secondary,
                                                    palette.surface_hover,
                                                    None,
                                                )
                                            }))
                                            .child(capture_chip(
                                                "capture-chip-host",
                                                host.clone(),
                                                palette.text_secondary,
                                                palette.surface_hover,
                                                Some(AppIcon::Globe),
                                            ))
                                            .children(free_label.map(|free| {
                                                div()
                                                    .ml_auto()
                                                    .flex_shrink_0()
                                                    .whitespace_nowrap()
                                                    .font_family(FONT_MONO)
                                                    .type_body()
                                                    .text_color(palette.readable_secondary())
                                                    .child(free)
                                            })),
                                    ),
                            )
                            // Save to (shared field with the in-app Add dialog)
                            .child(form_fields::folder_field(
                                &self.state,
                                cx,
                                loc,
                                palette,
                                form_fields::FormSurface::Capture,
                                &self.dir_input,
                                {
                                    let view = cx.entity().downgrade();
                                    let state_for_pick = self.state.clone();
                                    let dir_input_for_pick = self.dir_input.clone();
                                    move |window, cx| {
                                        let start =
                                            dir_input_for_pick.read(cx).value().to_string();
                                        let loc = state_for_pick.read(cx).locale();
                                        let prompt = pick_folder(
                                            (!start.trim().is_empty()).then_some(start),
                                            tr(loc, TextKey::ChooseFolderTitle).to_string(),
                                            Some(window),
                                        );
                                        let view = view.clone();
                                        let dir_input = dir_input_for_pick.clone();
                                        window
                                            .spawn(cx, async move |cx| {
                                                let picked = prompt.await.ok().flatten();
                                                let _ = cx.update(|window, cx| {
                                                    // Return focus to the popup, never the main
                                                    // window (and stay above the dialog host).
                                                    reassert_popup_topmost(window);
                                                    window.activate_window();
                                                    if let Some(path) = picked {
                                                        dir_input.update(cx, |input, cx| {
                                                            input.set_value(
                                                                path.to_string_lossy()
                                                                    .to_string(),
                                                                window,
                                                                cx,
                                                            );
                                                        });
                                                        if let Some(view) = view.upgrade() {
                                                            view.update(cx, |this, cx| {
                                                                this.dir_dirty = true;
                                                                this.refresh_free_space(
                                                                    window, cx,
                                                                );
                                                            });
                                                        }
                                                    }
                                                });
                                            })
                                            .detach();
                                    }
                                },
                            ))
                            // Category (shared picker with the in-app Add dialog)
                            .child(form_fields::category_field(
                                &self.state,
                                cx,
                                loc,
                                palette,
                                form_fields::FormSurface::Capture,
                                Some(self.category),
                                category_menu_open,
                                on_category_toggle,
                                on_category_select,
                            ))
                            // Remember folder
                            .child(
                                div()
                                    .min_h(px(24.))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .a11y_dyn(
                                        &self.state,
                                        cx,
                                        palette,
                                        SharedString::from("capture-remember-folder"),
                                        tr(loc, TextKey::CaptureRememberPrefix).into(),
                                        Surface::AddDialog.base() + 20,
                                        true,
                                        {
                                            let view = cx.entity().downgrade();
                                            move |_, cx| {
                                                let _ = view.update(cx, |this, cx| {
                                                    this.remember_folder = !this.remember_folder;
                                                    cx.notify();
                                                });
                                            }
                                        },
                                    )
                                    .child(
                                        div()
                                            .w(px(15.))
                                            .h(px(15.))
                                            .rounded_sm()
                                            .border_1()
                                            .border_color(if remember {
                                                palette.accent_hover
                                            } else {
                                                palette.text_muted
                                            })
                                            .bg(if remember {
                                                palette.accent
                                            } else {
                                                hsla(0., 0., 0., 0.)
                                            })
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .children(remember.then(|| {
                                                app_icon(AppIcon::Check, 12.0, palette.on_accent)
                                            })),
                                    )
                                    .child(
                                        div()
                                            .type_body()
                                            .text_color(palette.readable_secondary())
                                            .child(format!(
                                                "{} {}",
                                                tr(loc, TextKey::CaptureRememberPrefix),
                                                category_label(loc, category)
                                            ),
                                        ),
                                    ),
                            )
                            // Description (collapsible)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1p5()
                                    .child(
                                        div()
                                            .min_h(px(24.))
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .a11y_dyn(
                                                &self.state,
                                                cx,
                                                palette,
                                                SharedString::from("capture-description-toggle"),
                                                tr(loc, TextKey::CaptureDescription).into(),
                                                Surface::AddDialog.base() + 21,
                                                true,
                                                {
                                                    let view = cx.entity().downgrade();
                                                    move |window, cx| {
                                                        let _ = view.update(cx, |this, cx| {
                                                            this.description_open =
                                                                !this.description_open;
                                                            this.sync_height(window, cx);
                                                            cx.notify();
                                                        });
                                                    }
                                                },
                                            )
                                            .child(app_icon(
                                                if description_open {
                                                    AppIcon::ChevronDown
                                                } else {
                                                    AppIcon::ChevronRight
                                                },
                                                12.0,
                                                palette.text_muted,
                                            ))
                                            .child(
                                                div()
                                                    .type_body()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(palette.readable_secondary())
                                                    .child(tr(loc, TextKey::CaptureDescription)),
                                            ),
                                    )
                                    .children(description_open.then(|| {
                                        form_fields::note_input_box(cx, palette, &note_input)
                                    })),
                            ),
                    ),
                            )
                            .child(
                                div()
                                    .absolute()
                                    .top_0()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .child(
                                        Scrollbar::vertical(&self.body_scroll)
                                            .id("capture-body-scrollbar")
                                            .scrollbar_show(ScrollbarShow::Always),
                                    ),
                            ),
                    )
                    // Footer
                    .child(
                        div()
                            .flex_shrink_0()
                            .px_5()
                            .py_3()
                            .border_t_1()
                            .border_color(palette.border_subtle)
                            .bg(palette.sidebar)
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                div()
                                    .relative()
                                    .flex()
                                    .flex_shrink_0()
                                    .rounded_lg()
                                    .bg(palette.bg)
                                    .border_1()
                                    .border_color(palette.border)
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .id("capture-download-later")
                                            .flex_shrink_0()
                                            .min_w(px(DOWNLOAD_LATER_MIN_WIDTH))
                                            .px_3()
                                            .py_1p5()
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .cursor_pointer()
                                            .whitespace_nowrap()
                                            .type_body()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.readable_secondary())
                                            .a11y_dyn(
                                                &self.state,
                                                cx,
                                                palette,
                                                SharedString::from("capture-download-later"),
                                                tr(loc, TextKey::CaptureDownloadLater).into(),
                                                Surface::AddDialog.base() + 790,
                                                true,
                                                {
                                                    let view = cx.entity().downgrade();
                                                    move |window, cx| {
                                                        let _ = view.update(cx, |this, cx| {
                                                            this.submit(false, window, cx);
                                                        });
                                                    }
                                                },
                                            )
                                            .child(tr(loc, TextKey::CaptureDownloadLater)),
                                    )
                                    .child(
                                        div()
                                            .id("capture-queue-chevron")
                                            .px_2()
                                            .py_1p5()
                                            .border_l_1()
                                            .border_color(palette.border)
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .a11y_dyn(
                                                &self.state,
                                                cx,
                                                palette,
                                                SharedString::from("capture-queue-chevron"),
                                                tr(loc, TextKey::Queues).into(),
                                                Surface::AddDialog.base() + 791,
                                                true,
                                                {
                                                    let view = cx.entity().downgrade();
                                                    move |window, cx| {
                                                        let _ = view.update(cx, |this, cx| {
                                                            this.queue_menu_open =
                                                                !this.queue_menu_open;
                                                            this.category_menu_open = false;
                                                            this.sync_height(window, cx);
                                                            cx.notify();
                                                        });
                                                    }
                                                },
                                            )
                                            .child(app_icon(
                                                AppIcon::ChevronUp,
                                                11.0,
                                                palette.text_secondary,
                                            )),
                                    )
                                    .children(queue_menu_open.then(move || {
                                        // Deferred: paints and hit-tests above the buttons
                                        // that follow it in the footer row.
                                        deferred(
                                            div()
                                                .id("capture-queue-menu")
                                                .absolute()
                                                .bottom(px(34.))
                                                .left_0()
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
                                                .gap_0p5()
                                                .children(queue_entries),
                                        )
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id("capture-cancel-btn")
                                            .track_focus(&self.cancel_focus)
                                            .flex_shrink_0()
                                            .min_w(px(CANCEL_MIN_WIDTH))
                                            .whitespace_nowrap()
                                            .border_1()
                                            .border_color(if cancel_focused {
                                                palette.accent
                                            } else {
                                                hsla(0., 0., 0., 0.)
                                            })
                                            .px_3()
                                            .py_1p5()
                                            .rounded_lg()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(palette.surface_hover))
                                            .type_body()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(palette.readable_secondary())
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.cancel(window, cx);
                                            }))
                                            .child(tr(loc, TextKey::Cancel)),
                                    )
                                    .child(
                                        div()
                                            .id("capture-start-download")
                                            .track_focus(&self.start_focus)
                                            .flex_shrink_0()
                                            .min_w(px(START_DOWNLOAD_MIN_WIDTH))
                                            .border_1()
                                            .border_color(if start_focused {
                                                if can_submit {
                                                    palette.text
                                                } else {
                                                    palette.accent
                                                }
                                            } else if can_submit {
                                                palette.accent
                                            } else {
                                                palette.border
                                            })
                                            .px_4()
                                            .py_1p5()
                                            .rounded_lg()
                                            .bg(if can_submit {
                                                palette.accent
                                            } else {
                                                palette.bg
                                            })
                                            .when(can_submit, move |el| {
                                                el.hover(move |s| s.bg(palette.accent_hover))
                                            })
                                            .cursor_pointer()
                                            .flex()
                                            .items_center()
                                            .gap_1p5()
                                            .whitespace_nowrap()
                                            .type_body()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(if can_submit {
                                                palette.on_accent
                                            } else {
                                                palette.text_secondary
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.submit(true, window, cx);
                                            }))
                                            .child(app_icon(
                                                AppIcon::ArrowDown,
                                                13.0,
                                                if can_submit {
                                                    palette.on_accent
                                                } else {
                                                    palette.text_secondary
                                                },
                                            ))
                                            .child(tr(loc, TextKey::CaptureStartDownload)),
                                    ),
                            ),
                    ),
            )
    }
}

/// Pill with an optional icon. The label is capped at the card width with an ellipsis and the
/// full value is on hover, so a 60-char S3 host can never push its row off the card.
fn capture_chip(
    id: &'static str,
    label: String,
    fg: Hsla,
    bg: Hsla,
    icon: Option<AppIcon>,
) -> impl IntoElement {
    let tip = label.clone();
    div()
        .id(id)
        .max_w(px(420.))
        .min_w_0()
        .px_2()
        .py_0p5()
        .rounded_full()
        .bg(bg)
        .flex()
        .items_center()
        .gap_1()
        .type_caption()
        .text_color(fg)
        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
        .children(icon.map(|name| div().flex_shrink_0().child(app_icon(name, 12.0, fg))))
        .child(div().min_w_0().truncate().child(label))
}

#[cfg(test)]
mod tests {
    // Explicit imports: a glob here would pull in the GPUI element builder surface and make
    // rustc exhaust its recursion budget on `#[test]`.
    use super::{
        BODY_PAD_X, BODY_PAD_Y, CANCEL_MIN_WIDTH, CAPTURE_POPUP_MIN_HEIGHT, CAPTURE_POPUP_MIN_WIDTH,
        CAPTURE_POPUP_SIZE, DOWNLOAD_LATER_MIN_WIDTH, FOOTER_GAP, LINE_HEIGHT, QUEUE_CHEVRON_WIDTH,
        START_DOWNLOAD_MIN_WIDTH, body_viewport_height, confirm_pending_add_command, desired_height,
        max_body_scroll, measure_body_stack,
    };
    use crate::i18n::{Locale, TextKey, tr};
    use crate::placement::{MonitorArea, centered_popup_rect, Rect};
    use crate::text_metrics::BODY_ADVANCE;
    use magicdown_protocol::{
        DaemonCommand, DownloadCategory, DownloadTaskKind, PendingAddPayload,
    };
    use std::path::PathBuf;

    fn pending() -> PendingAddPayload {
        PendingAddPayload {
            pending_add_id: "pend-1".into(),
            url: "https://origin.example/old.zip".into(),
            filename_hint: Some("old.zip".into()),
            category: DownloadCategory::Archives,
            save_dir: PathBuf::from(r"C:\Downloads"),
            task_kind: DownloadTaskKind::Http,
            has_auth_context: true,
            total_bytes: None,
            resumable: None,
            mime: None,
            source_host: None,
            source_label: None,
        }
    }

    #[test]
    fn confirm_command_carries_the_edited_field_values() {
        let command = confirm_pending_add_command(
            &pending(),
            "https://edited.example/new.zip".into(),
            "new.zip".into(),
            r"C:\Edited".into(),
            "keep me".into(),
            DownloadCategory::Videos,
            Some("q1".into()),
            false,
        );
        match command {
            DaemonCommand::ConfirmPendingAdd {
                pending_add_id,
                url,
                filename_override,
                save_dir,
                category,
                connections,
                start_immediately,
                task_kind,
                note,
                queue_id,
            } => {
                assert_eq!(pending_add_id, "pend-1");
                assert_eq!(url.as_deref(), Some("https://edited.example/new.zip"));
                assert_eq!(filename_override.as_deref(), Some("new.zip"));
                assert_eq!(save_dir, Some(PathBuf::from(r"C:\Edited")));
                assert_eq!(category, Some(DownloadCategory::Videos));
                assert_eq!(connections, None);
                assert!(!start_immediately);
                assert_eq!(task_kind, Some(DownloadTaskKind::Http));
                assert_eq!(note.as_deref(), Some("keep me"));
                assert_eq!(queue_id.as_deref(), Some("q1"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn empty_optional_fields_keep_the_pending_values() {
        let command = confirm_pending_add_command(
            &pending(),
            "https://origin.example/old.zip".into(),
            String::new(),
            String::new(),
            String::new(),
            DownloadCategory::Archives,
            None,
            true,
        );
        match command {
            DaemonCommand::ConfirmPendingAdd {
                url,
                filename_override,
                save_dir,
                note,
                start_immediately,
                ..
            } => {
                assert_eq!(url.as_deref(), Some("https://origin.example/old.zip"));
                assert_eq!(filename_override, None);
                assert_eq!(save_dir, None);
                assert_eq!(note, None);
                assert!(start_immediately);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn capture_height_grows_for_wrapped_content_and_is_capped_by_the_work_area() {
        let p = pending();
        let base = desired_height(&p, Locale::En, false, false, "", None, false);
        assert_eq!(base, CAPTURE_POPUP_SIZE.1);
        // Long filename in the info card.
        let mut long_name = p.clone();
        long_name.filename_hint = Some(
            "A_very_long_descriptive_archive_filename_for_testing_the_capture_confirmation_modal_2026-12-18.zip"
                .repeat(3),
        );
        let long = desired_height(&long_name, Locale::En, false, false, "", None, false);
        assert!(
            long >= base + 18.0,
            "wrapped filename must grow the dialog when it exceeds the base design ({base} -> {long})"
        );
        // Long daemon/validation error wraps and grows instead of clipping.
        let err = "Network error: ".to_string() + &"details ".repeat(80);
        let with_error = desired_height(
            &p,
            Locale::En,
            false,
            false,
            "",
            Some(err.as_str()),
            false,
        );
        assert!(with_error > base + 36.0);
        // A one-line validation error fits inside the 600 px design slack without clipping.
        let invalid = desired_height(&p, Locale::En, false, false, "not a link", None, false);
        assert_eq!(invalid, base);
        // Expanded description and category menu reserve room.
        assert!(
            desired_height(&p, Locale::En, true, false, "", None, false) >= base + 20.0
        );
        assert!(
            desired_height(&p, Locale::En, false, false, "", None, true) > base + 80.0
        );
        // A short 1366x768@150% work area caps the dialog height instead of overflowing.
        let small = [MonitorArea {
            index: 0,
            bounds: Rect::new(0.0, 0.0, 911.0, 512.0),
            work: Rect::new(0.0, 0.0, 911.0, 480.0),
            scale: 1.5,
            primary: true,
        }];
        let (_, rect) =
            centered_popup_rect((CAPTURE_POPUP_SIZE.0, with_error), None, &small).unwrap();
        assert!(rect.h <= 480.0);
        assert!(rect.y >= 0.0 && rect.bottom() <= 480.0);
    }

    fn conservative_width(text: &str) -> f32 {
        text.chars().count() as f32 * BODY_ADVANCE
    }

    #[test]
    fn footer_actions_fit_both_locales_at_the_popup_minimum_width_without_clipping() {
        let content_width = CAPTURE_POPUP_MIN_WIDTH - 2.0 - 2.0 * BODY_PAD_X;
        let short_chrome = 2.0 + 24.0; // border_1 + px_3
        let start_chrome = 2.0 + 32.0 + 13.0 + 6.0; // border + px_4 + icon + gap_1p5
        for loc in [Locale::En, Locale::Vi] {
            let cancel = conservative_width(tr(loc, TextKey::Cancel));
            assert!(
                CANCEL_MIN_WIDTH >= cancel + short_chrome,
                "{loc:?} Cancel label needs more than {CANCEL_MIN_WIDTH}px"
            );
            let later = conservative_width(tr(loc, TextKey::CaptureDownloadLater));
            assert!(
                DOWNLOAD_LATER_MIN_WIDTH >= later + short_chrome,
                "{loc:?} Download-later label needs more than {DOWNLOAD_LATER_MIN_WIDTH}px"
            );
            let start = conservative_width(tr(loc, TextKey::CaptureStartDownload));
            assert!(
                START_DOWNLOAD_MIN_WIDTH >= start + start_chrome,
                "{loc:?} Start-download label needs more than {START_DOWNLOAD_MIN_WIDTH}px"
            );
            let group_width = DOWNLOAD_LATER_MIN_WIDTH
                + QUEUE_CHEVRON_WIDTH
                + FOOTER_GAP
                + CANCEL_MIN_WIDTH
                + FOOTER_GAP
                + START_DOWNLOAD_MIN_WIDTH;
            assert!(
                group_width <= content_width,
                "{loc:?} footer actions need {group_width}px, only {content_width}px available"
            );
        }
    }

    #[test]
    fn narrow_short_body_scrolls_so_the_last_row_is_reachable_above_the_footer() {
        let mut p = pending();
        p.url = "https://example.com/_archive_filename_for_testing_the_capture_confirmation_modal_2026-12-18.zip".into();
        p.filename_hint = Some(
            "A_very_long_descriptive_archive_filename_for_testing_the_capture_confirmation_modal_2026-12-18.zip".into(),
        );
        let stack = measure_body_stack(
            CAPTURE_POPUP_MIN_WIDTH,
            &p,
            Locale::En,
            false,
            false,
            "",
            None,
        );
        let viewport = body_viewport_height(CAPTURE_POPUP_MIN_HEIGHT);
        assert!(
            stack.content_height > viewport,
            "narrow/short content ({}) must overflow its {viewport}px viewport",
            stack.content_height
        );
        let scroll = max_body_scroll(CAPTURE_POPUP_MIN_HEIGHT, stack.content_height);
        assert!(scroll > 0.0);
        // At the maximum scroll offset the last row's bottom sits above the footer with
        // the body's bottom padding still intact, so the user can reach it fully.
        let last_row_bottom = stack.content_height - BODY_PAD_Y - scroll;
        assert!(last_row_bottom <= viewport - BODY_PAD_Y + 0.01);
        assert!(last_row_bottom - LINE_HEIGHT >= 0.0);
        // At the design size the same content fits, so no scrollbar is rendered there.
        let fitted = desired_height(&p, Locale::En, false, false, "", None, false);
        assert!(
            stack.content_height <= body_viewport_height(fitted),
            "design-height dialog must fit its body without scrolling"
        );
    }
}

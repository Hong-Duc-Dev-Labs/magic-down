#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod a11y;
use gpui::prelude::FluentBuilder;
mod errors;
mod i18n;
mod icons;
mod ipc_client;
mod notifications;
mod placement;
mod platform;
mod shortcuts;
mod single_instance;
mod state;
mod text_metrics;
mod theme;
mod views;

use crate::a11y::{ControlExt, Surface};
use crate::i18n::{Locale, TextKey, tr};
use crate::icons::{AppIcon, ICON_SM, app_icon};
use crate::ipc_client::IpcClient;
use crate::notifications::{
    play_notification_sound, show_windows_toast, shutdown_notifications,
};
use crate::single_instance::{
    acquire_ui_singleton, create_open_settings_signal, forward_focus_request,
    parse_pending_add_arg, take_open_settings_request, wait_open_settings_request,
};
use crate::state::{AddModalTab, AppState, EditPrefillState};
use crate::theme::{AppPalette, FONT_MONO, FONT_UI, TypographyExt, register_bundled_fonts};
use crate::views::capture_popup::{CAPTURE_POPUP_SIZE, CapturePopupView};
use crate::views::completion_popup::{COMPLETION_POPUP_SIZE, CompletionPopupView};
use crate::views::progress_popup::ProgressPopupView;
use crate::views::queue_scheduler_modal::post_action_label;
use crate::views::settings::{CategoryRuleInputs, ProxyInputs};
use gpui::*;
use gpui_component::ThemeMode as ComponentThemeMode;
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::tooltip::Tooltip;
use gpui_component::{Icon, IconName, Root, TitleBar};
use magicdown_protocol::{DaemonCommand, DownloadStatus, UpdateDownloadRequest};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

actions!(
    magicdown,
    [
        OpenAddUrl,
        FocusSearch,
        TogglePauseSelected,
        RemoveSelected,
        OpenSettings,
        CloseModal
    ]
);

struct MagicDownApp {
    state: Entity<AppState>,
    ipc: IpcClient,
    search_input: Entity<InputState>,
    // Lazy modal inputs — never allocated on cold-start until modal is opened
    add_url_input: Option<Entity<InputState>>,
    add_dir_input: Option<Entity<InputState>>,
    add_filename_input: Option<Entity<InputState>>,
    add_note_input: Option<Entity<InputState>>,
    add_sha_input: Option<Entity<InputState>>,
    batch_pattern_input: Option<Entity<InputState>>,
    import_text_input: Option<Entity<InputState>>,
    grabber_url_input: Option<Entity<InputState>>,
    grabber_ext_input: Option<Entity<InputState>>,
    queue_name_input: Option<Entity<InputState>>,
    sched_start_input: Option<Entity<InputState>>,
    sched_stop_input: Option<Entity<InputState>>,
    proxy_pac_input: Option<Entity<InputState>>,
    proxy_host_input: Option<Entity<InputState>>,
    proxy_user_input: Option<Entity<InputState>>,
    proxy_pass_input: Option<Entity<InputState>>,
    aria2_port_input: Option<Entity<InputState>>,
    aria2_token_input: Option<Entity<InputState>>,
    rule_name_input: Option<Entity<InputState>>,
    rule_pattern_inputs: Vec<Entity<InputState>>,
    rule_subs: Vec<Subscription>,
    rule_editor_epoch: u64,
    edit_url_input: Option<Entity<InputState>>,
    edit_headers_input: Option<Entity<InputState>>,
    edit_user_agent_input: Option<Entity<InputState>>,
    edit_referrer_input: Option<Entity<InputState>>,
    edit_cookies_input: Option<Entity<InputState>>,
    focus_handle: FocusHandle,
    /// Add-form generation whose lazily created inputs have already been cleared.
    add_form_epoch: u64,
    /// Focus handle of the downloads table; owns the `DownloadTable` key context so
    /// `space`/`delete` rehearse only while the list (never a text field) has focus.
    table_focus: FocusHandle,
    /// Last gpui-component theme key applied (mode plus the exact high-contrast system
    /// colors), so `Theme::change` only runs on an actual change — switching between two
    /// dark high-contrast schemes must repaint the widgets too.
    component_theme: Option<(ComponentThemeMode, Option<crate::theme::SystemColors>)>,
    /// Last observed `show_settings`, so the aria2 status is requested on the false→true edge
    /// whichever surface opened the dialog (tray event, `Ctrl+,`, toolbar).
    settings_open_seen: bool,
    /// Whether a modal dialog was open on the previous state tick, so opening focuses its first
    /// field and closing restores focus to the search box or the downloads table.
    modal_was_open: bool,
    /// Search box focus handle captured when a modal opened while search owned focus.
    focus_before_modal: Option<FocusHandle>,
    /// Floating popup windows; `None` means the window is not currently open.
    capture_window: Option<WindowHandle<Root>>,
    capture_window_pending: Option<String>,
    progress_window: Option<WindowHandle<ProgressPopupView>>,
    /// Last placed full rect + scale of the progress popup, so a work-area, taskbar, DPI or
    /// monitor change re-applies even when the popup's own height is unchanged.
    progress_popup_rect: Option<placement::PopupRectKey>,
    completion_window: Option<WindowHandle<CompletionPopupView>>,
    /// Last placed full rect + scale of the completion popup.
    completion_popup_rect: Option<placement::PopupRectKey>,
    /// Monitor index of the main window, refreshed only while a popup needs it.
    owner_monitor: Option<usize>,
    /// Event channel for the shell timer (toast clicks, `--open-settings`, toast changes).
    wake_tx: tokio::sync::mpsc::UnboundedSender<Wake>,
    /// Last earliest toast expiry sent to the timer, so ordinary 5 Hz progress ticks do not
    /// keep waking it; only a changed deadline (toast added/removed/expired) does.
    last_toast_deadline: Option<i64>,
    /// Memoized progress popup height + the stable wrap-affecting inputs it was measured for.
    progress_height_memo: Option<(Vec<(String, usize, usize)>, f32)>,
    /// Memoized completion popup height + the card id/locale it was measured for.
    completion_height_memo: Option<((String, Locale), f32)>,
    /// Per-field edit-modal dirty tracking against the last prefilled value, so deferred
    /// GPUI `InputEvent::Change` echoes stay clean and a late `DownloadDetails` prefill only
    /// fills fields the user never edited.
    edit_prefill: EditPrefillState,
    /// Last queue-name / schedule-input reset epochs consumed from state.
    queue_name_epoch: u64,
    sched_input_epoch: u64,
    _subscriptions: Vec<Subscription>,
}

/// Events that wake the shell timer immediately instead of waiting for its next deadline.
#[derive(Debug, Clone, Copy)]
enum Wake {
    ToastClick,
    OpenSettings,
    ToastsChanged,
}

impl MagicDownApp {
    fn new(
        state: Entity<AppState>,
        ipc: IpcClient,
        // Raw handle of the `--open-settings` handoff event (0 when unavailable).
        open_settings_signal: isize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let loc = state.read(cx).locale();
        let search_input = cx
            .new(|cx| InputState::new(window, cx).placeholder(tr(loc, TextKey::SearchPlaceholder)));

        let st_search = state.clone();
        let sub_search = cx.subscribe(&search_input, move |_this, input, ev: &InputEvent, cx| {
            if matches!(ev, InputEvent::Change) {
                let q = input.read(cx).value().to_string();
                st_search.update(cx, |s, cx| {
                    // A filtered-out row must never keep the selection (and the Delete target).
                    s.set_search_query(q);
                    cx.notify();
                });
            }
        });

        // Toast click -> focus channel. The std channel is bridged into the timer's event
        // channel by a blocking thread so the UI never polls it.
        let (toast_click_tx, toast_click_rx) = mpsc::channel::<()>();
        let (wake_tx, mut wake_rx) = tokio::sync::mpsc::unbounded_channel::<Wake>();
        let toast_wake = wake_tx.clone();
        std::thread::Builder::new()
            .name("magicdown-toast-click".into())
            .spawn(move || {
                while toast_click_rx.recv().is_ok() {
                    if toast_wake.send(Wake::ToastClick).is_err() {
                        break;
                    }
                }
            })
            .ok();
        // A second launch carrying `--open-settings` sets a Win32 event; wait on it in the
        // background instead of polling WaitForSingleObject inside the old 120 ms loop.
        if open_settings_signal != 0 {
            let settings_wake = wake_tx.clone();
            std::thread::Builder::new()
                .name("magicdown-open-settings".into())
                .spawn(move || {
                    while wait_open_settings_request(open_settings_signal) {
                        let _ = take_open_settings_request(open_settings_signal);
                        if settings_wake.send(Wake::OpenSettings).is_err() {
                            break;
                        }
                    }
                })
                .ok();
        }
        let st_focus_poll = state.clone();
        let st_timer = state.clone();
        cx.spawn(async move |_this, cx| {
            let mut next_high_contrast = Instant::now() + Duration::from_secs(1);
            let mut last_popup_check = Instant::now();
            let mut last_anim_tick = Instant::now();
            loop {
                let now_ms = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map(|d| d.as_millis() as i64)
                    .unwrap_or(0);
                let (toast_deadline, popups_wanted, anim_wanted) = st_timer
                    .update(cx, |s, _| {
                        (
                            s.toasts.iter().map(|t| t.expires_at_ms).min(),
                            (s.active_count > 0
                                && s.settings.progress_popup_enabled
                                && !s.progress_popup_dismissed)
                                || s.completion_visible(),
                            s.needs_animation_tick(),
                        )
                    })
                    .unwrap_or((None, false, false));
                let now = Instant::now();
                let mut wait = next_high_contrast
                    .saturating_duration_since(now)
                    .max(Duration::from_millis(1));
                if let Some(deadline) = toast_deadline {
                    wait = wait.min(Duration::from_millis(
                        (deadline - now_ms).clamp(1, 60_000) as u64,
                    ));
                }
                if popups_wanted {
                    let since = now.saturating_duration_since(last_popup_check);
                    wait = wait.min(
                        Duration::from_millis(250)
                            .saturating_sub(since)
                            .max(Duration::from_millis(1)),
                    );
                }
                // An animating row only needs a 5 Hz phase tick, never a per-frame repaint.
                if anim_wanted {
                    let since = now.saturating_duration_since(last_anim_tick);
                    wait = wait.min(
                        views::ANIMATION_TICK
                            .saturating_sub(since)
                            .max(Duration::from_millis(1)),
                    );
                }
                let mut clicked = false;
                let mut open_settings = false;
                tokio::select! {
                    _ = cx.background_executor().timer(wait) => {}
                    wake = wake_rx.recv() => {
                        match wake {
                            Some(Wake::ToastClick) => clicked = true,
                            Some(Wake::OpenSettings) => open_settings = true,
                            Some(Wake::ToastsChanged) => {}
                            None => break,
                        }
                    }
                }
                let now = Instant::now();
                let high_contrast_due = now >= next_high_contrast;
                // Read Win32 system parameters BEFORE taking the state lock.
                let colors = if high_contrast_due {
                    next_high_contrast = now + Duration::from_secs(1);
                    Some(platform::high_contrast_colors())
                } else {
                    None
                };
                // Re-check popup placement only while a popup is open and at most ~4x/s.
                let refresh_popups = popups_wanted
                    && now.saturating_duration_since(last_popup_check) >= Duration::from_millis(240);
                if refresh_popups {
                    last_popup_check = now;
                }
                let tick_animation = anim_wanted
                    && now.saturating_duration_since(last_anim_tick) >= views::ANIMATION_TICK;
                if tick_animation {
                    last_anim_tick = now;
                }
                let _ = st_focus_poll.update(cx, |s, cx| {
                    let mut changed = false;
                    if tick_animation {
                        s.animation_phase = s.animation_phase.wrapping_add(1);
                        changed = true;
                    }
                    if clicked {
                        s.focus_requested = true;
                        changed = true;
                    }
                    if open_settings {
                        s.open_settings();
                        s.focus_requested = true;
                        changed = true;
                    }
                    if let Some(colors) = colors
                        && s.system_colors != colors
                    {
                        s.system_colors = colors;
                        changed = true;
                    }
                    // Toasts are transient: the shell timer reaps them at their expiry.
                    if s.expire_toasts() {
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if refresh_popups {
                    let _ = _this.update(cx, |this, cx| this.refresh_open_popup_rects(cx));
                }
            }
        })
        .detach();

        let sub_state = cx.observe_in(&state, window, move |this, st, window, cx| {
            let mut need_activate = false;
            let mut pending_url: Option<String> = None;
            let mut need_add_inputs = false;
            let mut need_grabber_inputs = false;
            let mut need_queue_inputs = false;
            let mut need_proxy_inputs = false;
            let mut need_edit_inputs = false;
            let mut edit_prefill: Option<(String, String, String, String, String)> = None;
            let mut profile_update: Option<(String, String)> = None;
            let mut edit_details_request: Option<String> = None;
            let mut details_refresh: Option<String> = None;
            let mut pending_notif = None;
            let mut pending_sound = None;
            let mut capture_pending_id: Option<String> = None;
            let mut want_progress = false;
            let mut want_completion = false;
            let mut add_form_epoch = 0;
            let mut add_form_dir = String::new();
            let mut toast_deadline_after: Option<i64> = None;
            let mut edit_open = false;
            let mut queue_name_epoch = 0;
            let mut sched_input_epoch = 0;
            let mut rule_editor_epoch = 0;
                let mut toast_notif_enabled = false;
                let mut sound_notif_enabled = false;
                let mut custom_sound = None;
                let mut settings_open = false;

            st.update(cx, |s, _| {
                if s.focus_requested {
                    s.focus_requested = false;
                    need_activate = true;
                }
                if s.show_add_modal {
                    need_add_inputs = true;
                    add_form_epoch = s.add_form_epoch;
                    add_form_dir = s.add_save_dir.clone();
                    // Consume prefill URL once so user edits in `add_url_input` are never overwritten
                    // on subsequent 200ms ProgressBatch state notifications.
                    if !s.add_url.is_empty() {
                        pending_url = Some(std::mem::take(&mut s.add_url));
                    }
                }
                if s.show_grabber_modal {
                    need_grabber_inputs = true;
                }
                if s.show_queue_modal {
                    need_queue_inputs = true;
                }
                if s.show_settings {
                    need_proxy_inputs = true;
                    rule_editor_epoch = s.rule_editor_epoch;
                }
                if s.show_edit_modal {
                    need_edit_inputs = true;
                    if !s.edit_details_ready && !s.edit_details_requested {
                        s.edit_details_requested = true;
                        edit_details_request = s.edit_id.clone();
                    }
                    if s.edit_prefill_pending {
                        s.edit_prefill_pending = false;
                        edit_prefill = Some((
                            std::mem::take(&mut s.edit_url),
                            std::mem::take(&mut s.edit_headers),
                            std::mem::take(&mut s.edit_user_agent),
                            std::mem::take(&mut s.edit_referrer),
                            std::mem::take(&mut s.edit_cookies),
                        ));
                    }
                }
                profile_update = s.pending_profile_update.take();
                details_refresh = s.pending_details_refresh.take();
                pending_notif = s.pending_notification.take();
                pending_sound = s.pending_sound.take();
                toast_notif_enabled = s.settings.toast_notifications_enabled;
                sound_notif_enabled = s.settings.sound_notifications_enabled;
                custom_sound = s.settings.notification_sound.clone();
                capture_pending_id = s.pending_add.as_ref().map(|p| p.pending_add_id.clone());
                want_progress = s.active_count > 0
                    && s.settings.progress_popup_enabled
                    && !s.progress_popup_dismissed;
                want_completion = s.completion_visible();
                settings_open = s.show_settings;
                toast_deadline_after = s.toasts.iter().map(|t| t.expires_at_ms).min();
                edit_open = s.show_edit_modal;
                queue_name_epoch = s.queue_name_epoch;
                sched_input_epoch = s.sched_input_epoch;
            });
            if !edit_open {
                this.edit_prefill.reset();
            }
            if this.queue_name_epoch != queue_name_epoch {
                this.queue_name_epoch = queue_name_epoch;
                if let Some(input) = &this.queue_name_input {
                    input.update(cx, |input, cx| input.set_value(String::new(), window, cx));
                }
            }
            if this.sched_input_epoch != sched_input_epoch {
                this.sched_input_epoch = sched_input_epoch;
                for input in [this.sched_start_input.as_ref(), this.sched_stop_input.as_ref()]
                    .into_iter()
                    .flatten()
                {
                    input.update(cx, |input, cx| input.set_value(String::new(), window, cx));
                }
            }
            // Wake the timer only when the earliest toast expiry actually moved.
            if toast_deadline_after != this.last_toast_deadline {
                this.last_toast_deadline = toast_deadline_after;
                let _ = this.wake_tx.send(Wake::ToastsChanged);
            }
            // aria2 status is fetched whenever Settings becomes visible, from any entry point.
            if settings_open && !this.settings_open_seen {
                this.ipc.send(DaemonCommand::GetAria2Status);
            }
            this.settings_open_seen = settings_open;

            if need_add_inputs {
                this.ensure_add_inputs(window, cx);
            }
            if this.add_form_epoch != add_form_epoch {
                this.add_form_epoch = add_form_epoch;
                // A fresh add session: no stale checksum, folder, file name, note or batch text.
                for entity in [
                    this.add_url_input.as_ref(),
                    this.add_dir_input.as_ref(),
                    this.add_filename_input.as_ref(),
                    this.add_note_input.as_ref(),
                    this.add_sha_input.as_ref(),
                    this.batch_pattern_input.as_ref(),
                    this.import_text_input.as_ref(),
                ] {
                    if let Some(input) = entity {
                        input.update(cx, |input, cx| input.set_value(String::new(), window, cx));
                    }
                }
                // ...except the save folder, which starts at the configured default.
                if let Some(input) = this.add_dir_input.as_ref()
                    && !add_form_dir.is_empty()
                {
                    input.update(cx, |input, cx| {
                        input.set_value(add_form_dir.clone(), window, cx)
                    });
                }
            }
            if need_grabber_inputs {
                this.ensure_grabber_inputs(window, cx);
            }
            if need_queue_inputs {
                this.ensure_queue_inputs(window, cx);
            }
            if need_proxy_inputs {
                this.ensure_proxy_inputs(window, cx);
            }
            if settings_open && this.rule_editor_epoch != rule_editor_epoch {
                this.rule_editor_epoch = rule_editor_epoch;
                this.rebuild_rule_inputs(window, cx);
            }
            if need_edit_inputs {
                this.ensure_edit_inputs(window, cx);
            }
            if let Some((url, headers, ua, referrer, cookies)) = edit_prefill {
                for (field, entity, value) in [
                    (EditPrefillState::URL, this.edit_url_input.as_ref(), url),
                    (EditPrefillState::HEADERS, this.edit_headers_input.as_ref(), headers),
                    (EditPrefillState::USER_AGENT, this.edit_user_agent_input.as_ref(), ua),
                    (EditPrefillState::REFERRER, this.edit_referrer_input.as_ref(), referrer),
                    (EditPrefillState::COOKIES, this.edit_cookies_input.as_ref(), cookies),
                ] {
                    if let Some(inp) = entity
                        && let Some(value) = this.edit_prefill.begin_prefill(field, value)
                    {
                        inp.update(cx, |inp, cx| inp.set_value(value, window, cx));
                    }
                }
            }
            if let Some((kind, title, body)) = pending_notif {
                if toast_notif_enabled {
                    show_windows_toast(
                        &title,
                        &body,
                        kind == notifications::NotificationKind::Failed,
                        Some(toast_click_tx.clone()),
                    );
                }
            }
            // Sound has its own path: the completion card suppresses the toast, not the chime,
            // and Focus Assist / quiet hours / presentation mode mute it.
            if let Some(kind) = pending_sound
                && notifications::sound_allowed(
                    sound_notif_enabled,
                    platform::user_notification_state(),
                )
            {
                play_notification_sound(kind, custom_sound.as_deref());
            }
            if need_activate {
                window.activate_window();
            }
            if let Some(u) = pending_url
                && let Some(inp_entity) = &this.add_url_input
            {
                let cur = inp_entity.read(cx).value().to_string();
                if cur != u {
                    inp_entity.update(cx, |inp, cx| inp.set_value(u, window, cx));
                }
            }
            this.sync_modal_focus(window, cx);
            // Only touch Win32 monitor lookup while a popup exists or is becoming visible.
            let popup_possible = capture_pending_id.is_some()
                || want_progress
                || want_completion
                || this.capture_window.is_some()
                || this.progress_window.is_some()
                || this.completion_window.is_some();
            let owner_monitor = popup_possible
                .then(|| platform::window_monitor_index(window))
                .flatten();
            this.owner_monitor = owner_monitor;
            this.sync_popup_windows(
                capture_pending_id,
                want_progress,
                want_completion,
                owner_monitor,
                cx,
            );
            if let Some(id) = edit_details_request {
                this.ipc.send(DaemonCommand::GetDownloadDetails { id });
            }
            if let Some(id) = details_refresh {
                this.ipc.send(DaemonCommand::GetDownloadDetails { id });
            }
            if let Some((id, profile)) = profile_update {
                this.ipc
                    .send(DaemonCommand::UpdateDownload(UpdateDownloadRequest {
                        id,
                        url: None,
                        headers: None,
                        clear_headers: false,
                        user_agent: None,
                        referrer: None,
                        cookies: None,
                        proxy: None,
                        reset_progress: false,
                        client_profile: Some(profile),
                    }));
            }
            cx.notify();
        });

        let focus_handle = cx.focus_handle();
        let table_focus = cx.focus_handle();
        table_focus.focus(window);
        let sub_appearance = cx.observe_window_appearance(window, |this, window, cx| {
            this.sync_component_theme(window, cx);
        });
        Self {
            state,
            ipc,
            search_input,
            add_url_input: None,
            add_dir_input: None,
            add_filename_input: None,
            add_note_input: None,
            add_sha_input: None,
            capture_window: None,
            capture_window_pending: None,
            batch_pattern_input: None,
            import_text_input: None,
            grabber_url_input: None,
            grabber_ext_input: None,
            queue_name_input: None,
            sched_start_input: None,
            sched_stop_input: None,
            proxy_pac_input: None,
            proxy_host_input: None,
            proxy_user_input: None,
            proxy_pass_input: None,
            aria2_port_input: None,
            aria2_token_input: None,
            rule_name_input: None,
            rule_pattern_inputs: Vec::new(),
            rule_subs: Vec::new(),
            rule_editor_epoch: 0,
            edit_url_input: None,
            edit_headers_input: None,
            edit_user_agent_input: None,
            edit_referrer_input: None,
            edit_cookies_input: None,
            focus_handle,
            table_focus,
            add_form_epoch: 0,
            component_theme: None,
            // Starts false so a launch with `--open-settings` requests the aria2 status on the
            // first state tick, exactly like opening the dialog later.
            settings_open_seen: false,
            modal_was_open: false,
            focus_before_modal: None,
            progress_window: None,
            progress_popup_rect: None,
            completion_window: None,
            completion_popup_rect: None,
            owner_monitor: None,
            wake_tx,
            last_toast_deadline: None,
            progress_height_memo: None,
            completion_height_memo: None,
            edit_prefill: EditPrefillState::default(),
            queue_name_epoch: 0,
            sched_input_epoch: 0,
            _subscriptions: vec![sub_search, sub_state, sub_appearance],
        }
    }

    /// gpui-component draws text inputs, checkboxes and dialogs from its own global theme, which
    /// `gpui_component::init` syncs once from the Windows appearance. Keep that theme in step with
    /// `settings.theme` (resolving `System` from the live window appearance), otherwise a light
    /// Windows with the app set to dark renders input text at ~1:1 contrast.
    fn sync_component_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (mode, appearance) = {
            let st = self.state.read(cx);
            (st.settings.theme, window.appearance())
        };
        // The live system colors ride in the key: two dark high-contrast schemes (Night sky →
        // Aquatic) must repaint the inputs, not just the views.
        let system = platform::high_contrast_colors();
        let key = crate::theme::component_theme_key(mode, appearance, system);
        if self.component_theme != Some(key) {
            self.component_theme = Some(key);
            gpui_component::Theme::change(key.0, Some(window), cx);
            // `Theme::change` restores gpui-component's bundled greys; paint its widgets with the
            // same palette as the views (Catppuccin, or system colors in high contrast).
            let palette = match system {
                Some(system) => crate::theme::AppPalette::high_contrast(system),
                None => crate::theme::AppPalette::for_setting(mode, appearance),
            };
            crate::theme::apply_component_theme(palette, cx);
        }
    }

    fn ensure_add_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.add_url_input.is_none() {
            let input = cx
                .new(|cx| InputState::new(window, cx).placeholder("https://example.com/file.zip"));
            // The footer button and the inline URL message are derived from this value, so
            // every keystroke must repaint the dialog instead of waiting for a daemon tick.
            // The state also drops probe/media results for the address just replaced.
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.state.update(cx, |s, cx| {
                        s.on_add_url_edited(&value);
                        cx.notify();
                    });
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.add_url_input = Some(input);
        }
        if self.add_dir_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(r"C:\Users\You\Downloads")
            });
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.state.update(cx, |s, cx| {
                        s.on_add_save_dir_changed(&value);
                        cx.notify();
                    });
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.add_dir_input = Some(input);
        }
        if self.add_filename_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.add_filename_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::AddFilenamePlaceholder))
            }));
        }
        if self.add_note_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.add_note_input = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .multi_line(true)
                    .placeholder(tr(loc, TextKey::AddNotePlaceholder))
            }));
        }
        if self.add_sha_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.add_sha_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::ExpectedSha256Optional))
            }));
        }
        if self.batch_pattern_input.is_none() {
            self.batch_pattern_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder("https://example.com/part_[01..10].zip")
            }));
        }
        if self.import_text_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.import_text_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::ImportTextPlaceholder))
            }));
        }
    }

    fn ensure_grabber_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.grabber_url_input.is_none() {
            self.grabber_url_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder("https://example.com/downloads/")
            }));
        }
        if self.grabber_ext_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.grabber_ext_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::GrabberExtPlaceholder))
            }));
        }
    }

    fn ensure_queue_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.queue_name_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.queue_name_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::QueueNamePlaceholder))
            }));
        }
        if self.sched_start_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.sched_start_input = Some(cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::StartTimeHhmm))
            }));
        }
        if self.sched_stop_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.sched_stop_input =
                Some(cx.new(|cx| {
                    InputState::new(window, cx).placeholder(tr(loc, TextKey::StopTimeHhmm))
                }));
        }
    }

    /// Rebuilds the category-rule editor text inputs from the open draft. Called only when
    /// the editor opens or changes shape (pattern added/removed), never per keystroke.
    fn rebuild_rule_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.rule_name_input = None;
        self.rule_pattern_inputs.clear();
        self.rule_subs.clear();
        let Some(draft) = self.state.read(cx).rule_editor.clone() else {
            return;
        };
        let loc = self.state.read(cx).locale();
        let name_placeholder = tr(loc, TextKey::CategoryRuleNamePlaceholder);
        let initial_name = draft.name.clone();
        let name_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(name_placeholder);
            input.set_value(initial_name, window, cx);
            input
        });
        let name_sub = cx.subscribe(&name_input, |this, input, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                let value = input.read(cx).value().to_string();
                this.state.update(cx, |s, cx| {
                    if let Some(draft) = s.rule_editor.as_mut() {
                        draft.name = value.clone();
                    }
                    cx.notify();
                });
            }
        });
        self.rule_subs.push(name_sub);
        self.rule_name_input = Some(name_input);

        let pattern_placeholder = tr(loc, TextKey::CategoryRulePatternPlaceholder);
        for (index, pattern) in draft.patterns.iter().enumerate() {
            let initial = pattern.pattern.clone();
            let input = cx.new(|cx| {
                let mut input = InputState::new(window, cx).placeholder(pattern_placeholder);
                input.set_value(initial, window, cx);
                input
            });
            let sub = cx.subscribe(&input, move |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.state.update(cx, |s, cx| {
                        if let Some(draft) = s.rule_editor.as_mut()
                            && let Some(pattern) = draft.patterns.get_mut(index)
                        {
                            pattern.pattern = value.clone();
                        }
                        cx.notify();
                    });
                }
            });
            self.rule_subs.push(sub);
            self.rule_pattern_inputs.push(input);
        }
    }

    fn ensure_proxy_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let proxy = self.state.read(cx).settings.proxy.clone();
        if self.proxy_pac_input.is_none() {
            let init = proxy.pac_url.unwrap_or_default();
            self.proxy_pac_input = Some(cx.new(|cx| {
                let mut inp =
                    InputState::new(window, cx).placeholder("https://proxy.local/proxy.pac");
                if !init.is_empty() {
                    inp.set_value(init, window, cx);
                }
                inp
            }));
        }
        if self.proxy_host_input.is_none() {
            let init = match (proxy.host, proxy.port) {
                (Some(h), Some(p)) => format!("{h}:{p}"),
                (Some(h), None) => h,
                _ => String::new(),
            };
            self.proxy_host_input = Some(cx.new(|cx| {
                let mut inp = InputState::new(window, cx).placeholder("127.0.0.1:8080");
                if !init.is_empty() {
                    inp.set_value(init, window, cx);
                }
                inp
            }));
        }
        if self.proxy_user_input.is_none() {
            let init = proxy.username.unwrap_or_default();
            let loc = self.state.read(cx).locale();
            self.proxy_user_input = Some(cx.new(|cx| {
                let mut inp = InputState::new(window, cx)
                    .placeholder(tr(loc, TextKey::ProxyUserPlaceholder));
                if !init.is_empty() {
                    inp.set_value(init, window, cx);
                }
                inp
            }));
        }
        if self.proxy_pass_input.is_none() {
            let loc = self.state.read(cx).locale();
            self.proxy_pass_input = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr(loc, TextKey::ProxyPassPlaceholder))
                    .masked(true)
            }));
        }
        if self.aria2_port_input.is_none() {
            let init = self.state.read(cx).settings.aria2_rpc_port.to_string();
            self.aria2_port_input = Some(cx.new(|cx| {
                let mut inp = InputState::new(window, cx).placeholder("6800");
                inp.set_value(init, window, cx);
                inp
            }));
        }
        if self.aria2_token_input.is_none() {
            // Secret is never prefilled from the daemon; an empty field keeps the stored token.
            let loc = self.state.read(cx).locale();
            self.aria2_token_input = Some(cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr(loc, TextKey::Aria2TokenPlaceholder))
                    .masked(true)
            }));
        }
    }

    fn ensure_edit_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit_url_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder("https://example.com/file.bin")
            });
            // The shared URL field derives its inline error from this value, so a keystroke
            // must repaint the dialog instead of waiting for the next daemon tick.
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.edit_prefill.note_change(EditPrefillState::URL, &value);
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.edit_url_input = Some(input);
        }
        let loc = self.state.read(cx).locale();
        if self.edit_headers_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::EditHeadersPlaceholder))
            });
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.edit_prefill.note_change(EditPrefillState::HEADERS, &value);
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.edit_headers_input = Some(input);
        }
        if self.edit_user_agent_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::EditUaPlaceholder))
            });
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.edit_prefill.note_change(EditPrefillState::USER_AGENT, &value);
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.edit_user_agent_input = Some(input);
        }
        if self.edit_referrer_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx).placeholder(tr(loc, TextKey::EditReferrerPlaceholder))
            });
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.edit_prefill.note_change(EditPrefillState::REFERRER, &value);
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.edit_referrer_input = Some(input);
        }
        if self.edit_cookies_input.is_none() {
            let input = cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(tr(loc, TextKey::EditCookiePlaceholder))
                    .masked(true)
            });
            let sub = cx.subscribe(&input, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let value = input.read(cx).value().to_string();
                    this.edit_prefill.note_change(EditPrefillState::COOKIES, &value);
                    cx.notify();
                }
            });
            self._subscriptions.push(sub);
            self.edit_cookies_input = Some(input);
        }
    }

    /// Opens/closes the floating capture, progress and completion windows from live daemon state.
    fn sync_popup_windows(
        &mut self,
        capture_pending_id: Option<String>,
        want_progress: bool,
        want_completion: bool,
        owner_monitor: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        // A handle can outlive its window when the OS closes the popup behind the shell's back
        // (Alt+F4 through Win32). A dead handle counts as `None`, so the popup can come back.
        if self
            .capture_window
            .as_ref()
            .is_some_and(|handle| !popup_alive(handle, cx))
        {
            self.capture_window = None;
        }
        self.owner_monitor = owner_monitor;
        if self.capture_window_pending != capture_pending_id {
            // Replacing the capture request drops the previous pending slot instead of leaving
            // it stuck in the daemon. Discarding an id the daemon already consumed is a no-op.
            if let Some(old) = self.capture_window_pending.clone()
                && capture_pending_id.as_deref() != Some(old.as_str())
            {
                self.ipc.send(DaemonCommand::DiscardPendingAdd {
                    pending_add_id: old,
                });
            }
            if let Some(handle) = self.capture_window.take() {
                let _ = handle.update(cx, |_, window, _| window.remove_window());
            }
            self.capture_window_pending = capture_pending_id.clone();
        }
        if popup_needs_open(capture_pending_id.is_some(), self.capture_window.is_some()) {
            self.capture_window = open_capture_popup(&self.state, &self.ipc, owner_monitor, cx);
            if self.capture_window.is_none() {
                // Opening failed: drop the slot instead of retrying every state tick.
                if let Some(id) = capture_pending_id.clone() {
                    self.ipc.send(DaemonCommand::DiscardPendingAdd { pending_add_id: id });
                }
                self.capture_window_pending = None;
                self.state.update(cx, |s, _| {
                    s.clear_pending_add();
                });
            }
        } else if capture_pending_id.is_none()
            && let Some(handle) = self.capture_window.take()
        {
            // No pending add any more (confirmed by the dialog, discarded elsewhere): close it.
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        if self
            .progress_window
            .as_ref()
            .is_some_and(|handle| !popup_alive(handle, cx))
        {
            self.progress_window = None;
            self.progress_popup_rect = None;
        }
        if popup_needs_open(want_progress, self.progress_window.is_some()) {
            self.progress_window = open_progress_popup(&self.state, owner_monitor, cx);
            self.progress_popup_rect = None;
        }
        if want_progress {
            self.place_progress_popup(cx);
        } else if let Some(handle) = self.progress_window.take() {
            self.progress_popup_rect = None;
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        if self
            .completion_window
            .as_ref()
            .is_some_and(|handle| !popup_alive(handle, cx))
        {
            self.completion_window = None;
            self.completion_popup_rect = None;
        }
        if popup_needs_open(want_completion, self.completion_window.is_some()) {
            self.completion_window =
                open_completion_popup(&self.state, &self.ipc, owner_monitor, cx);
            self.completion_popup_rect = None;
        }
        if want_completion {
            self.place_completion_popup(cx);
        } else if let Some(handle) = self.completion_window.take() {
            self.completion_popup_rect = None;
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
    }

    /// Re-places an open progress popup when its full rect or monitor scale moved (content
    /// height, work area, taskbar, DPI or monitor change).
    fn place_progress_popup(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.progress_window else {
            return;
        };
        let (sig, height) = {
            let st = self.state.read(cx);
            let sig = views::progress_popup::height_signature(st);
            match &self.progress_height_memo {
                Some((cached_sig, height)) if *cached_sig == sig => (None, *height),
                _ => (Some(sig), views::progress_popup::desired_height(st)),
            }
        };
        if let Some(sig) = sig {
            self.progress_height_memo = Some((sig, height));
        }
        let wanted = (views::progress_popup::POPUP_WIDTH, height);
        let monitors = platform::monitor_areas();
        let Some(key) = corner_popup_key(self.owner_monitor, &monitors, wanted) else {
            return;
        };
        if self
            .progress_popup_rect
            .is_some_and(|previous| previous.same(&key))
        {
            return;
        }
        self.progress_popup_rect = Some(key);
        let _ = handle.update(cx, |_, window, _| {
            // Pinned to the work-area bottom-right corner of the owning monitor: extra/wrapped
            // rows grow upward with the bottom margin fixed, capped to the work area.
            platform::set_popup_rect(window, key.x, key.y, key.w, key.h, key.scale);
        });
    }

    /// Re-places an open completion popup when its full rect or monitor scale moved.
    fn place_completion_popup(&mut self, cx: &mut Context<Self>) {
        let Some(handle) = self.completion_window else {
            return;
        };
        let (key, height) = {
            let st = self.state.read(cx);
            let key = st
                .current_completion()
                .map(|c| (c.id.clone(), st.locale()));
            match (&key, &self.completion_height_memo) {
                (Some(k), Some((cached_key, height))) if cached_key == k => (None, *height),
                (Some(k), None) | (Some(k), Some(_)) => {
                    (Some(k.clone()), views::completion_popup::desired_height(st))
                }
                (None, _) => (None, COMPLETION_POPUP_SIZE.1),
            }
        };
        if let Some(key) = key {
            self.completion_height_memo = Some((key, height));
        }
        let wanted = (COMPLETION_POPUP_SIZE.0, height);
        let monitors = platform::monitor_areas();
        let Some(key) = corner_popup_key(self.owner_monitor, &monitors, wanted) else {
            return;
        };
        if self
            .completion_popup_rect
            .is_some_and(|previous| previous.same(&key))
        {
            return;
        }
        self.completion_popup_rect = Some(key);
        let _ = handle.update(cx, |_, window, _| {
            platform::set_popup_rect(window, key.x, key.y, key.w, key.h, key.scale);
        });
    }

    /// Periodic re-check for the open corner popups, independent of daemon traffic.
    fn refresh_open_popup_rects(&mut self, cx: &mut Context<Self>) {
        let (want_progress, want_completion) = {
            let st = self.state.read(cx);
            (
                st.active_count > 0
                    && st.settings.progress_popup_enabled
                    && !st.progress_popup_dismissed,
                st.completion_visible(),
            )
        };
        if want_progress {
            self.place_progress_popup(cx);
        }
        if want_completion {
            self.place_completion_popup(cx);
        }
    }

    fn sync_modal_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open = self.state.read(cx).modal_open();
        if modal_focus_transition(self.modal_was_open, open) == ModalFocusTransition::None {
            return;
        }
        self.modal_was_open = open;
        if open {
            let search_handle = self.search_input.read(cx).focus_handle(cx);
            self.focus_before_modal =
                search_handle.is_focused(window).then_some(search_handle);
            self.focus_first_modal_field(window, cx);
        } else {
            match self.focus_before_modal.take() {
                Some(handle) => handle.focus(window),
                None => self.table_focus.focus(window),
            }
        }
    }

    /// Puts keyboard focus on the first interactive field of the dialog that just opened.
    fn focus_first_modal_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (show_add, show_edit, show_grabber, show_queue, show_settings, settings_tab) = {
            let st = self.state.read(cx);
            (
                st.show_add_modal,
                st.show_edit_modal,
                st.show_grabber_modal,
                st.show_queue_modal,
                st.show_settings,
                st.settings_tab as u8,
            )
        };
        if show_add {
            if let Some(input) = &self.add_url_input {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
        } else if show_edit {
            if let Some(input) = &self.edit_url_input {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
        } else if show_grabber {
            if let Some(input) = &self.grabber_url_input {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
        } else if show_queue {
            if let Some(input) = &self.queue_name_input {
                input.update(cx, |input, cx| input.focus(window, cx));
            }
        } else if show_settings {
            let handle = self.state.read(cx).controls.handle(
                cx,
                &format!("stab-{settings_tab}"),
                crate::a11y::Surface::SettingsDialog.base() + settings_tab as isize,
                true,
            );
            handle.focus(window);
        }
    }

    fn open_add_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.ensure_add_inputs(window, cx);
        if !self.modal_was_open {
            // Capture the search box as the return target before URL focuses below.
            let search_handle = self.search_input.read(cx).focus_handle(cx);
            self.focus_before_modal =
                search_handle.is_focused(window).then_some(search_handle);
            self.modal_was_open = true;
        }
        let (prefill, default_dir, default_connections) = {
            let st = self.state.read(cx);
            (
                st.settings.clipboard_prefill,
                st.settings
                    .default_download_dir
                    .to_string_lossy()
                    .to_string(),
                st.settings.default_connections,
            )
        };
        let maybe_clip = if prefill {
            cx.read_from_clipboard()
                .and_then(|c| c.text())
                .filter(|t| t.starts_with("http://") || t.starts_with("https://"))
        } else {
            None
        };
        // Every open starts from a clean session: a checksum, queue, profile, probe result,
        // note or error from the previous add must never leak onto the next download.
        self.state.update(cx, |s, cx| {
            s.reset_add_form(default_connections, default_dir);
            s.show_add_modal = true;
            s.add_modal_tab = AddModalTab::Single;
            s.clear_pending_add();
            // Consumed by the observe hook, which writes it into the lazily created input.
            s.add_url = maybe_clip.unwrap_or_default();
            cx.notify();
        });
        // Keyboard entry point: the URL field owns focus, so Tab/typing starts in the form.
        if let Some(url) = &self.add_url_input {
            url.update(cx, |input, cx| input.focus(window, cx));
        }
    }
}

impl Render for MagicDownApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_component_theme(window, cx);
        let st = self.state.read(cx);
        let loc = st.locale();
        let palette = AppPalette::resolve(st.settings.theme, window.appearance());
        let connected = st.connected;
        let post_countdown = st.post_queue_countdown;
        let clip_candidate = st.clipboard_candidate.clone();
        let show_inspector = st.show_inspector;
        let is_maximized = window.is_maximized();
        // Bulk actions are only clickable when they would change something; a no-op must not
        // toast success. Delete targets the visible selection, never a filtered-out row.
        let can_pause_all = connected && st.pauseable_count() > 0;
        let can_resume_all = connected && st.resumable_count() > 0;
        let can_remove_selected = connected && st.has_removable_selection();
        let delete_disabled_hint = (connected && !st.has_removable_selection())
            .then(|| tr(loc, TextKey::SelectRowToRemove));
        let toasts = st.toasts.clone();
        let viewport_width = f32::from(window.viewport_size().width);
        let table_width = views::download_columns::table_width_for_window(viewport_width);
        // Toolbar layout: the search pill absorbs the width deficit below ~1066 px so the
        // left actions and the native Min/Max/Close controls never clip; the Ctrl-K hint
        // drops out once the pill would leave less than a readable query field.
        let search_width = toolbar_search_width(viewport_width, loc);
        // A dialog owns the tab order while it is open; the window's own controls step aside.
        let background_tab = !st.modal_open();
        // Used by control activations that live on this view (they receive `&mut App`).
        let this_weak = cx.entity().downgrade();

        let ipc_resume_all = self.ipc.clone();
        let state_resume_all = self.state.clone();
        let ipc_pause_all = self.ipc.clone();
        let state_pause_all = self.state.clone();
        let ipc_remove_sel = self.ipc.clone();
        let this_state = self.state.clone();
        let state_dismiss = self.state.clone();
        let state_insp = self.state.clone();
        let state_queues = self.state.clone();
        let ipc_queues = self.ipc.clone();
        let state_grabber = self.state.clone();
        let state_settings = self.state.clone();

        let proxy_inputs = match (
            &self.proxy_pac_input,
            &self.proxy_host_input,
            &self.proxy_user_input,
            &self.proxy_pass_input,
        ) {
            (Some(pac), Some(hp), Some(u), Some(p)) => Some(ProxyInputs {
                pac_url: pac,
                host_port: hp,
                username: u,
                password: p,
                aria2_port: self.aria2_port_input.as_ref(),
                aria2_token: self.aria2_token_input.as_ref(),
            }),
            _ => None,
        };
        let rule_inputs = CategoryRuleInputs {
            name: self.rule_name_input.as_ref(),
            patterns: &self.rule_pattern_inputs,
        };

        div()
            .on_action(cx.listener(|this, _: &OpenAddUrl, window, cx| {
                this.open_add_modal(window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusSearch, window, cx| {
                if !this.state.read(cx).modal_open() {this.search_input.update(cx, |inp, cx| inp.focus(window, cx));}
            }))
            .on_action(cx.listener(|this, _: &TogglePauseSelected, window, cx| {
                if shortcuts::table_shortcut(&focused_key_contexts(window), "space", modal_open(&this.state.read(cx))) != Some(shortcuts::TableShortcut::TogglePause) {
                    return;
                }
                let s = this.state.read(cx);
                // Space and Delete both require an explicit, still-visible selection.
                if let Some(dl) = s.removable_selected() {
                    let id = dl.id.clone();
                    if dl.status == DownloadStatus::Downloading {
                        this.ipc.send(DaemonCommand::Pause { id });
                    } else if matches!(dl.status, DownloadStatus::Paused | DownloadStatus::Failed) {
                        this.ipc.send(DaemonCommand::Resume { id });
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &RemoveSelected, window, cx| {
                if shortcuts::table_shortcut(&focused_key_contexts(window), "delete", modal_open(&this.state.read(cx))) != Some(shortcuts::TableShortcut::Remove) {
                    return;
                }
                // Only an explicit pick is a Delete target: a selection moved by a filter
                // change belongs to the row the user never chose.
                if let Some(dl) = this.state.read(cx).removable_selected() {
                    this.ipc.send(DaemonCommand::Remove {
                        id: dl.id.clone(),
                        delete_file: false,
                    });
                }
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                let opening = !this.state.read(cx).show_settings;
                this.state.update(cx, |s, cx| {
                    if opening {
                        // One dialog at a time, no destructive confirm left armed.
                        s.open_settings();
                    } else {
                        s.close_settings();
                    }
                    cx.notify();
                });
                this.sync_modal_focus(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseModal, window, cx| {
                let mut discard_pending_id: Option<String> = None;
                this.state.update(cx, |s, cx| {
                    // Esc first disarms an inline confirm; only a second Esc closes the dialog.
                    if s.dismiss_armed_confirm() {
                        cx.notify();
                        return;
                    }
                    if s.show_settings || s.show_add_modal || s.show_grabber_modal || s.show_queue_modal || s.show_edit_modal {
                        s.close_settings();
                        s.show_add_modal = false;
                        s.show_edit_modal = false;
                        s.show_grabber_modal = false;
                        s.show_queue_modal = false;
                        s.cancel_queue_delete();
                        s.cancel_schedule_delete();
                        s.cancel_edit_destructive();
                        if let Some(p) = s.clear_pending_add() {
                            discard_pending_id = Some(p.pending_add_id);
                        }
                        cx.notify();
                    }
                });
                if let Some(pid) = discard_pending_id {
                    this.ipc.send(DaemonCommand::DiscardPendingAdd {
                        pending_add_id: pid,
                    });
                }
                this.sync_modal_focus(window, cx);
            }))
            .relative()
            .flex()
            .flex_col()
            .size_full()
            .font_family(FONT_UI)
            .bg(palette.bg)
            .text_color(palette.text)
            // Main split: Full-height Prism Sidebar + Right Workspace Column
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .child(views::sidebar::render_sidebar(
                        &self.state,
                        &self.ipc,
                        palette,
                        background_tab,
                        cx,
                    ))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .flex()
                            .flex_col()
                            // Frameless Prism Top Action Toolbar + Custom Windows Controls (48px)
                            .child(
                                div()
                                    .h(px(48.))
                                    .pl_4()
                                    .pr_2()
                                    .bg(palette.bg)
                                    .border_b_1()
                                    .border_color(palette.border)
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    // Left: Primary Indigo "+ Add URL" pill + Icon Toolbar
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .px_3()
                                                    .py_1p5()
                                                    .rounded_lg()
                                                    .bg(palette.accent)
                                                    .hover(move |s| s.bg(palette.accent_hover))
                                                    .cursor_pointer()
                                                    .flex()
                                                    .items_center()
                                                    .gap_1p5()
                                                    .type_body()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.on_accent)
                                                    .a11y(
                                                        &self.state,
                                                        cx,
                                                        loc,
                                                        palette,
                                                        "btn-add-url",
                                                        background_tab,
                                                        {
                                                            let this = this_weak.clone();
                                                            move |window, cx| {
                                                                if let Some(app) = this.upgrade() {
                                                                    app.update(cx, |this, cx| {
                                                                        this.open_add_modal(window, cx)
                                                                    });
                                                                }
                                                            }
                                                        },
                                                    )
                                                    .child(
                                                        app_icon(AppIcon::Plus, 13.0, palette.on_accent),
                                                    )
                                                    .child(tr(loc, TextKey::AddUrl)),
                                            )
                                            .child(div().w(px(1.)).h(px(18.)).mx_1().bg(palette.border))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-resume-all",
                                                AppIcon::ArrowDown,
                                                palette,
                                                false,
                                                can_resume_all,
                                                None,
                                                background_tab,
                                                move |_, cx| {
                                                    let resumed = state_resume_all.read(cx).resumable_count();
                                                    if resumed == 0 {
                                                        return;
                                                    }
                                                    ipc_resume_all.send(DaemonCommand::ResumeAll);
                                                    state_resume_all.update(cx, |s, cx| {
                                                        let loc = s.locale();
                                                        s.push_success_toast(tr(loc, TextKey::ResumedAllToast).to_string());
                                                        cx.notify();
                                                    });
                                                },
                                            ))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-pause-all",
                                                AppIcon::Minus,
                                                palette,
                                                false,
                                                can_pause_all,
                                                None,
                                                background_tab,
                                                move |_, cx| {
                                                    let paused = state_pause_all.read(cx).pauseable_count();
                                                    if paused == 0 {
                                                        return;
                                                    }
                                                    ipc_pause_all.send(DaemonCommand::PauseAll);
                                                    state_pause_all.update(cx, |s, cx| {
                                                        let loc = s.locale();
                                                        s.push_success_toast(tr(loc, TextKey::PausedAllToast).to_string());
                                                        cx.notify();
                                                    });
                                                },
                                            ))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-delete-sel",
                                                AppIcon::Delete,
                                                palette,
                                                false,
                                                can_remove_selected,
                                                delete_disabled_hint,
                                                background_tab,
                                                move |_, cx| {
                                                    // Same rule as Space/Delete: only the row the
                                                    // user explicitly picked is a target.
                                                    let id = this_state.read(cx).removable_selected().map(|dl| dl.id.clone());
                                                    if let Some(id) = id {
                                                        ipc_remove_sel.send(DaemonCommand::Remove {
                                                            id,
                                                            delete_file: false,
                                                        });
                                                    }
                                                },
                                            ))
                                            .child(div().w(px(1.)).h(px(18.)).mx_1().bg(palette.border))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-queues",
                                                AppIcon::Calendar,
                                                palette,
                                                false,
                                                true,
                                                None,
                                                background_tab,
                                                move |_, cx| {
                                                    ipc_queues.send(DaemonCommand::GetQueues);
                                                    ipc_queues.send(DaemonCommand::GetSchedules);
                                                    state_queues.update(cx, |s, cx| {
                                                        s.open_queue_modal();
                                                        cx.notify();
                                                    });
                                                },
                                            ))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-grabber",
                                                AppIcon::Globe,
                                                palette,
                                                false,
                                                true,
                                                None,
                                                background_tab,
                                                move |_, cx| {
                                                    state_grabber.update(cx, |s, cx| {
                                                        s.show_grabber_modal = true;
                                                        cx.notify();
                                                    });
                                                },
                                            ))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-toggle-inspector",
                                                if show_inspector {
                                                    AppIcon::PanelBottomOpen
                                                } else {
                                                    AppIcon::PanelBottom
                                                },
                                                palette,
                                                show_inspector,
                                                true,
                                                None,
                                                background_tab,
                                                move |_, cx| {
                                                    state_insp.update(cx, |s, cx| {
                                                        s.show_inspector = !s.show_inspector;
                                                        cx.notify();
                                                    });
                                                },
                                            ))
                                            .child(toolbar_icon_btn(
                                                &self.state,
                                                cx,
                                                loc,
                                                "tb-settings",
                                                AppIcon::SlidersHorizontal,
                                                palette,
                                                false,
                                                true,
                                                None,
                                                background_tab,
                                                move |_, cx| {
                                                    state_settings.update(cx, |s, cx| {
                                                        // One dialog at a time (closes any open
                                                        // modal); the observer fetches aria2 status.
                                                        s.open_settings();
                                                        cx.notify();
                                                    });
                                                },
                                            )),
                                    )
                                    // Middle: Dedicated window drag area
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w(px(16.))
                                            .h_full()
                                            .window_control_area(WindowControlArea::Drag),
                                    )
                                    // Right: Pill Search Input + Native Windows Min/Max/Close Controls
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .w(px(search_width))
                                                    .h(px(30.))
                                                    .px_2p5()
                                                    .rounded_lg()
                                                    .bg(palette.surface)
                                                    .border_1()
                                                    .border_color(palette.border)
                                                    // Ring the box whenever the inner gpui-component Input
                                                    // owns focus (the Input itself draws no border).
                                                    .track_focus(
                                                        &crate::a11y::frame_handle(cx, &self.search_input),
                                                    )
                                                    .focus(move |s| {
                                                        crate::a11y::focus_ring_style(s, palette)
                                                    })
                                                    .flex()
                                                    .items_center()
                                                    .gap_2()
                                                    .child(
                                                        app_icon(
                                                            AppIcon::Search,
                                                            13.0,
                                                            palette.readable_secondary(),
                                                        ),
                                                    )
                                                    .child(
                                                        div()
                                                            .flex_1()
                                                            .min_w_0()
                                                            .when(background_tab, |el| el.child(Input::new(&self.search_input).appearance(false))),
                                                    )
                                                    .when(search_width >= 220.0, |el| {
                                                        el.child(
                                                            div()
                                                                .px_1p5()
                                                                .py_0p5()
                                                                .rounded_sm()
                                                                .bg(palette.bg)
                                                                .border_1()
                                                                .border_color(palette.border)
                                                                .font_family(FONT_MONO)
                                                                .type_body()
                                                                .flex_shrink_0()
                                                                .text_color(palette.readable_secondary())
                                                                .child("Ctrl K"),
                                                        )
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap_0p5()
                                                    .child(
                                                        div()
                                                            .w(px(30.))
                                                            .h(px(28.))
                                                            .rounded_md()
                                                            .window_control_area(WindowControlArea::Min)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .hover(move |s| s.bg(palette.surface_hover))
                                                            .a11y_key(
                                                                &self.state,
                                                                cx,
                                                                loc,
                                                                palette,
                                                                "win-min",
                                                                background_tab,
                                                                |window, _| window.minimize_window(),
                                                            )
                                                            .child(
                                                                Icon::new(IconName::WindowMinimize)
                                                                    .size(px(13.))
                                                                    .text_color(palette.readable_secondary()),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(30.))
                                                            .h(px(28.))
                                                            .rounded_md()
                                                            .window_control_area(WindowControlArea::Max)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .hover(move |s| s.bg(palette.surface_hover))
                                                            .a11y_key(
                                                                &self.state,
                                                                cx,
                                                                loc,
                                                                palette,
                                                                "win-max",
                                                                background_tab,
                                                                |window, _| window.zoom_window(),
                                                            )
                                                            .child(
                                                                Icon::new(if is_maximized {
                                                                    IconName::WindowRestore
                                                                } else {
                                                                    IconName::WindowMaximize
                                                                })
                                                                .size(px(13.))
                                                                .text_color(palette.readable_secondary()),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .w(px(30.))
                                                            .h(px(28.))
                                                            .rounded_md()
                                                            .window_control_area(WindowControlArea::Close)
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .hover(move |s| s.bg(palette.danger))
                                                            .a11y_key(
                                                                &self.state,
                                                                cx,
                                                                loc,
                                                                palette,
                                                                "win-close",
                                                                background_tab,
                                                                |window, _| window.remove_window(),
                                                            )
                                                            .child(
                                                                Icon::new(IconName::WindowClose)
                                                                    .size(px(13.))
                                                                    .text_color(palette.readable_secondary()),
                                                            ),
                                                    ),
                                            ),
                                    ),
                            )
                            // Post-Queue Countdown Safety Banner
                            .children(post_countdown.map(|(action, secs)| {
                                let ipc_c = self.ipc.clone();
                                let st_c = self.state.clone();
                                let ipc_now = self.ipc.clone();
                                div()
                                    .px_5()
                                    .py_2()
                                    .bg(palette.warn_text)
                                    .text_color(palette.on_accent)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .type_body()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(format!(
                                        "{}: {} ({secs}s)",
                                        tr(loc, TextKey::PostQueueCountdownTitle),
                                        post_action_label(loc, action)
                                    ))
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
                                                    .bg(palette.on_accent)
                                                    .text_color(palette.text)
                                                    .a11y(
                                                        &self.state,
                                                        cx,
                                                        loc,
                                                        palette,
                                                        "btn-post-exec-now",
                                                        background_tab,
                                                        move |_, _| {
                                                            ipc_now.send(DaemonCommand::ConfirmPostQueueAction { action });
                                                        },
                                                    )
                                                    .child(tr(loc, TextKey::ExecuteNow)),
                                            )
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded_md()
                                                    .bg(palette.bg)
                                                    .text_color(palette.text)
                                                    .a11y(
                                                        &self.state,
                                                        cx,
                                                        loc,
                                                        palette,
                                                        "btn-post-cancel",
                                                        background_tab,
                                                        move |_, cx| {
                                                            ipc_c.send(DaemonCommand::CancelPostQueueAction);
                                                            st_c.update(cx, |s, cx| {
                                                                s.post_queue_countdown = None;
                                                                cx.notify();
                                                            });
                                                        },
                                                    )
                                                    .child(tr(loc, TextKey::CancelAction)),
                                            ),
                                    )
                            }))
                            // Clipboard URL Detected Banner
                            .children(clip_candidate.map(|cand| {
                                let st_add = self.state.clone();
                                let st_dis = self.state.clone();
                                let url = cand.url.clone();
                                div()
                                    .px_5()
                                    .py_2()
                                    .bg(palette.surface_elevated)
                                    .border_b_1()
                                    .border_color(palette.accent)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_3()
                                    .type_body()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(palette.accent_text)
                                                    .child(tr(loc, TextKey::ClipboardDetectedTitle)),
                                            )
                                            .child(
                                                div()
                                                    .text_color(palette.readable_secondary())
                                                    .truncate()
                                                    .child(cand.filename.clone()),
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
                                                    .bg(palette.accent)
                                                    .text_color(palette.on_accent)
                                                    .a11y(
                                                        &self.state,
                                                        cx,
                                                        loc,
                                                        palette,
                                                        "btn-clip-add",
                                                        background_tab,
                                                        move |_, cx| {
                                                        st_add.update(cx, |s, cx| {
                                                            let dir = s
                                                                .settings
                                                                .default_download_dir
                                                                .to_string_lossy()
                                                                .to_string();
                                                            let conns = s.settings.default_connections;
                                                            s.reset_add_form(conns, dir);
                                                            s.clipboard_candidate = None;
                                                            s.add_url = url.clone();
                                                            s.add_modal_tab = AddModalTab::Single;
                                                            s.show_add_modal = true;
                                                            s.clear_pending_add();
                                                            cx.notify();
                                                        });
                                                        },
                                                    )
                                                    .child(tr(loc, TextKey::AddToDownloads)),
                                            )
                                            .child(
                                                div()
                                                    .px_2p5()
                                                    .py_1()
                                                    .rounded_md()
                                                    .bg(palette.surface)
                                                    .border_1()
                                                    .border_color(palette.border)
                                                    .text_color(palette.readable_secondary())
                                                    .a11y(
                                                        &self.state,
                                                        cx,
                                                        loc,
                                                        palette,
                                                        "btn-clip-dismiss",
                                                        background_tab,
                                                        move |_, cx| {
                                                            st_dis.update(cx, |s, cx| {
                                                                s.clipboard_candidate = None;
                                                                cx.notify();
                                                            });
                                                        },
                                                    )
                                                    .child(tr(loc, TextKey::Dismiss)),
                                            ),
                                    )
                            }))
                            // Focusable workspace body below the title bar
                            .child(
                                div()
                                    .flex_1()
                                    .min_h_0()
                                    .flex()
                                    .flex_col()
                                    .track_focus(&self.focus_handle)
                                    .child(views::download_list::render_download_list(
                                        &self.state,
                                        &self.table_focus,
                                        &self.ipc,
                                        palette,
                                        table_width,
                                        background_tab,
                                        cx,
                                    ))
                                    .children(views::inspector::render_inspector(
                                        &self.state,
                                        palette,
                                        background_tab,
                                        cx,
                                    )),
                            ),
                    ),
            )
            // Bottom 28px Native Status Bar
            .child(views::status_bar::render_status_bar(&self.state, palette, cx))
            // Transient toasts: stacked newest-last, each dismissible, each auto-expiring.
            .children((!toasts.is_empty()).then(|| {
                let mut stack = div()
                    .absolute()
                    .bottom_10()
                    .right_4()
                    .flex()
                    .flex_col()
                    .items_end()
                    .gap_2();
                for toast in toasts {
                    let st_dismiss = state_dismiss.clone();
                    let toast_id = toast.id;
                    // Success is green, failure is red, information is neutral. A failed
                    // operation also carries the raw daemon text: clicking copies it.
                    let (bg, fg) = match toast.kind {
                        state::ToastKind::Success => (palette.ok_soft, palette.ok_text),
                        state::ToastKind::Error => (palette.danger, palette.on_accent),
                        state::ToastKind::Info => {
                            (palette.surface_elevated, palette.text)
                        }
                    };
                    let raw = toast.raw.clone();
                    stack = stack.child(
                        div()
                            .id(SharedString::from(format!("toast-{toast_id}")))
                            .max_w(px(380.))
                            .px_3()
                            .py_2()
                            .rounded_lg()
                            .border_1()
                            .border_color(palette.border)
                            .bg(bg)
                            .text_color(fg)
                            .type_body()
                            .cursor_pointer()
                        .a11y_dyn(
                            &self.state,
                            cx,
                            palette,
                            SharedString::from(format!("toast-{toast_id}")),
                            tr(loc, TextKey::Dismiss).into(),
                            Surface::Banner.base(),
                            background_tab,
                            move |_, cx| {
                                if let Some(raw) = &raw {
                                    cx.write_to_clipboard(ClipboardItem::new_string(raw.clone()));
                                }
                                st_dismiss.update(cx, |s, cx| {
                                    s.dismiss_toast(toast_id);
                                    cx.notify();
                                });
                            },
                        )
                            .child(toast.message),
                    );
                }
                stack
            }))
            // Modals (rendered lazily when open)
            .children(views::add_modal::render_add_modal(
                &self.state,
                self.add_url_input.as_ref(),
                self.add_dir_input.as_ref(),
                self.add_filename_input.as_ref(),
                self.add_note_input.as_ref(),
                self.add_sha_input.as_ref(),
                self.batch_pattern_input.as_ref(),
                self.import_text_input.as_ref(),
                &self.ipc,
                palette,
                cx,
            ))
            .children(views::queue_scheduler_modal::render_queue_scheduler_modal(
                &self.state,
                self.queue_name_input.as_ref(),
                self.sched_start_input.as_ref(),
                self.sched_stop_input.as_ref(),
                &self.ipc,
                palette,
                cx,
            ))
            .children(views::grabber_modal::render_grabber_modal(
                &self.state,
                self.grabber_url_input.as_ref(),
                self.grabber_ext_input.as_ref(),
                &self.ipc,
                palette,
                cx,
            ))
            .children(views::edit_modal::render_edit_modal(
                &self.state,
                &self.edit_prefill,
                self.edit_url_input.as_ref(),
                self.edit_headers_input.as_ref(),
                self.edit_user_agent_input.as_ref(),
                self.edit_referrer_input.as_ref(),
                self.edit_cookies_input.as_ref(),
                &self.ipc,
                palette,
                cx,
            ))
            .children(views::settings::render_settings_modal(
                &self.state,
                proxy_inputs,
                Some(rule_inputs),
                &self.ipc,
                palette,
                cx,
            ))
    }
}

/// Whether a popup must be opened now: it is wanted and the shell has no live window for it.
/// Never opened and "the OS closed it" (the handle is `Some` but dead) both mean "open".
fn popup_needs_open(want: bool, handle_alive: bool) -> bool {
    want && !handle_alive
}

/// Whether the popup window behind `handle` still exists.
fn popup_alive<T: 'static + Render>(
    handle: &WindowHandle<T>,
    cx: &mut Context<MagicDownApp>,
) -> bool {
    handle.update(cx, |_, _, _| ()).is_ok()
}

/// gpui `DisplayId` for an index into `platform::monitor_areas` (both enumerate monitors in
/// `EnumDisplayMonitors` order on Windows).
///
/// The live display list is re-read here, immediately before `open_window`: a monitor
/// unplugged between the placement pass and window creation yields `None` (gpui then opens on
/// the primary) instead of a `DisplayId` its platform constructor `unwrap`s.
fn display_id_for(cx: &App, index: usize) -> Option<DisplayId> {
    cx.displays().get(index).map(|display| display.id())
}

/// Exact placement of a popup window: its rect in the owning monitor's logical pixels, the
/// gpui display to create it on, and that monitor's DPI scale so Win32 can be positioned to
/// the pixel after the frameless non-client area is adopted.
struct PopupPlacement {
    bounds: Bounds<Pixels>,
    display_id: Option<DisplayId>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    scale: f32,
}

/// Placement key for a corner popup on the owning monitor. `None` without monitor data.
fn corner_popup_key(
    owner_monitor: Option<usize>,
    monitors: &[placement::MonitorArea],
    size: (f32, f32),
) -> Option<placement::PopupRectKey> {
    let owner = owner_monitor.and_then(|index| monitors.iter().find(|m| m.index == index));
    let (index, rect) = placement::corner_popup_rect(size, owner, monitors)?;
    let scale = monitors
        .iter()
        .find(|m| m.index == index)
        .map(|m| m.scale)
        .unwrap_or(1.0);
    Some(placement::PopupRectKey::new(index, rect, scale))
}

/// Popup rects on the monitor that owns the main window (not the primary display), clamped
/// inside its work area so the taskbar never covers the card. Corner popups (B/C) are pinned
/// to the work-area bottom-right corner; the capture dialog (A) is centered.
fn popup_placement(
    cx: &App,
    owner_monitor: Option<usize>,
    size_px: (f32, f32),
    centered: bool,
) -> PopupPlacement {
    let monitors = platform::monitor_areas();
    let owner = owner_monitor.and_then(|index| monitors.iter().find(|m| m.index == index));
    let placed = if centered {
        placement::centered_popup_rect(size_px, owner, &monitors)
    } else {
        placement::corner_popup_rect(size_px, owner, &monitors)
    };
    match placed {
        Some((index, rect)) => {
            let scale = monitors
                .iter()
                .find(|m| m.index == index)
                .map(|m| m.scale)
                .unwrap_or(1.0);
            PopupPlacement {
                bounds: Bounds::new(
                    point(px(rect.x), px(rect.y)),
                    size(px(rect.w), px(rect.h)),
                ),
                display_id: display_id_for(cx, index),
                x: rect.x,
                y: rect.y,
                w: rect.w,
                h: rect.h,
                scale,
            }
        }
        // No monitor information: gpui's own centering on the primary display. The logical
        // rect must come from that centered origin, not the card's width/height.
        None => {
            let popup_size = size(px(size_px.0), px(size_px.1));
            let bounds = Bounds::centered(None, popup_size, cx);
            PopupPlacement {
                x: f32::from(bounds.origin.x),
                y: f32::from(bounds.origin.y),
                w: size_px.0,
                h: size_px.1,
                display_id: None,
                bounds,
                scale: 1.0,
            }
        }
    }
}

/// Frameless, non-activating, always-on-top popup window (topmost is applied after creation
/// because GPUI 0.2 has no always-on-top window option).
fn popup_window_options(bounds: Bounds<Pixels>, display_id: Option<DisplayId>) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        display_id,
        titlebar: Some(TitlebarOptions {
            title: None,
            appears_transparent: true,
            traffic_light_position: None,
        }),
        focus: false,
        show: true,
        kind: WindowKind::PopUp,
        is_movable: true,
        is_resizable: false,
        is_minimizable: false,
        window_background: WindowBackgroundAppearance::Transparent,
        ..Default::default()
    }
}

fn open_capture_popup(
    state: &Entity<AppState>,
    ipc: &IpcClient,
    owner_monitor: Option<usize>,
    cx: &mut Context<MagicDownApp>,
) -> Option<WindowHandle<Root>> {
    let pending = state.read(cx).pending_add.clone()?;
    let loc = state.read(cx).locale();
    let initial_height = views::capture_popup::desired_height(
        &pending, loc, false, false, "", None, false,
    );
    let target = popup_placement(
        cx,
        owner_monitor,
        (CAPTURE_POPUP_SIZE.0, initial_height),
        true,
    );
    let state = state.clone();
    let ipc = ipc.clone();
    let pending_id = pending.pending_add_id.clone();
    let pending_view = pending.clone();
    match cx.open_window(
        WindowOptions {
            focus: true,
            ..popup_window_options(target.bounds, target.display_id)
        },
        move |window, cx| {
            // A is activating, so Win32 can close it with Alt+F4 without ever calling the
            // view's close path. Run the same discard as its close button, so the daemon drops
            // the pending add and the shell does not keep a stale `Some(dead)` handle.
            let state_close = state.clone();
            let ipc_close = ipc.clone();
            let close_pending_id = pending_id.clone();
            window.on_window_should_close(cx, move |_window, cx| {
                let still_pending = state_close
                    .read(cx)
                    .pending_add
                    .as_ref()
                    .is_some_and(|p| p.pending_add_id == close_pending_id);
                if still_pending {
                    ipc_close.send(DaemonCommand::DiscardPendingAdd {
                        pending_add_id: close_pending_id.clone(),
                    });
                    state_close.update(cx, |s, cx| {
                        s.clear_pending_add();
                        cx.notify();
                    });
                }
                true
            });
            // gpui-component inputs require the component `Root` context, exactly like the main
            // window; the floating popups that only draw text can live without it.
            let view = cx.new(|cx| {
                CapturePopupView::new(
                    state.clone(),
                    ipc.clone(),
                    pending_view.clone(),
                    window,
                    cx,
                )
            });
            // A is a form: topmost but activating (no WS_EX_NOACTIVATE), and activated now so the
            // focused URL field receives keystrokes even though the browser was foreground.
            platform::make_popup_topmost(window, false);
            platform::set_popup_rect_now(
                window, target.x, target.y, target.w, target.h, target.scale,
            );
            window.activate_window();
            cx.new(|cx| Root::new(view, window, cx))
        },
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("magicdown-ui: capture popup unavailable: {err}");
            None
        }
    }
}

fn open_progress_popup(
    state: &Entity<AppState>,
    owner_monitor: Option<usize>,
    cx: &mut Context<MagicDownApp>,
) -> Option<WindowHandle<ProgressPopupView>> {
    let height = views::progress_popup::desired_height(&state.read(cx));
    let target = popup_placement(
        cx,
        owner_monitor,
        (views::progress_popup::POPUP_WIDTH, height),
        false,
    );
    let state = state.clone();
    match cx.open_window(
        popup_window_options(target.bounds, target.display_id),
        move |window, cx| {
            // Alt+F4 closes an activated card through Win32 (`WM_CLOSE`), which never runs the
            // view's close path. Treat it exactly like the close button: hide the card for this
            // run instead of leaving a stale window handle behind.
            let state_close = state.clone();
            window.on_window_should_close(cx, move |_window, cx| {
                views::progress_popup::dismiss(&state_close, cx);
                true
            });
            let view = cx.new(|cx| ProgressPopupView::new(state.clone(), cx));
            platform::make_popup_topmost(window, true);
            platform::set_popup_rect_now(
                window, target.x, target.y, target.w, target.h, target.scale,
            );
            view
        },
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("magicdown-ui: progress popup unavailable: {err}");
            None
        }
    }
}

fn open_completion_popup(
    state: &Entity<AppState>,
    ipc: &IpcClient,
    owner_monitor: Option<usize>,
    cx: &mut Context<MagicDownApp>,
) -> Option<WindowHandle<CompletionPopupView>> {
    let height = views::completion_popup::desired_height(&state.read(cx));
    let target = popup_placement(cx, owner_monitor, (COMPLETION_POPUP_SIZE.0, height), false);
    let state = state.clone();
    let ipc = ipc.clone();
    match cx.open_window(
        popup_window_options(target.bounds, target.display_id),
        move |window, cx| {
            // Alt+F4 closes an activated card through Win32 (`WM_CLOSE`). Dismiss the shown
            // card like the close button does, then ask for one more shell tick: the window is
            // still alive while this callback runs, so the reopen happens once it is gone.
            let state_close = state.clone();
            window.on_window_should_close(cx, move |_window, cx| {
                views::completion_popup::dismiss(&state_close, cx);
                nudge_popup_sync(&state_close, cx);
                true
            });
            let view = cx.new(|cx| {
                CompletionPopupView::new(state.clone(), ipc.clone(), window, cx)
            });
            platform::make_popup_topmost(window, true);
            platform::set_popup_rect_now(
                window, target.x, target.y, target.w, target.h, target.scale,
            );
            view
        },
    ) {
        Ok(handle) => Some(handle),
        Err(err) => {
            eprintln!("magicdown-ui: completion popup unavailable: {err}");
            None
        }
    }
}

/// The OS can close a popup behind the shell's back. The state change above notifies the
/// observer while the window is still alive, so schedule one more notification after it is
/// really gone; the dead-handle check in `sync_popup_windows` then reopens a still-wanted card.
fn nudge_popup_sync(state: &Entity<AppState>, cx: &mut App) {
    let state = state.clone();
    cx.spawn(async move |cx| {
        cx.background_executor()
            .timer(Duration::from_millis(150))
            .await;
        let _ = state.update(cx, |_, cx| cx.notify());
    })
    .detach();
}

/// What the modal-focus observer should do on a state transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModalFocusTransition {
    None,
    Open,
    Close,
}

/// Decide the focus action for the previous/current modal-open state.
fn modal_focus_transition(was_open: bool, is_open: bool) -> ModalFocusTransition {
    match (was_open, is_open) {
        (false, true) => ModalFocusTransition::Open,
        (true, false) => ModalFocusTransition::Close,
        _ => ModalFocusTransition::None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ModalFocusTransition, modal_focus_transition};

    #[test]
    fn toolbar_search_shrinks_so_controls_fit_at_960_and_1024() {
        use super::{toolbar_icon_color, toolbar_left_width, toolbar_search_width};
        use crate::i18n::{Locale, TextKey, tr};
        use crate::theme::AppPalette;
        use crate::views::download_columns::SIDEBAR_WIDTH;
        // Layout widths the toolbar actually allocates (toolbar row px_4 + px_2, gap_3 x2,
        // drag min 16, right gap_2, Min/Max/Close).
        const TOOLBAR_PAD: f32 = 24.0;
        const SECTION_GAPS: f32 = 24.0;
        const DRAG_MIN: f32 = 16.0;
        const RIGHT_GAP: f32 = 8.0;
        const CONTROLS: f32 = 94.0;
        for loc in [Locale::En, Locale::Vi] {
            let label = tr(loc, TextKey::AddUrl);
            let label_width =
                label.chars().count() as f32 * crate::text_metrics::BODY_ADVANCE;
            // The left cluster is tied to the real localized label, not a fixed estimate.
            assert!(
                toolbar_left_width(loc) >= label_width + 13.0 + 24.0 + 6.0 + 2.0 * 9.0 + 7.0 * 28.0,
                "{loc:?} left cluster ignores the Add URL label"
            );
            for width in [960.0_f32, 1024.0, 1060.0, 1220.0] {
                let search = toolbar_search_width(width, loc);
                let inner = width - SIDEBAR_WIDTH - TOOLBAR_PAD;
                let needed = toolbar_left_width(loc)
                    + SECTION_GAPS
                    + DRAG_MIN
                    + RIGHT_GAP
                    + CONTROLS
                    + search;
                assert!(
                    needed <= inner + 0.01,
                    "{loc:?} toolbar overflows at {width}: {needed} > {inner}"
                );
                assert!(search >= 120.0, "{loc:?} search too narrow at {width}: {search}");
                assert!(search <= 272.0);
            }
            assert_eq!(toolbar_search_width(1220.0, loc), 272.0);
        }
        // The Vietnamese label is longer, so its cluster must be wider and search narrower.
        assert!(toolbar_left_width(Locale::Vi) > toolbar_left_width(Locale::En));
        assert!(
            toolbar_search_width(960.0, Locale::Vi)
                < toolbar_search_width(960.0, Locale::En)
        );
        // Disabled icons are visibly muted compared with enabled-but-inactive ones.
        let palette = AppPalette::dark();
        let disabled = toolbar_icon_color(palette, false, false);
        let enabled = toolbar_icon_color(palette, false, true);
        assert!(disabled.a < enabled.a);
        assert_eq!(
            toolbar_icon_color(palette, true, true),
            palette.accent_text
        );
    }

    #[test]
    fn modal_focus_moves_only_on_open_state_changes() {
        assert_eq!(
            modal_focus_transition(false, true),
            ModalFocusTransition::Open
        );
        assert_eq!(
            modal_focus_transition(true, false),
            ModalFocusTransition::Close
        );
        assert_eq!(
            modal_focus_transition(false, false),
            ModalFocusTransition::None
        );
        assert_eq!(
            modal_focus_transition(true, true),
            ModalFocusTransition::None
        );
    }
}

/// Key-context names on the focused node's dispatch path that the shortcut decision reads.
fn focused_key_contexts(window: &Window) -> Vec<&'static str> {
    let stack = window.context_stack();
    shortcuts::relevant_contexts(
        stack
            .iter()
            .any(|ctx| ctx.contains(shortcuts::TABLE_CONTEXT)),
        stack
            .iter()
            .any(|ctx| ctx.contains(shortcuts::TEXT_INPUT_CONTEXT)),
        stack
            .iter()
            .any(|ctx| ctx.contains(shortcuts::CONTROL_CONTEXT)),
    )
}

/// Any modal dialog open: the table shortcuts stay suspended behind it.
fn modal_open(state: &AppState) -> bool {
    state.modal_open()
}

/// One 28x28 icon-only toolbar action. A disabled action stays out of the tab order (the
/// daemon cannot serve it) and keeps the muted look.
fn toolbar_icon_btn(
    state: &Entity<AppState>,
    cx: &App,
    loc: Locale,
    id: &'static str,
    icon: AppIcon,
    palette: AppPalette,
    active: bool,
    enabled: bool,
    disabled_hint: Option<&'static str>,
    tab_stop: bool,
    on_click: impl Fn(&mut Window, &mut App) + 'static,
) -> AnyElement {
    let icon = app_icon(
        icon,
        ICON_SM,
        toolbar_icon_color(palette, active, enabled),
    );
    let base = div()
        .w(px(28.))
        .h(px(28.))
        .rounded_md()
        .bg(if active {
            palette.surface_selected
        } else {
            hsla(0., 0., 0., 0.)
        })
        .flex()
        .items_center()
        .justify_center();
    if enabled {
        base.hover(move |s| s.bg(palette.surface_hover))
            .a11y(state, cx, loc, palette, id, tab_stop, on_click)
            .child(icon)
            .into_any_element()
    } else {
        // Offline, or nothing deletable selected: the action cannot apply, so it must not look
        // clickable — and the tooltip says which precondition is missing.
        let disabled = base.id(id);
        match disabled_hint {
            Some(hint) => disabled
                .tooltip(move |window, cx| Tooltip::new(hint).build(window, cx))
                .child(icon)
                .into_any_element(),
            None => disabled.child(icon).into_any_element(),
        }
    }
}

/// Disabled toolbar actions must read as inert: lower opacity than an enabled-but-inactive
/// icon, whose color is `text_muted`; an active enabled action uses `accent_text`.
pub fn toolbar_icon_color(palette: AppPalette, active: bool, enabled: bool) -> Hsla {
    if !enabled {
        palette.text_muted.opacity(0.45)
    } else if active {
        palette.accent_text
    } else {
        palette.text_muted
    }
}

/// Width of the toolbar's left cluster: "+ Add URL" pill with the localized label, two
/// separators and seven 28 px icon buttons, joined by `gap_2` (8 px) between all ten children.
pub fn toolbar_left_width(loc: Locale) -> f32 {
    const ADD_PX_X: f32 = 12.0 * 2.0; // px_3 both sides
    const ADD_ICON: f32 = 13.0;
    const ADD_GAP: f32 = 6.0; // gap_1p5
    const SEPARATOR: f32 = 1.0 + 4.0 * 2.0; // w1 + mx_1 both sides
    const SEPARATORS: f32 = 2.0;
    const ICON_BUTTONS: f32 = 7.0 * 28.0;
    const CHILDREN: f32 = 10.0; // add pill + 2 separators + 7 icon buttons
    const CHILD_GAP: f32 = 8.0; // gap_2
    let label = tr(loc, TextKey::AddUrl);
    let label_width = label.chars().count() as f32 * crate::text_metrics::BODY_ADVANCE;
    ADD_PX_X
        + ADD_ICON
        + ADD_GAP
        + label_width
        + SEPARATORS * SEPARATOR
        + ICON_BUTTONS
        + (CHILDREN - 1.0) * CHILD_GAP
}

/// Search pill width that keeps the toolbar actions and Min/Max/Close controls unclipped.
///
/// The sidebar is a fixed rail and the left cluster depends on the localized "Add URL" label;
/// at the 960 px minimum width both locales fit with a >= 120 px search pill, then the pill
/// grows to its 272 px design width. Verified at 960 and 1024 for both locales by unit test.
pub fn toolbar_search_width(window_width: f32, loc: Locale) -> f32 {
    const SIDEBAR: f32 = views::download_columns::SIDEBAR_WIDTH;
    const TOOLBAR_PAD: f32 = 16.0 + 8.0; // pl_4 + pr_2
    const CONTROLS: f32 = 3.0 * 30.0 + 2.0 * 2.0; // Min / Max / Close
    const RIGHT_GAP: f32 = 8.0; // gap_2 between search pill and controls
    const DRAG_MIN: f32 = 16.0;
    const SECTION_GAPS: f32 = 12.0 * 2.0; // toolbar gap_3 between left / drag / right
    let available = window_width
        - SIDEBAR
        - TOOLBAR_PAD
        - toolbar_left_width(loc)
        - CONTROLS
        - RIGHT_GAP
        - DRAG_MIN
        - SECTION_GAPS;
    available.clamp(120.0, 272.0)
}

/// Default main window size (clamped to the primary work area on small screens).
const DEFAULT_WINDOW_SIZE: (f32, f32) = (1220.0, 760.0);

/// What to create the main window with, plus (when a saved physical placement survived
/// validation) the Win32 rect to re-apply with `SetWindowPlacement` once it exists.
#[derive(Clone, Copy)]
struct InitialWindowBounds {
    window: WindowBounds,
    display_id: Option<DisplayId>,
    /// Physical `rcNormalPosition` and the maximized flag.
    physical: Option<(placement::Rect, bool)>,
}

/// Restores the last placement if it is still on a connected monitor; otherwise centers the
/// default size on the primary display's work area.
///
/// The physical rect is authoritative: gpui stores logical bounds computed with the window's
/// *creation* scale, so a rect saved on a 150% monitor and restored on a 100% primary lands on
/// the wrong monitor (or is rejected). Restoring the Win32 physical rect bypasses that
/// conversion; the logical rect stays as a fallback when `GetWindowPlacement` failed.
fn initial_main_window_bounds(cx: &App) -> InitialWindowBounds {
    let min = (
        views::download_columns::MIN_WINDOW_WIDTH,
        views::download_columns::MIN_WINDOW_HEIGHT,
    );
    if let Some(saved) = placement::load_window_bounds() {
        let physical = saved.physical.and_then(|rect| {
            let monitors = platform::physical_monitor_areas();
            placement::validate_physical_bounds(rect, min, &monitors)
                .map(|(index, rect)| (index, rect, saved.maximized))
        });
        if let Some((index, rect, maximized)) = physical {
            // Create on the target monitor with its normal size, then correct the exact
            // position/size (and maximized state) with `SetWindowPlacement` after creation.
            let monitors = platform::monitor_areas();
            let bounds = monitors
                .iter()
                .find(|m| m.index == index)
                .map(|monitor| {
                    let w = DEFAULT_WINDOW_SIZE.0.min(monitor.work.w);
                    let h = DEFAULT_WINDOW_SIZE.1.min(monitor.work.h);
                    let (x, y) = placement::centered(w, h, &monitor.work);
                    Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
                })
                .unwrap_or_else(|| {
                    Bounds::centered(
                        None,
                        size(px(DEFAULT_WINDOW_SIZE.0), px(DEFAULT_WINDOW_SIZE.1)),
                        cx,
                    )
                });
            let window = if maximized {
                WindowBounds::Maximized(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            };
            return InitialWindowBounds {
                window,
                display_id: display_id_for(cx, index),
                physical: Some((rect, maximized)),
            };
        }
        // Only legacy files may fall back to the logical rect.
        let monitors = platform::monitor_areas();
        if let Some((index, rect)) = placement::validate_saved_bounds(&saved, min, &monitors) {
            let bounds =
                Bounds::new(point(px(rect.x), px(rect.y)), size(px(rect.w), px(rect.h)));
            let window = if saved.maximized {
                WindowBounds::Maximized(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            };
            return InitialWindowBounds {
                window,
                display_id: display_id_for(cx, index),
                physical: None,
            };
        }
    }
    let monitors = platform::monitor_areas();
    match placement::primary(&monitors) {
        Some(primary) => {
            let w = DEFAULT_WINDOW_SIZE.0.min(primary.work.w);
            let h = DEFAULT_WINDOW_SIZE.1.min(primary.work.h);
            let (x, y) = placement::centered(w, h, &primary.work);
            InitialWindowBounds {
                window: WindowBounds::Windowed(Bounds::new(
                    point(px(x), px(y)),
                    size(px(w), px(h)),
                )),
                display_id: display_id_for(cx, primary.index),
                physical: None,
            }
        }
        None => InitialWindowBounds {
            window: WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(DEFAULT_WINDOW_SIZE.0), px(DEFAULT_WINDOW_SIZE.1)),
                cx,
            )),
            display_id: None,
            physical: None,
        },
    }
}

/// Remembers the restored rect and the maximized flag for the next launch. The Win32 physical
/// `rcNormalPosition` is saved next to gpui's logical rect, which stays as a fallback.
fn save_main_window_bounds(window: &Window) {
    let (bounds, maximized) = match window.window_bounds() {
        WindowBounds::Windowed(bounds) => (bounds, false),
        WindowBounds::Maximized(bounds) => (bounds, true),
        WindowBounds::Fullscreen(bounds) => (bounds, false),
    };
    let physical = platform::window_placement(window);
    placement::save_window_bounds(&placement::SavedWindowBounds {
        rect: placement::Rect::new(
            f32::from(bounds.origin.x),
            f32::from(bounds.origin.y),
            f32::from(bounds.size.width),
            f32::from(bounds.size.height),
        ),
        maximized: physical.map(|(_, maximized)| maximized).unwrap_or(maximized),
        physical: physical.map(|(rect, _)| rect),
    });
}

fn main() {
    let started_at = Instant::now();
    let smoke_exit_ms = std::env::args()
        .skip_while(|a| a != "--smoke-exit-ms")
        .nth(1)
        .and_then(|v| v.parse::<u64>().ok());
    let pending_add_arg = parse_pending_add_arg();
    // Launched by the tray's "Settings…" while no UI was running.
    let open_settings_arg = std::env::args().any(|a| a == "--open-settings");

    // Created before the singleton check: the losing launch may signal it while this process is
    // still acquiring the mutex, and the winner then polls it from its timer.
    let open_settings_signal = create_open_settings_signal();
    let open_settings_raw = open_settings_signal
        .as_ref()
        .map(|signal| signal.raw())
        .unwrap_or(0);

    // Enforce Local\MagicDownUiSingleton (skip only during automated smoke benchmark)
    let _ui_guard = if smoke_exit_ms.is_none() {
        match acquire_ui_singleton() {
            Ok(Some(guard)) => Some(guard),
            Ok(None) => {
                // Another UI owns the window: forward the focus request, plus the settings
                // intent when this launch was the tray's "Settings…" button.
                forward_focus_request(pending_add_arg, open_settings_arg);
                return;
            }
            Err(_) => None,
        }
    } else {
        None
    };

    Application::new()
        .with_assets(crate::icons::AppAssets)
        .run(move |cx| {
            let t_run_cb = started_at.elapsed().as_millis();
            gpui_component::init(cx);
            let t_gpui_init = started_at.elapsed().as_millis();
            register_bundled_fonts(cx);
            let t_fonts = started_at.elapsed().as_millis();
            cx.bind_keys([
                KeyBinding::new("ctrl-n", OpenAddUrl, None),
                KeyBinding::new("ctrl-f", FocusSearch, None),
                KeyBinding::new("ctrl-k", FocusSearch, None),
                // Scoped to the table's key context: a focused text field (search, note,
                // URL, any gpui-component Input) no longer matches, so typing a space or
                // pressing Delete in a box cannot pause or remove a download.
                KeyBinding::new("space", TogglePauseSelected, Some(shortcuts::TABLE_BINDING_CONTEXT)),
                KeyBinding::new("delete", RemoveSelected, Some(shortcuts::TABLE_BINDING_CONTEXT)),
                KeyBinding::new("ctrl-,", OpenSettings, None),
                KeyBinding::new("escape", CloseModal, None),
            ]);

            let initial = initial_main_window_bounds(cx);
            let options = WindowOptions {
                window_bounds: Some(initial.window),
                display_id: initial.display_id,
                window_min_size: Some(size(
                    px(views::download_columns::MIN_WINDOW_WIDTH),
                    px(views::download_columns::MIN_WINDOW_HEIGHT),
                )),
                titlebar: Some(TitleBar::title_bar_options()),
                ..Default::default()
            };

            let _ = cx.open_window(options, move |window, cx| {
                let t_open_win = started_at.elapsed().as_millis();
                platform::install_display_change_hook(window);
                // Physical restore: gpui converted the creation bounds with the primary
                // monitor's DPI, so re-apply the saved Win32 placement exactly as it was.
                if let Some((rect, maximized)) = initial.physical {
                    platform::set_window_placement(window, rect, maximized);
                }
                let state = cx.new(|_| {
                    let mut st = AppState::default();
                    st.show_settings = open_settings_arg;
                    st
                });

                // Defer IPC thread + Tokio runtime startup until after first frame paint
                let state_weak = state.downgrade();
                let ipc = IpcClient::start_deferred(state_weak, cx, pending_add_arg);

                let ipc_close = ipc.clone();
                let state_close = state.clone();
                let view = cx.new(|cx| {
                    MagicDownApp::new(state, ipc.clone(), open_settings_raw, window, cx)
                });
                window.on_window_should_close(cx, move |window, cx| {
                    save_main_window_bounds(window);
                    shutdown_notifications();
                    // Quitting with a capture dialog open drops its pending slot explicitly
                    // (the daemon also clears pending adds when the last UI disconnects).
                    if let Some(pid) = state_close
                        .read(cx)
                        .pending_add
                        .as_ref()
                        .map(|p| p.pending_add_id.clone())
                    {
                        ipc_close.send(DaemonCommand::DiscardPendingAdd {
                            pending_add_id: pid,
                        });
                    }
                    ipc_close.shutdown();
                    cx.quit();
                    true
                });

                if let Some(delay_ms) = smoke_exit_ms {
                    let first_frame_ms = started_at.elapsed().as_millis();
                    if let Ok(path) = std::env::var("MAGICDOWN_SMOKE_OUT") {
                        let _ = std::fs::write(&path, format!("{first_frame_ms}"));
                    }
                    if std::env::var_os("MAGICDOWN_PROFILE_STARTUP").is_some() {
                        let line = format!(
                            "startup_profile run_cb={t_run_cb}ms gpui_init={t_gpui_init}ms fonts={t_fonts}ms open_win={t_open_win}ms first_frame={first_frame_ms}ms"
                        );
                        let _ = std::fs::write(
                            std::env::temp_dir().join("magicdown-profile.txt"),
                            line,
                        );
                    }
                    let ipc_smoke = ipc.clone();
                    cx.spawn(async move |cx| {
                        cx.background_executor()
                            .timer(Duration::from_millis(delay_ms))
                            .await;
                        shutdown_notifications();
                        ipc_smoke.shutdown();
                        let _ = cx.update(|cx| cx.quit());
                        std::process::exit(0);
                    })
                    .detach();
                }

                cx.new(|cx| Root::new(view, window, cx))
            });
        });
}

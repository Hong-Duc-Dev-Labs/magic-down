//! Background Windows notifications for the headless daemon.
//!
//! The desktop UI owns its own notification worker while a window is open; this module is
//! used for download/link events that must still surface when `magicdown-ui.exe` is closed.
//! One lazily created worker thread blocks in `GetMessageW` (0% idle CPU). Balloons are
//! serialized through [`BalloonDriver`] because Windows replaces a visible balloon instead
//! of queueing it.
//!
//! The UI and daemon workers are deliberately mirrored (different click channels), including
//! [`BALLOON_FALLBACK_MS`]; keep both drivers in sync. The notification icon is added hidden
//! and shown only while a balloon is visible so it does not become a permanent second tray
//! icon. Reusing the `tray-icon` crate's existing icon would require subclassing its private
//! `WM_USER_TRAYICON` callback, which is intentionally not done.

use std::collections::VecDeque;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

#[cfg(windows)]
#[path = "../../notification_sound.rs"]
mod notification_sound;

#[cfg(windows)]
fn windows_accepts_sound() -> bool {
    let mut state = 0i32;
    let hr = unsafe { windows_sys::Win32::UI::Shell::SHQueryUserNotificationState(&mut state) };
    notification_sound::sound_allowed(true, (hr >= 0).then_some(state))
}

/// Notification severity used to select the balloon icon and system sound.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationKind {
    Completed,
    Failed,
    Info,
}

/// Action performed when a balloon is clicked.
#[derive(Debug, Clone)]
pub enum ToastClick {
    OpenUi,
    Clipboard(magicdown_protocol::ClipboardUrlCandidate),
}

/// Channel + payload for a balloon click; the payload is delivered to the daemon event loop.
pub type ToastClickTarget = (UnboundedSender<ToastClick>, ToastClick);

/// Unified fallback lifetime for a balloon. The UI worker uses the same value.
pub const BALLOON_FALLBACK_MS: u32 = 8_000;

/// Ignore a stale timeout/hide event that arrives just after the next balloon is shown.
const GONE_GRACE: Duration = Duration::from_millis(300);

/// FIFO scheduler for balloons: Windows shows only one balloon per notification icon.
#[derive(Debug)]
pub struct BalloonScheduler<T> {
    active: Option<T>,
    pending: VecDeque<T>,
}

impl<T> Default for BalloonScheduler<T> {
    fn default() -> Self {
        Self {
            active: None,
            pending: VecDeque::new(),
        }
    }
}

impl<T> BalloonScheduler<T> {
    /// Adds an item; returns true when it must be displayed immediately.
    pub fn enqueue(&mut self, item: T) -> bool {
        if self.active.is_some() {
            self.pending.push_back(item);
            false
        } else {
            self.active = Some(item);
            true
        }
    }

    pub fn current(&self) -> Option<&T> {
        self.active.as_ref()
    }

    /// Dismisses the visible item and returns the next item to display, if any.
    pub fn dismiss(&mut self) -> Option<&T> {
        self.active = self.pending.pop_front();
        self.active.as_ref()
    }

    pub fn clear(&mut self) {
        self.active = None;
        self.pending.clear();
    }

    #[cfg(test)]
    pub fn pending_len(&self) -> usize {
        self.pending.len()
    }
}

/// Event that ends the currently visible balloon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BalloonEvent {
    Click,
    Timeout,
    Hide,
    Fallback,
}

/// Minimal presenter interface over `Shell_NotifyIcon` so the ordering logic is testable.
pub trait BalloonOps<T> {
    fn ensure_icon(&mut self) -> bool;
    fn show_icon(&mut self) -> bool;
    fn raise(&mut self, item: &T) -> bool;
    fn hide_icon(&mut self);
    fn delete_icon(&mut self);
    fn arm_fallback(&mut self);
    fn disarm_fallback(&mut self);
    /// Explorer recreated the taskbar; the icon registration is gone.
    fn reset_icon(&mut self);
    /// Time source for anchoring the post-raise grace window (tests inject a fake clock).
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// Serializes balloons and guards against stale balloon events.
///
/// The icon is not hidden between queued items: hiding it generates a `NIN_BALLOONHIDE`
/// that the worker could otherwise mistake for the newly raised balloon finishing.
pub struct BalloonDriver<T, O: BalloonOps<T>> {
    scheduler: BalloonScheduler<T>,
    ops: O,
    active_since: Option<Instant>,
    ignore_gone_until: Option<Instant>,
}

impl<T, O: BalloonOps<T>> BalloonDriver<T, O> {
    pub fn new(ops: O) -> Self {
        Self {
            scheduler: BalloonScheduler::default(),
            ops,
            active_since: None,
            ignore_gone_until: None,
        }
    }

    pub fn enqueue(&mut self, item: T) {
        if self.scheduler.enqueue(item) {
            self.show_current();
        }
    }

    pub fn current(&self) -> Option<&T> {
        self.scheduler.current()
    }

    fn show_current(&mut self) {
        loop {
            let Some(item) = self.scheduler.current() else {
                self.ops.disarm_fallback();
                self.ops.hide_icon();
                self.active_since = None;
                self.ignore_gone_until = None;
                return;
            };
            // Hidden icons cannot raise balloons, so show the transient icon first. When the
            // next queued item starts, the icon is already visible and is not hidden.
            if self.ops.ensure_icon() && self.ops.show_icon() && self.ops.raise(item) {
                // Anchor the grace window *after* the (blocking) Shell_NotifyIcon call so a
                // fresh click on the new balloon is not swallowed by an early anchor.
                let shown_at = self.ops.now();
                self.active_since = Some(shown_at);
                self.ignore_gone_until = Some(shown_at + GONE_GRACE);
                self.ops.arm_fallback();
                return;
            }
            tracing::warn!("dropping a notification balloon that could not be displayed");
            self.scheduler.dismiss();
        }
    }

    /// Handles a balloon-ending event. Returns true when the event advanced the queue.
    pub fn on_event(&mut self, event: BalloonEvent, now: Instant) -> bool {
        let Some(active_since) = self.active_since else {
            return false;
        };
        match event {
            BalloonEvent::Fallback => {
                // A WM_TIMER from the previous balloon can still be queued. Accept the
                // fallback only once the current balloon has actually lived its full life.
                if now.duration_since(active_since)
                    < Duration::from_millis(u64::from(BALLOON_FALLBACK_MS))
                {
                    return false;
                }
            }
            BalloonEvent::Click | BalloonEvent::Timeout | BalloonEvent::Hide => {
                // A late HIDE/TIMEOUT for the previous balloon must not dismiss the one that
                // was just raised.
                if self.ignore_gone_until.is_some_and(|until| now < until) {
                    return false;
                }
            }
        }

        self.ops.disarm_fallback();
        self.active_since = None;
        self.scheduler.dismiss();
        if self.scheduler.current().is_some() {
            // Do NOT hide between queued items (see the type-level comment).
            self.show_current();
        } else {
            self.ops.hide_icon();
            self.ignore_gone_until = None;
        }
        true
    }

    /// Explorer restarted and destroyed the notification-area registration.
    pub fn on_taskbar_created(&mut self) {
        self.ops.reset_icon();
        if self.active_since.is_some() {
            // The visible balloon disappeared with the taskbar; re-register and re-raise it.
            self.show_current();
        }
    }

    pub fn shutdown(&mut self) {
        self.ops.disarm_fallback();
        self.scheduler.clear();
        self.active_since = None;
        self.ignore_gone_until = None;
        self.ops.delete_icon();
    }
}

/// Plays a non-blocking Windows notification sound via `winmm.dll` (`PlaySoundW`).
pub fn play_notification_sound(kind: NotificationKind, custom_sound: Option<&str>) {
    #[cfg(windows)]
    {
        if !windows_accepts_sound() {
            return;
        }
        let custom = custom_sound
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        std::thread::Builder::new()
            .name("magicdown-daemon-sound".into())
            .spawn(move || {
                const SND_SYNC: u32 = 0x0000;
                const SND_NODEFAULT: u32 = 0x0002;
                const SND_ALIAS: u32 = 0x0001_0000;
                const SND_FILENAME: u32 = 0x0002_0000;

                #[link(name = "winmm")]
                unsafe extern "system" {
                    fn PlaySoundW(psz_sound: *const u16, hmod: isize, fdw_sound: u32) -> i32;
                }

                if let Some(path) = custom {
                    let wide: Vec<u16> =
                        path.encode_utf16().chain(std::iter::once(0)).collect();
                    let ok = unsafe {
                        PlaySoundW(wide.as_ptr(), 0, SND_FILENAME | SND_SYNC | SND_NODEFAULT)
                    };
                    if ok != 0 {
                        return;
                    }
                }

                let alias = match kind {
                    NotificationKind::Completed => "SystemNotification",
                    NotificationKind::Failed => "SystemExclamation",
                    NotificationKind::Info => "SystemAsterisk",
                };
                let wide: Vec<u16> = alias.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    PlaySoundW(wide.as_ptr(), 0, SND_ALIAS | SND_SYNC | SND_NODEFAULT);
                }
            })
            .ok();
    }
}

/// Queues a Windows tray balloon notification. `on_click` is delivered when the user clicks
/// the balloon, letting the daemon open the UI (and focus a specific captured link).
pub fn show_windows_toast(
    title: &str,
    body: &str,
    is_error: bool,
    on_click: Option<ToastClickTarget>,
) {
    #[cfg(windows)]
    {
        let worker = get_or_start_toast_worker();
        let _ = worker.tx.send(ToastCommand::Show {
            title: title.to_string(),
            body: body.to_string(),
            is_error,
            on_click,
        });
        worker.wake();
    }
    #[cfg(not(windows))]
    {
        let _ = (title, body, is_error, on_click);
    }
}

/// Stops the notification worker and removes its transient tray icon before daemon exit.
pub fn shutdown_notifications() {
    #[cfg(windows)]
    {
        if let Some(worker) = std::sync::LazyLock::get(&TOAST_WORKER) {
            let _ = worker.tx.send(ToastCommand::Shutdown);
            worker.wake();
        }
    }
}

#[cfg(windows)]
enum ToastCommand {
    Show {
        title: String,
        body: String,
        is_error: bool,
        on_click: Option<ToastClickTarget>,
    },
    Shutdown,
}

#[cfg(windows)]
struct ToastWorkerHandle {
    tx: mpsc::Sender<ToastCommand>,
    hwnd: std::sync::Arc<std::sync::atomic::AtomicIsize>,
}

#[cfg(windows)]
impl ToastWorkerHandle {
    fn wake(&self) {
        let raw = self.hwnd.load(std::sync::atomic::Ordering::Acquire);
        if raw != 0 {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    raw as windows_sys::Win32::Foundation::HWND,
                    WM_APP_TOAST_WAKE,
                    0,
                    0,
                );
            }
        }
    }
}

#[cfg(windows)]
const WM_APP_TOAST_WAKE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_USER + 43;

/// Posted by the window procedure when Explorer broadcasts `TaskbarCreated`.
#[cfg(windows)]
const WM_APP_TASKBAR_RECREATED: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_USER + 44;

/// Registered `TaskbarCreated` identifier (0 if registration failed).
#[cfg(windows)]
static TASKBAR_CREATED_MESSAGE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

#[cfg(windows)]
static TOAST_WORKER: std::sync::LazyLock<ToastWorkerHandle> =
    std::sync::LazyLock::new(start_toast_worker);

#[cfg(windows)]
fn start_toast_worker() -> ToastWorkerHandle {
    let (tx, rx) = mpsc::channel::<ToastCommand>();
    let hwnd = std::sync::Arc::new(std::sync::atomic::AtomicIsize::new(0));
    let hwnd_bg = std::sync::Arc::clone(&hwnd);

    // Do not wait for the worker window here: the caller (download engine) must never
    // block. The worker drains queued `Show` commands before its first `GetMessageW`.
    let _ = std::thread::Builder::new()
        .name("magicdown-daemon-toast".into())
        .spawn(move || run_toast_worker(rx, hwnd_bg));
    ToastWorkerHandle { tx, hwnd }
}

#[cfg(windows)]
fn get_or_start_toast_worker() -> &'static ToastWorkerHandle {
    std::sync::LazyLock::force(&TOAST_WORKER)
}

#[cfg(windows)]
fn copy_utf16_into(src: &str, dst: &mut [u16]) {
    dst.fill(0);
    for (i, ch) in src
        .encode_utf16()
        .take(dst.len().saturating_sub(1))
        .enumerate()
    {
        dst[i] = ch;
    }
}

#[cfg(windows)]
struct ToastItem {
    title: String,
    body: String,
    is_error: bool,
    on_click: Option<ToastClickTarget>,
}

#[cfg(windows)]
const NOTIFICATION_ICON_ID: u32 = 1;

#[cfg(windows)]
const CB_MSG: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_USER + 42;

#[cfg(windows)]
const TIMER_HIDE_ID: usize = 1;

#[cfg(windows)]
fn ensure_hidden_icon(
    hwnd: windows_sys::Win32::Foundation::HWND,
    icon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    icon_added: &mut bool,
) -> bool {
    use windows_sys::Win32::UI::Shell::{
        NIF_ICON, NIF_MESSAGE, NIF_STATE, NIF_TIP, NIM_ADD, NIS_HIDDEN, NOTIFYICONDATAW,
        Shell_NotifyIconW,
    };
    if *icon_added {
        return true;
    }
    let mut add: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    add.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    add.hWnd = hwnd;
    add.uID = NOTIFICATION_ICON_ID;
    add.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_STATE;
    add.hIcon = icon;
    add.uCallbackMessage = CB_MSG;
    add.dwState = NIS_HIDDEN;
    add.dwStateMask = NIS_HIDDEN;
    copy_utf16_into("Magic Down", &mut add.szTip);
    if unsafe { Shell_NotifyIconW(NIM_ADD, &add) } != 0 {
        *icon_added = true;
        true
    } else {
        tracing::warn!(
            "Shell_NotifyIcon NIM_ADD failed: {}",
            std::io::Error::last_os_error()
        );
        false
    }
}

#[cfg(windows)]
fn set_icon_visible(hwnd: windows_sys::Win32::Foundation::HWND, visible: bool) -> bool {
    use windows_sys::Win32::UI::Shell::{
        NIF_STATE, NIM_MODIFY, NIS_HIDDEN, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = NOTIFICATION_ICON_ID;
    nid.uFlags = NIF_STATE;
    nid.dwState = if visible { 0 } else { NIS_HIDDEN };
    nid.dwStateMask = NIS_HIDDEN;
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) } != 0 {
        true
    } else {
        tracing::warn!(
            "Shell_NotifyIcon show/hide failed: {}",
            std::io::Error::last_os_error()
        );
        false
    }
}

#[cfg(windows)]
fn raise_balloon(hwnd: windows_sys::Win32::Foundation::HWND, item: &ToastItem) -> bool {
    use windows_sys::Win32::UI::Shell::{
        NIF_INFO, NIIF_ERROR, NIIF_INFO, NIM_MODIFY, NOTIFYICONDATAW, Shell_NotifyIconW,
    };
    let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = NOTIFICATION_ICON_ID;
    nid.uFlags = NIF_INFO;
    nid.dwInfoFlags = if item.is_error { NIIF_ERROR } else { NIIF_INFO };
    copy_utf16_into(&item.title, &mut nid.szInfoTitle);
    copy_utf16_into(&item.body, &mut nid.szInfo);
    if unsafe { Shell_NotifyIconW(NIM_MODIFY, &nid) } == 0 {
        tracing::warn!(
            "Shell_NotifyIcon NIM_MODIFY balloon failed: {}",
            std::io::Error::last_os_error()
        );
        false
    } else {
        true
    }
}

#[cfg(windows)]
fn remove_notification_icon(hwnd: windows_sys::Win32::Foundation::HWND, icon_added: &mut bool) {
    use windows_sys::Win32::UI::Shell::{NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW};
    if *icon_added {
        let mut del: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        del.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        del.hWnd = hwnd;
        del.uID = NOTIFICATION_ICON_ID;
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &del);
        }
        *icon_added = false;
    }
}

#[cfg(windows)]
struct Win32Ops {
    hwnd: windows_sys::Win32::Foundation::HWND,
    app_icon: windows_sys::Win32::UI::WindowsAndMessaging::HICON,
    icon_added: bool,
}

#[cfg(windows)]
impl BalloonOps<ToastItem> for Win32Ops {
    fn ensure_icon(&mut self) -> bool {
        ensure_hidden_icon(self.hwnd, self.app_icon, &mut self.icon_added)
    }

    fn show_icon(&mut self) -> bool {
        set_icon_visible(self.hwnd, true)
    }

    fn raise(&mut self, item: &ToastItem) -> bool {
        raise_balloon(self.hwnd, item)
    }

    fn hide_icon(&mut self) {
        let _ = set_icon_visible(self.hwnd, false);
    }

    fn delete_icon(&mut self) {
        remove_notification_icon(self.hwnd, &mut self.icon_added);
    }

    fn arm_fallback(&mut self) {
        let id = unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::SetTimer(
                self.hwnd,
                TIMER_HIDE_ID,
                BALLOON_FALLBACK_MS,
                None,
            )
        };
        if id == 0 {
            tracing::warn!(
                "SetTimer fallback failed: {}",
                std::io::Error::last_os_error()
            );
        }
    }

    fn disarm_fallback(&mut self) {
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::KillTimer(self.hwnd, TIMER_HIDE_ID);
        }
    }

    fn reset_icon(&mut self) {
        // Explorer recreated the notification area; Shell loses all icon registrations.
        self.icon_added = false;
    }
}

#[cfg(windows)]
fn run_toast_worker(
    rx: mpsc::Receiver<ToastCommand>,
    hwnd_slot: std::sync::Arc<std::sync::atomic::AtomicIsize>,
) {
    use std::sync::atomic::Ordering;
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        LoadIconW, MSG, RegisterClassW, RegisterWindowMessageW, TranslateMessage,
        WM_TIMER, WNDCLASSW,
    };

    const NIN_BALLOONHIDE: usize = 0x0403;
    const NIN_BALLOONUSERCLICK: usize = 0x0405;
    const NIN_BALLOONTIMEOUT: usize = 0x0404;

    let class_name: Vec<u16> = "MagicDownDaemonToastWorker\0".encode_utf16().collect();
    let taskbar_created_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
    let taskbar_created = unsafe { RegisterWindowMessageW(taskbar_created_name.as_ptr()) };
    TASKBAR_CREATED_MESSAGE.store(taskbar_created, std::sync::atomic::Ordering::Relaxed);
    let hinstance = unsafe { GetModuleHandleW(std::ptr::null()) };

    unsafe extern "system" fn wnd_proc(
        hwnd: windows_sys::Win32::Foundation::HWND,
        msg: u32,
        wparam: windows_sys::Win32::Foundation::WPARAM,
        lparam: windows_sys::Win32::Foundation::LPARAM,
    ) -> windows_sys::Win32::Foundation::LRESULT {
        // TaskbarCreated is *sent* (broadcast), not posted, so it must be bridged from the
        // window procedure into the worker's message queue.
        if msg != 0
            && TASKBAR_CREATED_MESSAGE.load(std::sync::atomic::Ordering::Relaxed) == msg
        {
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    hwnd,
                    WM_APP_TASKBAR_RECREATED,
                    0,
                    0,
                );
            }
            return 0;
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    let wc = WNDCLASSW {
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance,
        lpszClassName: class_name.as_ptr(),
        ..unsafe { std::mem::zeroed() }
    };
    unsafe { RegisterClassW(&wc) };

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            // Top-level (not HWND_MESSAGE): TaskbarCreated is broadcast to top-level windows.
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        )
    };
    if hwnd.is_null() {
        return;
    }
    hwnd_slot.store(hwnd as isize, Ordering::Release);

    let app_icon = unsafe { LoadIconW(hinstance, 1 as _) };
    let mut driver = BalloonDriver::new(Win32Ops {
        hwnd,
        app_icon,
        icon_added: false,
    });

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let mut should_exit = false;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                ToastCommand::Show {
                    title,
                    body,
                    is_error,
                    on_click,
                } => {
                    driver.enqueue(ToastItem {
                        title,
                        body,
                        is_error,
                        on_click,
                    });
                }
                ToastCommand::Shutdown => {
                    should_exit = true;
                    break;
                }
            }
        }
        if should_exit {
            break;
        }

        let res = unsafe { GetMessageW(&mut msg, hwnd, 0, 0) };
        if res <= 0 {
            break;
        }

        if msg.message == WM_APP_TASKBAR_RECREATED {
            driver.on_taskbar_created();
            continue;
        }

        let now = Instant::now();
        let mut handled = true;
        if msg.message == CB_MSG {
            let event = (msg.lParam as usize) & 0xffff;
            match event {
                NIN_BALLOONUSERCLICK => {
                    // Read the target before advancing; on_event drops the item.
                    let click = driver.current().and_then(|item| item.on_click.clone());
                    if driver.on_event(BalloonEvent::Click, now)
                        && let Some((tx, payload)) = click
                    {
                        let _ = tx.send(payload);
                    }
                }
                NIN_BALLOONTIMEOUT => {
                    driver.on_event(BalloonEvent::Timeout, now);
                }
                NIN_BALLOONHIDE => {
                    driver.on_event(BalloonEvent::Hide, now);
                }
                _ => {}
            }
        } else if msg.message == WM_TIMER && msg.wParam == TIMER_HIDE_ID {
            driver.on_event(BalloonEvent::Fallback, now);
        } else if msg.message == WM_APP_TOAST_WAKE {
            // Wake-up only; queued commands were drained above.
        } else {
            handled = false;
        }

        if !handled {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    driver.shutdown();
    hwnd_slot.store(0, Ordering::Release);
    unsafe {
        DestroyWindow(hwnd);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    struct RecordingOps {
        calls: Vec<String>,
        fail_raise: bool,
        clock: std::sync::Arc<std::sync::Mutex<Instant>>,
    }

    impl RecordingOps {
        fn new(clock: std::sync::Arc<std::sync::Mutex<Instant>>) -> Self {
            Self {
                calls: Vec::new(),
                fail_raise: false,
                clock,
            }
        }
    }

    impl BalloonOps<String> for RecordingOps {
        fn ensure_icon(&mut self) -> bool {
            self.calls.push("ensure".into());
            true
        }
        fn show_icon(&mut self) -> bool {
            self.calls.push("show".into());
            true
        }
        fn raise(&mut self, item: &String) -> bool {
            self.calls.push(format!("raise:{item}"));
            !self.fail_raise
        }
        fn hide_icon(&mut self) {
            self.calls.push("hide".into());
        }
        fn delete_icon(&mut self) {
            self.calls.push("delete".into());
        }
        fn arm_fallback(&mut self) {
            self.calls.push("arm".into());
        }
        fn disarm_fallback(&mut self) {
            self.calls.push("disarm".into());
        }
        fn reset_icon(&mut self) {
            self.calls.push("reset".into());
        }
        fn now(&self) -> Instant {
            *self.clock.lock().unwrap()
        }
    }

    fn raises(calls: &[String]) -> Vec<&str> {
        calls
            .iter()
            .filter_map(|c| c.strip_prefix("raise:"))
            .collect()
    }

    #[test]
    fn balloon_scheduler_queues_back_to_back_notifications() {
        let mut scheduler: BalloonScheduler<&'static str> = BalloonScheduler::default();
        assert!(scheduler.enqueue("A"));
        assert!(!scheduler.enqueue("B"));
        assert_eq!(scheduler.current(), Some(&"A"));
        assert_eq!(scheduler.pending_len(), 1);
        assert_eq!(scheduler.dismiss(), Some(&"B"));
        assert_eq!(scheduler.current(), Some(&"B"));
        assert!(scheduler.dismiss().is_none());
    }

    #[test]
    fn driver_raises_both_queued_balloons_in_order_and_ignores_late_hides() {
        let t0 = Instant::now();
        let clock = std::sync::Arc::new(std::sync::Mutex::new(t0));
        let mut driver = BalloonDriver::new(RecordingOps::new(std::sync::Arc::clone(&clock)));
        driver.enqueue("A".to_string());
        driver.enqueue("B".to_string());

        // A is visible, B waits.
        assert_eq!(raises(&driver.ops.calls), ["A"]);
        assert!(driver.ops.calls.iter().all(|c| c.as_str() != "hide"));

        // A's fallback timer fires: B must be raised, without hiding the icon in between.
        let a_done = t0 + Duration::from_millis(u64::from(BALLOON_FALLBACK_MS));
        *clock.lock().unwrap() = a_done;
        assert!(driver.on_event(BalloonEvent::Fallback, a_done));
        assert_eq!(raises(&driver.ops.calls), ["A", "B"]);
        assert_eq!(driver.current().map(String::as_str), Some("B"));
        assert!(
            driver.ops.calls.iter().all(|c| c.as_str() != "hide"),
            "the icon must not be hidden between queued balloons: {:?}",
            driver.ops.calls
        );

        // A late HIDE for A arrives right after B was raised: it must not drop B. B's grace
        // window is anchored after its raise.
        assert!(!driver.on_event(BalloonEvent::Hide, a_done + Duration::from_millis(50)));
        assert_eq!(driver.current().map(String::as_str), Some("B"));
        assert_eq!(raises(&driver.ops.calls), ["A", "B"]);

        // B's own timeout ends the queue and hides the icon.
        let b_done = t0 + Duration::from_millis(2 * u64::from(BALLOON_FALLBACK_MS));
        assert!(driver.on_event(BalloonEvent::Timeout, b_done));
        assert!(driver.current().is_none());
        assert!(driver.ops.calls.iter().any(|c| c.as_str() == "hide"));
        assert_eq!(raises(&driver.ops.calls), ["A", "B"]);
    }

    #[test]
    fn driver_re_registers_the_icon_after_taskbar_created() {
        let t0 = Instant::now();
        let clock = std::sync::Arc::new(std::sync::Mutex::new(t0));
        let mut driver = BalloonDriver::new(RecordingOps::new(std::sync::Arc::clone(&clock)));
        driver.enqueue("A".to_string());
        assert_eq!(raises(&driver.ops.calls), ["A"]);

        driver.on_taskbar_created();
        assert!(driver.ops.calls.iter().any(|c| c.as_str() == "reset"));
        assert_eq!(raises(&driver.ops.calls), ["A", "A"]);
        assert_eq!(driver.current().map(String::as_str), Some("A"));
    }

    #[test]
    fn driver_routes_clicks_to_the_active_balloon() {
        struct Item {
            name: &'static str,
            click: &'static str,
        }
        struct ClickOps;
        impl BalloonOps<Item> for ClickOps {
            fn ensure_icon(&mut self) -> bool {
                true
            }
            fn show_icon(&mut self) -> bool {
                true
            }
            fn raise(&mut self, _item: &Item) -> bool {
                true
            }
            fn hide_icon(&mut self) {}
            fn delete_icon(&mut self) {}
            fn arm_fallback(&mut self) {}
            fn disarm_fallback(&mut self) {}
            fn reset_icon(&mut self) {}
        }

        let mut driver = BalloonDriver::new(ClickOps);
        let t0 = Instant::now();
        driver.enqueue(Item {
            name: "A",
            click: "A",
        });
        driver.enqueue(Item {
            name: "B",
            click: "B",
        });
        let click = driver.current().map(|item| item.click);
        assert_eq!(driver.current().map(|item| item.name), Some("A"));
        assert_eq!(click, Some("A"));
        assert!(driver.on_event(BalloonEvent::Click, t0 + Duration::from_secs(1)));
        assert_eq!(driver.current().map(|item| item.name), Some("B"));
        assert_eq!(driver.current().map(|item| item.click), Some("B"));
        assert!(driver.on_event(BalloonEvent::Click, t0 + Duration::from_secs(2)));
        assert!(driver.current().is_none());
    }

    #[test]
    fn driver_treats_failed_balloons_as_dropped() {
        let clock = std::sync::Arc::new(std::sync::Mutex::new(Instant::now()));
        let mut ops = RecordingOps::new(clock);
        ops.fail_raise = true;
        let mut driver = BalloonDriver::new(ops);
        driver.enqueue("A".to_string());
        assert!(driver.current().is_none());
        assert!(
            driver.ops.calls.iter().any(|c| c.as_str() == "disarm"),
            "a failed balloon must not leave a fallback timer armed"
        );
    }

    #[test]
    fn click_channel_payload_keeps_its_target() {
        let (tx_a, mut rx_a) = unbounded_channel();
        let (tx_b, mut rx_b) = unbounded_channel();
        let mut scheduler: BalloonScheduler<(&'static str, UnboundedSender<&'static str>)> =
            BalloonScheduler::default();
        assert!(scheduler.enqueue(("A", tx_a)));
        assert!(!scheduler.enqueue(("B", tx_b)));
        let (name, tx) = scheduler.current().unwrap();
        tx.send(*name).unwrap();
        assert_eq!(rx_a.try_recv(), Ok("A"));
        assert!(rx_b.try_recv().is_err());
        scheduler.dismiss();
        let (name, tx) = scheduler.current().unwrap();
        tx.send(*name).unwrap();
        assert_eq!(rx_b.try_recv(), Ok("B"));
    }
}

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc;
use tray_icon::menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, TranslateMessage, WM_APP, WM_ENDSESSION, WM_QUERYENDSESSION,
    WNDCLASSW,
};

#[derive(Debug, Clone)]
pub enum TrayAction {
    OpenUi,
    /// Open the UI straight on its Settings dialog.
    OpenSettings,
    PauseAll,
    ResumeAll,
    ToggleAutostart(bool),
    Quit,
    WindowsSessionEnding,
}

static ENDSESSION_TX: OnceLock<mpsc::UnboundedSender<TrayAction>> = OnceLock::new();

/// Posted to the tray thread's message window when [`TrayUpdater::update`] stored new state.
const WM_TRAY_REFRESH: u32 = WM_APP + 0x31;

/// What the tray shows: language, live activity and the Windows auto-start checkbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayState {
    pub vietnamese: bool,
    pub active_downloads: u32,
    pub autostart: bool,
}

/// Localized tray menu labels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayLabels {
    pub open: &'static str,
    pub settings: &'static str,
    pub pause_all: &'static str,
    pub resume_all: &'static str,
    pub autostart: &'static str,
    pub quit: &'static str,
}

pub fn tray_labels(vietnamese: bool) -> TrayLabels {
    if vietnamese {
        TrayLabels {
            open: "Mở Magic Down",
            settings: "Cài đặt…",
            pause_all: "Tạm dừng tất cả",
            resume_all: "Tiếp tục tất cả",
            autostart: "Khởi động cùng Windows",
            quit: "Thoát",
        }
    } else {
        TrayLabels {
            open: "Open Magic Down",
            settings: "Settings…",
            pause_all: "Pause All",
            resume_all: "Resume All",
            autostart: "Auto-start with Windows",
            quit: "Quit",
        }
    }
}

/// Tooltip reflecting real activity: idle, or how many downloads are running.
pub fn tray_tooltip(state: TrayState) -> String {
    match (state.vietnamese, state.active_downloads) {
        (false, 0) => "Magic Down — Idle".to_string(),
        (false, 1) => "Magic Down — 1 downloading".to_string(),
        (false, n) => format!("Magic Down — {n} downloading"),
        (true, 0) => "Magic Down — Đang rảnh".to_string(),
        (true, n) => format!("Magic Down — {n} đang tải"),
    }
}

/// Pushes [`TrayState`] changes from the async daemon into the tray thread, which owns the
/// (non-`Send`) tray icon and menu.
#[derive(Clone)]
pub struct TrayUpdater {
    hwnd: Arc<AtomicIsize>,
    pending: Arc<Mutex<Option<TrayState>>>,
}

impl TrayUpdater {
    pub fn update(&self, state: TrayState) {
        if let Ok(mut slot) = self.pending.lock() {
            *slot = Some(state);
        }
        let hwnd = self.hwnd.load(Ordering::Acquire);
        if hwnd != 0 {
            unsafe {
                PostMessageW(hwnd as HWND, WM_TRAY_REFRESH, 0, 0);
            }
        }
    }
}

/// Spawns the native Win32 System Tray and `WM_QUERYENDSESSION`/`WM_ENDSESSION` message pump
/// on a dedicated OS thread with ~0% idle CPU (blocking `GetMessageW`).
pub fn spawn_tray_thread(
    initial_state: TrayState,
    action_tx: mpsc::UnboundedSender<TrayAction>,
) -> std::io::Result<(std::thread::JoinHandle<()>, TrayUpdater)> {
    let _ = ENDSESSION_TX.set(action_tx.clone());
    let updater = TrayUpdater {
        hwnd: Arc::new(AtomicIsize::new(0)),
        pending: Arc::new(Mutex::new(None)),
    };
    let thread_updater = updater.clone();

    std::thread::Builder::new()
        .name("magicdown-win32-tray".into())
        .spawn(move || {
            let msg_hwnd = create_session_watch_window();
            thread_updater
                .hwnd
                .store(msg_hwnd as isize, Ordering::Release);

            let labels = tray_labels(initial_state.vietnamese);
            let menu = Menu::new();
            let item_open = MenuItem::new(labels.open, true, None);
            let item_settings = MenuItem::new(labels.settings, true, None);
            let item_pause = MenuItem::new(labels.pause_all, true, None);
            let item_resume = MenuItem::new(labels.resume_all, true, None);
            let item_autostart =
                CheckMenuItem::new(labels.autostart, true, initial_state.autostart, None);
            let item_quit = MenuItem::new(labels.quit, true, None);

            let _ = menu.append(&item_open);
            let _ = menu.append(&item_settings);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_pause);
            let _ = menu.append(&item_resume);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_autostart);
            let _ = menu.append(&PredefinedMenuItem::separator());
            let _ = menu.append(&item_quit);

            let icon = build_embedded_tray_icon();
            let tray = TrayIconBuilder::new()
                .with_menu(Box::new(menu))
                .with_tooltip(tray_tooltip(initial_state))
                .with_icon(icon)
                .build()
                .ok();
            let mut shown = initial_state;

            let open_id = item_open.id().clone();
            let settings_id = item_settings.id().clone();
            let pause_id = item_pause.id().clone();
            let resume_id = item_resume.id().clone();
            let autostart_id = item_autostart.id().clone();
            let quit_id = item_quit.id().clone();
            // Mirrors the menu's checked state; kept in step with Settings by the refresh loop.
            let autostart_state =
                std::sync::Arc::new(std::sync::atomic::AtomicBool::new(initial_state.autostart));
            let autostart_for_menu = autostart_state.clone();

            let tx_menu = action_tx.clone();
            MenuEvent::set_event_handler(Some(move |ev: MenuEvent| {
                if ev.id == open_id {
                    let _ = tx_menu.send(TrayAction::OpenUi);
                } else if ev.id == settings_id {
                    let _ = tx_menu.send(TrayAction::OpenSettings);
                } else if ev.id == pause_id {
                    let _ = tx_menu.send(TrayAction::PauseAll);
                } else if ev.id == resume_id {
                    let _ = tx_menu.send(TrayAction::ResumeAll);
                } else if ev.id == autostart_id {
                    // Toggle from the current state, not a stale creation-time capture.
                    let next = !autostart_for_menu.load(std::sync::atomic::Ordering::Relaxed);
                    autostart_for_menu.store(next, std::sync::atomic::Ordering::Relaxed);
                    let _ = tx_menu.send(TrayAction::ToggleAutostart(next));
                } else if ev.id == quit_id {
                    let _ = tx_menu.send(TrayAction::Quit);
                    unsafe {
                        PostQuitMessage(0);
                    }
                }
            }));

            let tx_click = action_tx;
            TrayIconEvent::set_event_handler(Some(move |ev: TrayIconEvent| {
                if let TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } = ev
                {
                    let _ = tx_click.send(TrayAction::OpenUi);
                }
            }));

            // Blocking Win32 message loop: 0% CPU when idle.
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    if msg.message == WM_TRAY_REFRESH {
                        let next = thread_updater.pending.lock().ok().and_then(|mut s| s.take());
                        if let Some(next) = next
                            && next != shown
                        {
                            if let Some(tray) = &tray {
                                let _ = tray.set_tooltip(Some(tray_tooltip(next)));
                            }
                            if next.vietnamese != shown.vietnamese {
                                let labels = tray_labels(next.vietnamese);
                                item_open.set_text(labels.open);
                                item_settings.set_text(labels.settings);
                                item_pause.set_text(labels.pause_all);
                                item_resume.set_text(labels.resume_all);
                                item_autostart.set_text(labels.autostart);
                                item_quit.set_text(labels.quit);
                            }
                            if next.autostart != shown.autostart {
                                // Settings (or the daemon's registry sync) changed auto-start:
                                // show the real value and keep the click handler's base in step.
                                let _ = item_autostart.set_checked(next.autostart);
                                autostart_state.store(
                                    next.autostart,
                                    std::sync::atomic::Ordering::Relaxed,
                                );
                            }
                            shown = next;
                        }
                        continue;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        })
        .map(|handle| (handle, updater))
}

/// Generates a crisp 16×16 RGBA cyan/indigo download arrow icon programmatically (no external `.ico`).
fn build_embedded_tray_icon() -> Icon {
    const W: u32 = 16;
    const H: u32 = 16;
    let mut rgba = vec![0u8; (W * H * 4) as usize];
    for y in 0..H {
        for x in 0..W {
            let idx = ((y * W + x) * 4) as usize;
            let dx = x as f32 - 7.5;
            let dy = y as f32 - 7.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 7.2 {
                // Dark indigo circular badge
                rgba[idx] = 28;
                rgba[idx + 1] = 38;
                rgba[idx + 2] = 68;
                rgba[idx + 3] = 255;

                // Bright cyan downward arrow
                let in_stem = (6..=9).contains(&x) && (3..=9).contains(&y);
                let in_head = (8..=12).contains(&y) && {
                    let half = (12 - y) as i32;
                    let cx = x as i32;
                    cx >= 7 - half && cx <= 8 + half
                };
                if in_stem || in_head {
                    rgba[idx] = 56;
                    rgba[idx + 1] = 189;
                    rgba[idx + 2] = 248;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    Icon::from_rgba(rgba, W, H).expect("valid 16x16 RGBA tray icon")
}

fn create_session_watch_window() -> HWND {
    let class_name: Vec<u16> = OsStr::new("MagicDownSessionWatch")
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    unsafe {
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(session_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: std::ptr::null_mut(),
            hIcon: std::ptr::null_mut(),
            hCursor: std::ptr::null_mut(),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            class_name.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null(),
        )
    }
}

unsafe extern "system" fn session_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_QUERYENDSESSION => {
            if let Some(tx) = ENDSESSION_TX.get() {
                let _ = tx.send(TrayAction::WindowsSessionEnding);
            }
            1 // Allow Windows logoff/reboot after triggering clean WAL checkpoint
        }
        WM_ENDSESSION => {
            if wparam != 0 {
                if let Some(tx) = ENDSESSION_TX.get() {
                    let _ = tx.send(TrayAction::WindowsSessionEnding);
                }
                unsafe {
                    PostQuitMessage(0);
                }
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_menu_is_localized_and_has_a_settings_entry() {
        let en = tray_labels(false);
        let vi = tray_labels(true);
        assert_eq!(en.settings, "Settings…");
        assert_eq!(vi.settings, "Cài đặt…");
        assert_eq!(vi.quit, "Thoát");
        assert_ne!(en.pause_all, vi.pause_all);
    }

    #[test]
    fn tray_tooltip_reflects_activity() {
        let state = |vietnamese, active_downloads| TrayState {
            vietnamese,
            active_downloads,
            autostart: false,
        };
        assert_eq!(tray_tooltip(state(false, 0)), "Magic Down — Idle");
        assert_eq!(tray_tooltip(state(false, 1)), "Magic Down — 1 downloading");
        assert_eq!(tray_tooltip(state(false, 3)), "Magic Down — 3 downloading");
        assert_eq!(tray_tooltip(state(true, 0)), "Magic Down — Đang rảnh");
        assert_eq!(tray_tooltip(state(true, 2)), "Magic Down — 2 đang tải");
    }
}

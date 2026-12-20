use magicdown_protocol::{DaemonCommand, RpcRequest};
use std::ffi::OsStr;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentProcess, OpenProcessToken, ResetEvent, SetEvent,
    WaitForSingleObject,
};

const UI_MUTEX_NAME: &str = "Local\\MagicDownUiSingleton";
/// Session-scoped event a second launch sets to ask the running UI to open its Settings dialog
/// (`--open-settings` on the losing instance). The daemon's `ShowUi` carries no settings intent
/// and its wire protocol is owned elsewhere, so the handoff stays UI-local.
const UI_OPEN_SETTINGS_EVENT: &str = "Local\\MagicDownUiOpenSettings";

fn wide_name(name: &str) -> Vec<u16> {
    OsStr::new(name).encode_wide().chain(std::iter::once(0)).collect()
}

/// The running UI's end of the `--open-settings` handoff: a manual-reset event it polls in its
/// existing 120 ms timer. Dropped (and closed) when the process exits.
pub struct OpenSettingsSignal(HANDLE);

impl OpenSettingsSignal {
    /// Raw handle for the polling loop; the signal itself stays owned by `main`.
    pub fn raw(&self) -> isize {
        self.0 as isize
    }
}

impl Drop for OpenSettingsSignal {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Creates (or opens) the handoff event. `None` when Win32 refuses; the handoff then does
/// nothing and the losing launch degrades to a plain focus request.
pub fn create_open_settings_signal() -> Option<OpenSettingsSignal> {
    let name = wide_name(UI_OPEN_SETTINGS_EVENT);
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(OpenSettingsSignal(handle))
}

/// Sets the handoff event so the already-running UI opens Settings. Best effort.
fn signal_open_settings() {
    let name = wide_name(UI_OPEN_SETTINGS_EVENT);
    let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return;
    }
    unsafe {
        SetEvent(handle);
        CloseHandle(handle);
    }
}

/// Blocks a background watcher thread until the handoff event fires. Returns false when no
/// signal handle exists (caller threads should then just exit).
pub fn wait_open_settings_request(raw: isize) -> bool {
    if raw == 0 {
        return false;
    }
    unsafe { WaitForSingleObject(raw as HANDLE, u32::MAX) == WAIT_OBJECT_0 }
}

/// Consumes a pending "open settings" request (true once per signal).
pub fn take_open_settings_request(raw: isize) -> bool {
    if raw == 0 {
        return false;
    }
    let fired = unsafe { WaitForSingleObject(raw as HANDLE, 0) == WAIT_OBJECT_0 };
    if fired {
        unsafe {
            ResetEvent(raw as HANDLE);
        }
    }
    fired
}

pub struct UiSingletonGuard {
    handle: HANDLE,
}

unsafe impl Send for UiSingletonGuard {}
unsafe impl Sync for UiSingletonGuard {}

impl Drop for UiSingletonGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Enforces `Local\MagicDownUiSingleton`. Returns `Ok(None)` if a UI window is already open.
pub fn acquire_ui_singleton() -> std::io::Result<Option<UiSingletonGuard>> {
    let wide: Vec<u16> = OsStr::new(UI_MUTEX_NAME)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe { CreateMutexW(std::ptr::null(), 1, wide.as_ptr()) };
    if handle.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let err = unsafe { GetLastError() };
    if err == ERROR_ALREADY_EXISTS {
        unsafe {
            CloseHandle(handle);
        }
        return Ok(None);
    }
    Ok(Some(UiSingletonGuard { handle }))
}

/// Returns the current Windows user's SID string for SID-scoped Named Pipe resolution.
pub fn current_user_sid_string() -> String {
    unsafe {
        let mut token: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return "unknown".to_string();
        }
        let mut needed: u32 = 0;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        if needed == 0 {
            CloseHandle(token);
            return "unknown".to_string();
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = GetTokenInformation(
            token,
            TokenUser,
            buf.as_mut_ptr() as *mut _,
            needed,
            &mut needed,
        );
        CloseHandle(token);
        if ok == 0 {
            return "unknown".to_string();
        }
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut sid_w: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut sid_w) == 0 || sid_w.is_null() {
            return "unknown".to_string();
        }
        let mut len = 0usize;
        while *sid_w.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(sid_w, len);
        let s = String::from_utf16_lossy(slice);
        LocalFree(sid_w as _);
        s
    }
}

pub fn pipe_name_for_current_user() -> String {
    format!(r"\\.\pipe\magicdown-ipc-v1-{}", current_user_sid_string())
}

/// Forwards `DaemonCommand::ShowUi { pending_add_id }` to the daemon so it raises the existing
/// UI, and — when this launch carried `--open-settings` — asks that UI to open Settings too.
pub fn forward_focus_request(pending_add_id: Option<String>, open_settings: bool) {
    if open_settings {
        signal_open_settings();
    }
    let pipe = pipe_name_for_current_user();
    if let Ok(mut file) = std::fs::OpenOptions::new().read(true).write(true).open(&pipe) {
        let req = RpcRequest {
            id: "ui-focus-handoff".into(),
            command: DaemonCommand::ShowUi { pending_add_id },
        };
        if let Ok(mut line) = serde_json::to_string(&req) {
            line.push('\n');
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
    }
}

/// Extracts `--pending-add <uuid>` from CLI arguments (never accepts raw URLs).
pub fn parse_pending_add_arg() -> Option<String> {
    std::env::args()
        .skip_while(|a| a != "--pending-add")
        .nth(1)
        .filter(|s| !s.is_empty() && s.len() <= 64)
}

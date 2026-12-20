use magicdown_protocol::{ClientKind, DaemonCommand, RpcRequest};
use std::ffi::OsStr;
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::time::Duration;
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows_sys::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcessToken,
};

const DAEMON_MUTEX_NAME: &str = "Local\\MagicDownDaemonSingleton";

/// RAII guard for the session-scoped daemon singleton mutex (`Local\MagicDownDaemonSingleton`).
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

unsafe impl Send for SingleInstanceGuard {}
unsafe impl Sync for SingleInstanceGuard {}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Attempts to acquire `Local\MagicDownDaemonSingleton`, briefly retrying if a previous
/// daemon instance is in the middle of shutting down.
/// Returns `Ok(Some(guard))` if this process is the primary daemon, or `Ok(None)` if another
/// instance is already running.
pub fn acquire_daemon_singleton() -> std::io::Result<Option<SingleInstanceGuard>> {
    let wide = to_wide_null(OsStr::new(DAEMON_MUTEX_NAME));

    for attempt in 0..5 {
        let handle = unsafe { CreateMutexW(std::ptr::null(), 1, wide.as_ptr()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let err = unsafe { GetLastError() };
        if err != ERROR_ALREADY_EXISTS {
            return Ok(Some(SingleInstanceGuard { handle }));
        }
        unsafe {
            CloseHandle(handle);
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(80));
        }
    }

    Ok(None)
}

/// Returns the current Windows user's SID string (e.g. `S-1-5-21-...`) for SID-scoped Named Pipes.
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

/// Canonical SID-scoped Named Pipe path `\\.\pipe\magicdown-ipc-v1-<SID>`.
pub fn pipe_name_for_current_user() -> String {
    format!(r"\\.\pipe\magicdown-ipc-v1-{}", current_user_sid_string())
}

fn send_cli_pipe_command(command: DaemonCommand, req_id: &str) -> std::io::Result<()> {
    let pipe_path = pipe_name_for_current_user();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&pipe_path)?;
    let mut writer = file.try_clone()?;
    let mut reader = BufReader::new(file);

    let hello = RpcRequest {
        id: format!("{req_id}-hello"),
        command: DaemonCommand::ClientHello {
            kind: ClientKind::Cli,
        },
    };
    let mut hello_line = serde_json::to_string(&hello).unwrap_or_default();
    hello_line.push('\n');
    writer.write_all(hello_line.as_bytes())?;
    writer.flush()?;
    let mut sink = String::new();
    let _ = reader.read_line(&mut sink);

    let req = RpcRequest {
        id: req_id.into(),
        command,
    };
    let mut line = serde_json::to_string(&req).unwrap_or_default();
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    writer.flush()?;
    sink.clear();
    let _ = reader.read_line(&mut sink);
    Ok(())
}

/// Forwards `DaemonCommand::ShowUi` to an already-running daemon over the SID-scoped Named Pipe.
pub fn forward_show_ui_to_running_daemon() -> std::io::Result<()> {
    send_cli_pipe_command(
        DaemonCommand::ShowUi {
            pending_add_id: None,
        },
        "show-ui-handoff",
    )
}

/// Requests a clean shutdown from an already-running daemon over the SID-scoped Named Pipe
/// and waits for `Local\MagicDownDaemonSingleton` to release so installers can
/// overwrite `.exe` binaries without file-lock errors.
pub fn forward_shutdown_to_running_daemon() -> std::io::Result<()> {
    let _ = send_cli_pipe_command(DaemonCommand::ShutdownDaemon, "daemon-quit-cli");

    // Wait up to 5s for the singleton mutex to become free.
    for _ in 0..50 {
        if let Ok(Some(_guard)) = acquire_daemon_singleton() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Trims unused working-set pages back to Windows when the daemon transitions to idle.
pub fn trim_working_set() {
    unsafe {
        let _ = K32EmptyWorkingSet(GetCurrentProcess());
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

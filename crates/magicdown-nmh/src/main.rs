use magicdown_protocol::{
    ClientKind, DaemonCommand, DaemonMessage, MAX_IPC_FRAME_BYTES, NMH_HOST_NAME, PROTOCOL_VERSION,
    RpcRequest, RpcResponse, RpcResult,
};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const ERROR_FILE_NOT_FOUND: i32 = 2;
const ERROR_PIPE_BUSY: i32 = 231;
const DAEMON_WAKE_TIMEOUT: Duration = Duration::from_millis(3500);

/// Returns the current Windows user's SID string (e.g. `S-1-5-21-...`).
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

/// Reads a single Chrome/Firefox Native Messaging frame (4-byte LE length prefix + JSON payload).
/// Returns `Ok(None)` on clean EOF at frame boundary.
pub fn read_native_frame<R: Read>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e),
    }

    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid native messaging frame length: {len}"),
        ));
    }

    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

/// Writes a single Chrome/Firefox Native Messaging frame (4-byte LE length prefix + JSON payload).
pub fn write_native_frame<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("native messaging response exceeded {MAX_IPC_FRAME_BYTES} bytes"),
        ));
    }
    let len = (payload.len() as u32).to_le_bytes();
    writer.write_all(&len)?;
    writer.write_all(payload)?;
    writer.flush()
}

fn daemon_exe_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join("magicdown-daemon.exe");
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("magicdown-daemon.exe")
}

fn spawn_daemon_minimized() -> io::Result<()> {
    let exe = daemon_exe_path();
    Command::new(exe)
        .arg("--minimized")
        // Never inherit browser Native Messaging stdin/stdout pipes!
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()?;
    Ok(())
}

struct PipeConnection {
    reader: BufReader<File>,
    writer: File,
}

impl PipeConnection {
    fn connect_or_wake(pipe_name: &str) -> io::Result<Self> {
        let mut spawned = false;
        let deadline = Instant::now() + DAEMON_WAKE_TIMEOUT;
        let mut backoff_ms = 50u64;

        loop {
            match OpenOptions::new().read(true).write(true).open(pipe_name) {
                Ok(file) => {
                    let writer = file.try_clone()?;
                    let mut conn = Self {
                        reader: BufReader::new(file),
                        writer,
                    };
                    conn.send_client_hello()?;
                    return Ok(conn);
                }
                Err(e) => {
                    let raw = e.raw_os_error();
                    let is_not_found =
                        e.kind() == io::ErrorKind::NotFound || raw == Some(ERROR_FILE_NOT_FOUND);
                    let is_busy = raw == Some(ERROR_PIPE_BUSY);

                    if is_not_found && !spawned {
                        spawn_daemon_minimized()?;
                        spawned = true;
                    } else if !is_not_found && !is_busy {
                        return Err(e);
                    }

                    if Instant::now() >= deadline {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("timed out waiting for Magic Down daemon pipe: {e}"),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(backoff_ms));
                    backoff_ms = (backoff_ms + 50).min(200);
                }
            }
        }
    }

    fn send_client_hello(&mut self) -> io::Result<()> {
        let hello = RpcRequest {
            id: "nmh-hello".to_string(),
            command: DaemonCommand::ClientHello {
                kind: ClientKind::Nmh,
            },
        };
        let _ = self.round_trip(&hello)?;
        Ok(())
    }

    fn round_trip(&mut self, req: &RpcRequest) -> io::Result<RpcResponse> {
        let mut line = serde_json::to_vec(req).map_err(io::Error::other)?;
        line.push(b'\n');
        self.writer.write_all(&line)?;
        self.writer.flush()?;

        let mut buf = String::new();
        loop {
            buf.clear();
            let n = self.reader.read_line(&mut buf)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "daemon closed named pipe",
                ));
            }
            if buf.len() > MAX_IPC_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "daemon IPC frame exceeded limit",
                ));
            }
            let msg: DaemonMessage = serde_json::from_str(buf.trim_end())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if let DaemonMessage::Response(resp) = msg
                && (resp.id == req.id || resp.id.is_empty())
            {
                return Ok(resp);
            }
            // Ignore asynchronous DaemonEvent / Pong frames on the NMH request-response channel.
        }
    }
}

fn ensure_connected<'a>(
    conn: &'a mut Option<PipeConnection>,
    pipe_name: &str,
) -> io::Result<&'a mut PipeConnection> {
    if conn.is_none() {
        *conn = Some(PipeConnection::connect_or_wake(pipe_name)?);
    }
    Ok(conn.as_mut().expect("connection initialized"))
}

fn execute_rpc(
    conn: &mut Option<PipeConnection>,
    pipe_name: &str,
    req: &RpcRequest,
) -> RpcResponse {
    for attempt in 0..2 {
        match ensure_connected(conn, pipe_name).and_then(|c| c.round_trip(req)) {
            Ok(resp) => return resp,
            Err(e) => {
                *conn = None;
                if attempt == 1 {
                    return RpcResponse {
                        id: req.id.clone(),
                        result: RpcResult::Error {
                            code: "nmh_pipe_error".to_string(),
                            message: e.to_string(),
                        },
                    };
                }
            }
        }
    }
    unreachable!()
}

/// Strict allowlist of daemon commands that the browser extension may invoke through NMH.
pub fn is_allowed_nmh_command(cmd: &DaemonCommand) -> bool {
    matches!(
        cmd,
        DaemonCommand::GetBridgeInfo
            | DaemonCommand::AddDownload(_)
            | DaemonCommand::GetSnapshot
            | DaemonCommand::Pause { .. }
            | DaemonCommand::Resume { .. }
            | DaemonCommand::Cancel { .. }
            | DaemonCommand::ShowUi { .. }
            | DaemonCommand::ProbeMedia { .. }
    )
}

fn main() {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();

    let pipe_name = pipe_name_for_current_user();
    let mut conn: Option<PipeConnection> = None;

    while let Ok(Some(frame)) = read_native_frame(&mut reader) {
        let val: serde_json::Value = match serde_json::from_slice(&frame) {
            Ok(v) => v,
            Err(e) => {
                let err_resp = RpcResponse {
                    id: String::new(),
                    result: RpcResult::Error {
                        code: "invalid_json".to_string(),
                        message: format!("invalid JSON from extension: {e}"),
                    },
                };
                if let Ok(bytes) = serde_json::to_vec(&err_resp) {
                    let _ = write_native_frame(&mut writer, &bytes);
                }
                continue;
            }
        };

        // Lightweight health/wake ping used by extension Options & startup check.
        if val.get("action").and_then(|v| v.as_str()) == Some("ping") {
            let id = val
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or("ping")
                .to_string();
            let wake_res = ensure_connected(&mut conn, &pipe_name);
            let reply = match wake_res {
                Ok(_) => serde_json::json!({
                    "id": id,
                    "ok": true,
                    "host": NMH_HOST_NAME,
                    "protocol_version": PROTOCOL_VERSION,
                    "daemon_awake": true,
                }),
                Err(e) => serde_json::json!({
                    "id": id,
                    "ok": false,
                    "host": NMH_HOST_NAME,
                    "protocol_version": PROTOCOL_VERSION,
                    "daemon_awake": false,
                    "error": e.to_string(),
                }),
            };
            if let Ok(bytes) = serde_json::to_vec(&reply) {
                if write_native_frame(&mut writer, &bytes).is_err() {
                    break;
                }
            }
            continue;
        }

        let mut req: RpcRequest = match serde_json::from_value(val) {
            Ok(r) => r,
            Err(e) => {
                let err_resp = RpcResponse {
                    id: String::new(),
                    result: RpcResult::Error {
                        code: "bad_request".to_string(),
                        message: format!("invalid RpcRequest: {e}"),
                    },
                };
                if let Ok(bytes) = serde_json::to_vec(&err_resp) {
                    let _ = write_native_frame(&mut writer, &bytes);
                }
                continue;
            }
        };

        // Strict NMH allowlist: reject all privileged, admin, settings, pending-add, and updater RPCs.
        if !is_allowed_nmh_command(&req.command) {
            let err_resp = RpcResponse {
                id: req.id,
                result: RpcResult::Error {
                    code: "forbidden".to_string(),
                    message: "command is not permitted via Native Messaging host".to_string(),
                },
            };
            if let Ok(bytes) = serde_json::to_vec(&err_resp)
                && write_native_frame(&mut writer, &bytes).is_err()
            {
                break;
            }
            continue;
        }

        // Defense-in-depth: strip arbitrary save_dir from browser extension downloads.
        if let DaemonCommand::AddDownload(ref mut add) = req.command {
            add.save_dir = None;
        }

        let resp = execute_rpc(&mut conn, &pipe_name, &req);
        if let Ok(bytes) = serde_json::to_vec(&resp)
            && write_native_frame(&mut writer, &bytes).is_err()
        {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn native_messaging_framing_round_trip_and_eof() {
        let mut wire = Vec::new();
        let msg1 = br#"{"id":"1","command":{"command":"get_snapshot"}}"#;
        let msg2 = br#"{"id":"2","action":"ping"}"#;

        write_native_frame(&mut wire, msg1).unwrap();
        write_native_frame(&mut wire, msg2).unwrap();

        let mut cur = Cursor::new(wire);
        assert_eq!(read_native_frame(&mut cur).unwrap().as_deref(), Some(&msg1[..]));
        assert_eq!(read_native_frame(&mut cur).unwrap().as_deref(), Some(&msg2[..]));
        assert_eq!(read_native_frame(&mut cur).unwrap(), None);
    }

    #[test]
    fn native_messaging_rejects_zero_and_oversized_frames() {
        let zero = 0u32.to_le_bytes();
        let mut cur_zero = Cursor::new(zero.to_vec());
        assert!(read_native_frame(&mut cur_zero).is_err());

        let too_big = ((MAX_IPC_FRAME_BYTES as u32) + 1).to_le_bytes();
        let mut cur_big = Cursor::new(too_big.to_vec());
        assert!(read_native_frame(&mut cur_big).is_err());

        let mut out = Vec::new();
        let huge = vec![b'a'; MAX_IPC_FRAME_BYTES + 1];
        assert!(write_native_frame(&mut out, &huge).is_err());
    }

    #[test]
    fn pipe_name_is_sid_scoped() {
        let pipe = pipe_name_for_current_user();
        assert!(pipe.starts_with(r"\\.\pipe\magicdown-ipc-v1-"));
        assert!(pipe.len() > r"\\.\pipe\magicdown-ipc-v1-".len());
    }

    #[test]
    fn nmh_allowlist_blocks_privileged_commands_and_allows_extension_ops() {
        use magicdown_protocol::{AppSettings, PostQueueAction};
        use std::collections::BTreeMap;

        assert!(is_allowed_nmh_command(&DaemonCommand::GetBridgeInfo));
        assert!(is_allowed_nmh_command(&DaemonCommand::GetSnapshot));
        assert!(is_allowed_nmh_command(&DaemonCommand::Pause {
            id: "1".into()
        }));
        assert!(is_allowed_nmh_command(&DaemonCommand::Resume {
            id: "1".into()
        }));
        assert!(is_allowed_nmh_command(&DaemonCommand::Cancel {
            id: "1".into()
        }));
        assert!(is_allowed_nmh_command(&DaemonCommand::ShowUi {
            pending_add_id: None
        }));
        assert!(is_allowed_nmh_command(&DaemonCommand::ProbeMedia {
            url: "https://example.com/v".into(),
            headers: BTreeMap::new(),
            cookies: None,
            referrer: None,
            user_agent: None,
        }));

        // Privileged commands MUST be rejected
        assert!(!is_allowed_nmh_command(&DaemonCommand::ClientHello {
            kind: ClientKind::Ui
        }));
        assert!(!is_allowed_nmh_command(&DaemonCommand::UpdateSettings(
            AppSettings::default()
        )));
        assert!(!is_allowed_nmh_command(&DaemonCommand::ShutdownDaemon));
        assert!(!is_allowed_nmh_command(&DaemonCommand::ConfirmPendingAdd {
            pending_add_id: "p1".into(),
            url: None,
            filename_override: None,
            save_dir: None,
            category: None,
            connections: None,
            start_immediately: true,
            task_kind: None,
            note: None,
            queue_id: None,
        }));
        assert!(!is_allowed_nmh_command(&DaemonCommand::Remove {
            id: "1".into(),
            delete_file: true,
        }));
        assert!(!is_allowed_nmh_command(
            &DaemonCommand::ConfirmPostQueueAction {
                action: PostQueueAction::Shutdown
            }
        ));
        assert!(!is_allowed_nmh_command(&DaemonCommand::RepairNativeMessaging));
    }
}

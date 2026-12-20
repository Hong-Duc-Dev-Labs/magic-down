use magicdown_protocol::{
    ClientKind, DaemonCommand, DaemonMessage, MAX_IPC_FRAME_BYTES, RpcRequest, RpcResponse,
};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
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
const DAEMON_WAKE_TIMEOUT: Duration = Duration::from_millis(4000);

static NEXT_REQ_ID: AtomicU64 = AtomicU64::new(1);

/// Abstraction over the daemon RPC transport for testability.
pub trait DaemonTransport {
    fn call(&mut self, command: DaemonCommand) -> io::Result<RpcResponse>;
}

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

/// Resolves sibling `magicdown-daemon.exe` next to `magicdown-cli.exe`, falling back to PATH.
pub fn daemon_exe_path() -> PathBuf {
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

/// Spawns `magicdown-daemon.exe --minimized` detached without inheriting stdio handles.
pub fn spawn_daemon_minimized() -> io::Result<()> {
    let exe = daemon_exe_path();
    Command::new(exe)
        .arg("--minimized")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()?;
    Ok(())
}

/// Synchronous SID-scoped Named Pipe client that always declares `ClientHello { kind }` first.
pub struct PipeClient {
    reader: BufReader<File>,
    writer: File,
    client_kind: ClientKind,
}

impl PipeClient {
    /// Connects to the daemon Named Pipe, auto-waking `magicdown-daemon.exe --minimized` if stopped.
    pub fn connect_or_wake(kind: ClientKind) -> io::Result<Self> {
        let pipe_name = pipe_name_for_current_user();
        Self::connect_or_wake_at(&pipe_name, kind, true)
    }

    /// Connects to a specific pipe path, optionally spawning the daemon when missing.
    pub fn connect_or_wake_at(
        pipe_name: &str,
        kind: ClientKind,
        allow_spawn: bool,
    ) -> io::Result<Self> {
        let mut spawned = false;
        let deadline = Instant::now() + DAEMON_WAKE_TIMEOUT;
        let mut backoff_ms = 50u64;

        loop {
            match OpenOptions::new().read(true).write(true).open(pipe_name) {
                Ok(file) => {
                    let writer = file.try_clone()?;
                    let mut client = Self {
                        reader: BufReader::new(file),
                        writer,
                        client_kind: kind,
                    };
                    client.send_client_hello()?;
                    return Ok(client);
                }
                Err(e) => {
                    let raw = e.raw_os_error();
                    let is_not_found =
                        e.kind() == io::ErrorKind::NotFound || raw == Some(ERROR_FILE_NOT_FOUND);
                    let is_busy = raw == Some(ERROR_PIPE_BUSY);

                    if is_not_found && allow_spawn && !spawned {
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
        let hello = build_client_hello_request(self.client_kind);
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
                    "daemon IPC frame exceeded 1 MiB limit",
                ));
            }
            let msg: DaemonMessage = serde_json::from_str(buf.trim_end())
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if let DaemonMessage::Response(resp) = msg
                && (resp.id == req.id || resp.id.is_empty())
            {
                return Ok(resp);
            }
        }
    }
}

impl DaemonTransport for PipeClient {
    fn call(&mut self, command: DaemonCommand) -> io::Result<RpcResponse> {
        let seq = NEXT_REQ_ID.fetch_add(1, Ordering::Relaxed);
        let prefix = match self.client_kind {
            ClientKind::Mcp => "mcp",
            ClientKind::Cli => "cli",
            ClientKind::Nmh => "nmh",
            ClientKind::Ui => "ui",
        };
        let req = RpcRequest {
            id: format!("{prefix}-{seq}"),
            command,
        };
        self.round_trip(&req)
    }
}

/// Lazy-connecting transport that wakes the daemon on first call and reconnects once on pipe drop.
pub struct ReconnectingPipeTransport {
    kind: ClientKind,
    conn: Option<PipeClient>,
}

impl ReconnectingPipeTransport {
    pub fn new(kind: ClientKind) -> Self {
        Self { kind, conn: None }
    }
}

impl DaemonTransport for ReconnectingPipeTransport {
    fn call(&mut self, command: DaemonCommand) -> io::Result<RpcResponse> {
        for attempt in 0..2 {
            if self.conn.is_none() {
                self.conn = Some(PipeClient::connect_or_wake(self.kind)?);
            }
            let res = self
                .conn
                .as_mut()
                .expect("connection initialized")
                .call(command.clone());
            match res {
                Ok(resp) => return Ok(resp),
                Err(e) => {
                    self.conn = None;
                    if attempt == 1 {
                        return Err(e);
                    }
                }
            }
        }
        unreachable!()
    }
}

/// Builds the mandatory first-frame `ClientHello` request for CLI/MCP sessions.
pub fn build_client_hello_request(kind: ClientKind) -> RpcRequest {
    let prefix = match kind {
        ClientKind::Cli => "cli-hello",
        ClientKind::Mcp => "mcp-hello",
        ClientKind::Nmh => "nmh-hello",
        ClientKind::Ui => "ui-hello",
    };
    RpcRequest {
        id: prefix.to_string(),
        command: DaemonCommand::ClientHello { kind },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipe_name_is_sid_scoped() {
        let pipe = pipe_name_for_current_user();
        assert!(pipe.starts_with(r"\\.\pipe\magicdown-ipc-v1-"));
        assert!(pipe.len() > r"\\.\pipe\magicdown-ipc-v1-".len());
    }

    #[test]
    fn client_hello_never_claims_ui_for_cli_or_mcp() {
        let cli_hello = build_client_hello_request(ClientKind::Cli);
        assert_eq!(
            cli_hello.command,
            DaemonCommand::ClientHello {
                kind: ClientKind::Cli
            }
        );

        let mcp_hello = build_client_hello_request(ClientKind::Mcp);
        assert_eq!(
            mcp_hello.command,
            DaemonCommand::ClientHello {
                kind: ClientKind::Mcp
            }
        );
    }
}

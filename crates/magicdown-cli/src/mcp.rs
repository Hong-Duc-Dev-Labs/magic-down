use crate::pipe::DaemonTransport;
use magicdown_protocol::{
    AddDownloadRequest, AppSettings, DaemonCommand, DownloadDetails, DownloadStatus,
    DownloadTaskKind, MAX_IPC_FRAME_BYTES, RpcResult, redact_headers,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};
use std::os::windows::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};
use url::Url;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 300;
const MAX_WAIT_TIMEOUT_SECS: u64 = 3600;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Runs the MCP JSON-RPC 2.0 stdio server loop until EOF.
pub fn run_mcp_stdio<R: BufRead, W: Write, T: DaemonTransport>(
    reader: &mut R,
    writer: &mut W,
    transport: &mut T,
) -> io::Result<()> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        if line.len() > MAX_IPC_FRAME_BYTES {
            let err = jsonrpc_error(Value::Null, -32600, "JSON-RPC frame exceeded 1 MiB limit");
            write_json_line(writer, &err)?;
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = jsonrpc_error(Value::Null, -32700, &format!("Parse error: {e}"));
                write_json_line(writer, &err)?;
                continue;
            }
        };

        if let Some(resp) = handle_jsonrpc_message(&req, transport) {
            write_json_line(writer, &resp)?;
        }
    }
    Ok(())
}

fn write_json_line<W: Write>(writer: &mut W, val: &Value) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(val).map_err(io::Error::other)?;
    bytes.push(b'\n');
    writer.write_all(&bytes)?;
    writer.flush()
}

/// Processes a single JSON-RPC 2.0 request/notification. Returns `None` for notifications.
pub fn handle_jsonrpc_message<T: DaemonTransport>(
    msg: &Value,
    transport: &mut T,
) -> Option<Value> {
    let id = msg.get("id").cloned();
    let method = match msg.get("method").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => {
            return id.map(|req_id| jsonrpc_error(req_id, -32600, "Invalid Request: missing method"));
        }
    };

    // Notifications carry no `id` and expect no reply.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let req_id = id.unwrap();
    let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

    match method {
        "initialize" => Some(jsonrpc_ok(
            req_id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "magicdown-mcp",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        )),
        "ping" => Some(jsonrpc_ok(req_id, json!({}))),
        "tools/list" => Some(jsonrpc_ok(req_id, json!({ "tools": mcp_tool_definitions() }))),
        "tools/call" => Some(handle_tools_call(req_id, &params, transport)),
        other => Some(jsonrpc_error(
            req_id,
            -32601,
            &format!("Method not found: {other}"),
        )),
    }
}

fn handle_tools_call<T: DaemonTransport>(
    req_id: Value,
    params: &Value,
    transport: &mut T,
) -> Value {
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return jsonrpc_error(req_id, -32602, "Invalid params: missing tool 'name'");
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    // Mandatory opt-in gate: check daemon settings before allowing ANY tool execution.
    let settings = match fetch_settings(transport) {
        Ok(s) => s,
        Err(e) => return jsonrpc_ok(req_id, tool_error(&format!("Daemon IPC error: {e}"))),
    };
    if !settings.mcp_enabled {
        return jsonrpc_ok(
            req_id,
            tool_error(
                "MCP server is disabled in Magic Down Settings. Enable 'MCP Server (AI Agents)' in Settings to allow tool calls.",
            ),
        );
    }

    let result = match name {
        "magicdown_add_download" => tool_add_download(&args, &settings, transport),
        "magicdown_list_downloads" => tool_list_downloads(&args, transport),
        "magicdown_get_status" => tool_get_status(&args, transport),
        "magicdown_wait_download" => tool_wait_download(&args, transport),
        "magicdown_probe_url" => tool_probe_url(&args, transport),
        unknown => Err(format!("Unknown MCP tool: {unknown}")),
    };

    match result {
        Ok(payload) => jsonrpc_ok(req_id, tool_ok(&payload)),
        Err(err_msg) => jsonrpc_ok(req_id, tool_error(&err_msg)),
    }
}

fn fetch_settings<T: DaemonTransport>(transport: &mut T) -> Result<AppSettings, String> {
    let resp = transport
        .call(DaemonCommand::GetSettings)
        .map_err(|e| e.to_string())?;
    match resp.result {
        RpcResult::Settings(s) => Ok(s),
        RpcResult::Snapshot(snap) => Ok(snap.settings),
        RpcResult::Error { message, .. } => Err(message),
        other => Err(format!("unexpected daemon response to GetSettings: {other:?}")),
    }
}

fn tool_add_download<T: DaemonTransport>(
    args: &Value,
    settings: &AppSettings,
    transport: &mut T,
) -> Result<Value, String> {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required argument: 'url'".to_string())?;

    // Strict SSRF check: MCP prompts are untrusted and must never hit localhost/LAN/metadata IPs.
    validate_mcp_url(url)?;

    let save_dir = match args.get("save_dir").and_then(|v| v.as_str()) {
        Some(raw) if !raw.trim().is_empty() => {
            Some(validate_mcp_save_dir(Path::new(raw), &settings.default_download_dir)?)
        }
        _ => None,
    };

    let filename_hint = args
        .get("filename_hint")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let queue_id = args
        .get("queue_id")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let expected_sha256 = args
        .get("expected_sha256")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let connections = args
        .get("connections")
        .and_then(|v| v.as_u64())
        .map(|n| n.clamp(1, 32) as u8);
    let start_immediately = args
        .get("start_immediately")
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    // Security invariant: never accept raw cookies or arbitrary auth headers from MCP tool prompts.
    let req = AddDownloadRequest {
        url: url.to_string(),
        filename_hint,
        save_dir,
        capture: None,
        note: None,
        headers: BTreeMap::new(),
        cookies: None,
        referrer: None,
        user_agent: None,
        connections,
        category: None,
        start_immediately,
        confirm_in_ui: false,
        bulk_confirmed: false,
        task_kind: DownloadTaskKind::Http,
        expected_sha256,
        queue_id,
        client_profile: None,
    };

    let resp = transport
        .call(DaemonCommand::AddDownload(req))
        .map_err(|e| format!("daemon IPC failed: {e}"))?;
    match resp.result {
        RpcResult::AddDownloadAck {
            download_id,
            queued,
            pending_add_id,
        } => Ok(json!({
            "download_id": download_id,
            "queued": queued,
            "pending_add_id": pending_add_id,
        })),
        RpcResult::Error { code, message } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected daemon response: {other:?}")),
    }
}

fn tool_list_downloads<T: DaemonTransport>(
    args: &Value,
    transport: &mut T,
) -> Result<Value, String> {
    let status_filter = args
        .get("status")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase());
    let queue_filter = args.get("queue_id").and_then(|v| v.as_str());
    let limit = args
        .get("limit")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize);

    let resp = transport
        .call(DaemonCommand::GetSnapshot)
        .map_err(|e| format!("daemon IPC failed: {e}"))?;
    match resp.result {
        RpcResult::Snapshot(snap) => {
            let mut items: Vec<_> = snap
                .downloads
                .into_iter()
                .filter(|d| {
                    if let Some(ref st) = status_filter {
                        let d_str = format!("{:?}", d.status).to_ascii_lowercase();
                        if d_str != *st {
                            return false;
                        }
                    }
                    if let Some(q) = queue_filter
                        && d.queue_id != q
                    {
                        return false;
                    }
                    true
                })
                .collect();
            if let Some(lim) = limit {
                items.truncate(lim);
            }
            Ok(json!({
                "downloads": items,
                "active_count": snap.active_count,
                "global_speed_bps": snap.global_speed_bps,
            }))
        }
        RpcResult::Error { code, message } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected daemon response: {other:?}")),
    }
}

fn tool_get_status<T: DaemonTransport>(
    args: &Value,
    transport: &mut T,
) -> Result<Value, String> {
    let id = args
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required argument: 'id'".to_string())?;

    let details = fetch_redacted_details(id, transport)?;
    serde_json::to_value(details).map_err(|e| e.to_string())
}

fn tool_wait_download<T: DaemonTransport>(
    args: &Value,
    transport: &mut T,
) -> Result<Value, String> {
    let id = args
        .get("id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required argument: 'id'".to_string())?;
    let timeout_secs = args
        .get("timeout_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(DEFAULT_WAIT_TIMEOUT_SECS)
        .clamp(1, MAX_WAIT_TIMEOUT_SECS);

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    loop {
        let details = fetch_redacted_details(id, transport)?;
        if is_terminal_status(details.snapshot.status) {
            return serde_json::to_value(details).map_err(|e| e.to_string());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out after {timeout_secs}s waiting for download '{id}' (status: {:?})",
                details.snapshot.status
            ));
        }
        std::thread::sleep(WAIT_POLL_INTERVAL);
    }
}

fn tool_probe_url<T: DaemonTransport>(
    args: &Value,
    transport: &mut T,
) -> Result<Value, String> {
    let url = args
        .get("url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required argument: 'url'".to_string())?;

    validate_mcp_url(url)?;

    let resp = transport
        .call(DaemonCommand::ProbeUrl {
            url: url.to_string(),
            headers: BTreeMap::new(),
            cookies: None,
            referrer: None,
            user_agent: None,
        })
        .map_err(|e| format!("daemon IPC failed: {e}"))?;
    match resp.result {
        RpcResult::ProbeUrlResult(res) => serde_json::to_value(res).map_err(|e| e.to_string()),
        RpcResult::Error { code, message } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected daemon response: {other:?}")),
    }
}

fn fetch_redacted_details<T: DaemonTransport>(
    id: &str,
    transport: &mut T,
) -> Result<DownloadDetails, String> {
    let resp = transport
        .call(DaemonCommand::GetDownloadDetails { id: id.to_string() })
        .map_err(|e| format!("daemon IPC failed: {e}"))?;
    match resp.result {
        RpcResult::DownloadDetails(mut details) => {
            // Defense-in-depth redaction so Cookie / Authorization / Proxy-Authorization never leak.
            details.redacted_headers = redact_headers(&details.redacted_headers);
            Ok(details)
        }
        RpcResult::Error { code, message } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected daemon response: {other:?}")),
    }
}

pub fn is_terminal_status(status: DownloadStatus) -> bool {
    matches!(
        status,
        DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Cancelled
    )
}

/// Validates a URL for MCP calls: only http/https/ftp/ftps and strictly blocks localhost,
/// loopback, link-local, RFC1918 private, CGNAT, ULA, unspecified, and multicast targets.
pub fn validate_mcp_url(raw_url: &str) -> Result<Url, String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("invalid url: {e}"))?;
    match parsed.scheme() {
        "http" | "https" | "ftp" | "ftps" => {}
        other => {
            return Err(format!(
                "disallowed url scheme '{other}' (only http/https/ftp/ftps allowed)"
            ));
        }
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| "invalid url: missing host".to_string())?;
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "localhost" || host_lower.ends_with(".localhost") {
        return Err(format!(
            "blocked target host '{host}': local/private network access is forbidden via MCP"
        ));
    }

    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        if is_disallowed_ip(ip) {
            return Err(format!(
                "blocked target host '{host}': local/private network access is forbidden via MCP"
            ));
        }
        return Ok(parsed);
    }

    let port = parsed.port_or_known_default().unwrap_or(80);
    let addrs = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("dns resolution failed for '{host}': {e}"))?;
    for addr in addrs {
        if is_disallowed_ip(addr.ip()) {
            return Err(format!(
                "blocked target host '{host} -> {}': local/private network access is forbidden via MCP",
                addr.ip()
            ));
        }
    }

    Ok(parsed)
}

fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_v4(v4),
        IpAddr::V6(v6) => is_disallowed_v6(v6),
    }
}

fn is_disallowed_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64)
}

fn is_disallowed_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_v4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
}

fn is_reparse_point(path: &Path) -> bool {
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
}

fn path_starts_with_ci(path: &Path, base: &Path) -> bool {
    let mut p_comps = path.components();
    for b_comp in base.components() {
        let Some(p_comp) = p_comps.next() else {
            return false;
        };
        if p_comp.as_os_str().to_string_lossy().to_lowercase()
            != b_comp.as_os_str().to_string_lossy().to_lowercase()
        {
            return false;
        }
    }
    true
}

/// Validates that an MCP-supplied `save_dir` contains no `..` traversal, no symlinks/junctions,
/// and stays strictly inside `configured_root` BEFORE creating any directories.
pub fn validate_mcp_save_dir(requested: &Path, configured_root: &Path) -> Result<PathBuf, String> {
    let raw_str = requested.to_string_lossy();
    if raw_str.contains("..") {
        return Err("invalid save_dir: path traversal '..' rejected".to_string());
    }
    for comp in requested.components() {
        if matches!(comp, Component::ParentDir) {
            return Err("invalid save_dir: path traversal '..' rejected".to_string());
        }
    }

    if configured_root.exists() && is_reparse_point(configured_root) {
        return Err("configured download root is a symlink/junction".to_string());
    }
    std::fs::create_dir_all(configured_root)
        .map_err(|e| format!("cannot prepare download root: {e}"))?;
    if is_reparse_point(configured_root) {
        return Err("configured download root is a symlink/junction".to_string());
    }
    let canon_root = std::fs::canonicalize(configured_root)
        .map_err(|e| format!("cannot canonicalize download root: {e}"))?;

    let target = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        canon_root.join(requested)
    };

    // Walk existing ancestors BEFORE creating any directories on disk (handles both absolute
    // and relative paths, including pre-existing junctions inside configured_root).
    let mut existing = Some(target.as_path());
    while let Some(cur) = existing {
        if cur.exists() {
            break;
        }
        existing = cur.parent();
    }
    let existing_ancestor = existing
        .ok_or_else(|| "invalid save_dir: path has no existing ancestor".to_string())?;

    let mut cur_opt = Some(existing_ancestor);
    while let Some(cur) = cur_opt {
        if is_reparse_point(cur) {
            return Err("invalid save_dir: path traverses a symlink/junction".to_string());
        }
        if let Ok(canon_cur) = std::fs::canonicalize(cur)
            && path_starts_with_ci(&canon_root, &canon_cur)
            && path_starts_with_ci(&canon_cur, &canon_root)
        {
            break;
        }
        cur_opt = cur.parent();
    }

    let canon_ancestor = std::fs::canonicalize(existing_ancestor)
        .map_err(|e| format!("cannot canonicalize save_dir ancestor: {e}"))?;
    if !path_starts_with_ci(&canon_ancestor, &canon_root) {
        return Err(
            "invalid save_dir: path outside configured download root is not allowed".to_string(),
        );
    }

    std::fs::create_dir_all(&target)
        .map_err(|e| format!("cannot create target save_dir: {e}"))?;
    if is_reparse_point(&target) {
        return Err("invalid save_dir: target is a symlink/junction".to_string());
    }
    let canon_target = std::fs::canonicalize(&target)
        .map_err(|e| format!("cannot canonicalize save_dir: {e}"))?;
    if !path_starts_with_ci(&canon_target, &canon_root) {
        return Err(
            "invalid save_dir: path outside configured download root is not allowed".to_string(),
        );
    }
    Ok(canon_target)
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result
    })
}

fn jsonrpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message
        }
    })
}

fn tool_ok(payload: &Value) -> Value {
    let text = serde_json::to_string_pretty(payload).unwrap_or_else(|_| payload.to_string());
    json!({
        "content": [
            {
                "type": "text",
                "text": text
            }
        ],
        "isError": false
    })
}

fn tool_error(message: &str) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message
            }
        ],
        "isError": true
    })
}

/// Returns the MCP tool catalog exposed by `magicdown-cli mcp`.
pub fn mcp_tool_definitions() -> Value {
    json!([
        {
            "name": "magicdown_add_download",
            "description": "Queue a new file download in Magic Down. Enforces SSRF protection and keeps save_dir strictly within the configured download root.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "HTTP(S) or FTP(S) URL to download (public hosts only)."
                    },
                    "filename_hint": {
                        "type": "string",
                        "description": "Optional preferred filename."
                    },
                    "save_dir": {
                        "type": "string",
                        "description": "Optional subfolder inside Magic Down's configured download directory."
                    },
                    "queue_id": {
                        "type": "string",
                        "description": "Optional queue ID (e.g. 'main', 'media')."
                    },
                    "expected_sha256": {
                        "type": "string",
                        "description": "Optional expected SHA-256 hex digest for verification."
                    },
                    "connections": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 32,
                        "description": "Optional connection count (1-32)."
                    },
                    "start_immediately": {
                        "type": "boolean",
                        "description": "Whether to start immediately (default true)."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        },
        {
            "name": "magicdown_list_downloads",
            "description": "List downloads from Magic Down (credential-free snapshots only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "status": {
                        "type": "string",
                        "description": "Optional status filter: queued, probing, downloading, paused, merging, completed, failed, cancelled."
                    },
                    "queue_id": {
                        "type": "string",
                        "description": "Optional queue ID filter."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional max number of results."
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "magicdown_get_status",
            "description": "Get redacted details and progress for a specific download ID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Download ID."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        {
            "name": "magicdown_wait_download",
            "description": "Wait until a download finishes (completed, failed, or cancelled) or timeout expires.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "Download ID."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 3600,
                        "description": "Timeout in seconds (default 300)."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        },
        {
            "name": "magicdown_probe_url",
            "description": "Probe a public HTTP(S)/FTP(S) URL for filename, file size, and range support (SSRF-safe).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Public URL to probe."
                    }
                },
                "required": ["url"],
                "additionalProperties": false
            }
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use magicdown_protocol::{
        DaemonSnapshot, DownloadCategory, DownloadSnapshot, PROTOCOL_VERSION, RpcResponse,
        UrlProbeResult,
    };
    use std::io::Cursor;

    struct MockTransport {
        mcp_enabled: bool,
        download_root: PathBuf,
        recorded_commands: Vec<DaemonCommand>,
    }

    impl MockTransport {
        fn new(mcp_enabled: bool, download_root: PathBuf) -> Self {
            Self {
                mcp_enabled,
                download_root,
                recorded_commands: Vec::new(),
            }
        }
    }

    impl DaemonTransport for MockTransport {
        fn call(&mut self, command: DaemonCommand) -> io::Result<RpcResponse> {
            self.recorded_commands.push(command.clone());
            let result = match command {
                DaemonCommand::GetSettings => {
                    let mut s = AppSettings::default();
                    s.mcp_enabled = self.mcp_enabled;
                    s.default_download_dir = self.download_root.clone();
                    RpcResult::Settings(s)
                }
                DaemonCommand::AddDownload(_) => RpcResult::AddDownloadAck {
                    download_id: Some("dl-123".into()),
                    queued: true,
                    pending_add_id: None,
                },
                DaemonCommand::GetSnapshot => {
                    let mut s = AppSettings::default();
                    s.mcp_enabled = self.mcp_enabled;
                    RpcResult::Snapshot(DaemonSnapshot {
                        protocol_version: PROTOCOL_VERSION,
                        downloads: vec![sample_download("dl-123", DownloadStatus::Completed)],
                        settings: s,
                        global_speed_bps: 0,
                        active_count: 0,
                        queues: vec![],
                        schedules: vec![],
                    })
                }
                DaemonCommand::GetDownloadDetails { id } => {
                    let mut headers = BTreeMap::new();
                    headers.insert("Cookie".into(), "session=super-secret".into());
                    headers.insert("Authorization".into(), "Bearer top-secret".into());
                    headers.insert("Proxy-Authorization".into(), "Basic secret".into());
                    headers.insert("User-Agent".into(), "MagicDown/0.1".into());
                    RpcResult::DownloadDetails(DownloadDetails {
                        snapshot: sample_download(&id, DownloadStatus::Completed),
                        redacted_headers: headers,
                        user_agent: Some("MagicDown/0.1".into()),
                        referrer: None,
                        has_cookies: true,
                        retry_log: vec![],
                        etag: Some("\"abc\"".into()),
                        last_modified: None,
                        content_type: Some("application/zip".into()),
                        metadata_json: None,
                    })
                }
                DaemonCommand::ProbeUrl { url, .. } => RpcResult::ProbeUrlResult(UrlProbeResult {
                    final_url: url,
                    filename: "archive.zip".into(),
                    total_bytes: Some(1024),
                    supports_range: true,
                    content_type: Some("application/zip".into()),
                    etag: None,
                    last_modified: None,
                    suggested_category: DownloadCategory::Archives,
                }),
                _ => RpcResult::Ok,
            };
            Ok(RpcResponse {
                id: "mock".into(),
                result,
            })
        }
    }

    fn sample_download(id: &str, status: DownloadStatus) -> DownloadSnapshot {
        DownloadSnapshot {
            id: id.into(),
            url: "https://93.184.216.34/archive.zip".into(),
            filename: "archive.zip".into(),
            save_dir: PathBuf::from(r"C:\Downloads"),
            category: DownloadCategory::Archives,
            task_kind: DownloadTaskKind::Http,
            status,
            total_bytes: Some(1024),
            downloaded_bytes: 1024,
            allocating_bytes: None,
            speed_bps: 0,
            eta_secs: None,
            supports_range: true,
            connections: 8,
            connections_effective: 8,
            connections_clamped_by_host_cap: false,
            segments: vec![],
            error: None,
            expected_sha256: None,
            actual_sha256: None,
            queue_id: "main".into(),
            client_profile: None,
            note: None,
            created_at_ms: 1,
            updated_at_ms: 2,
        }
    }

    fn temp_root(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "magicdown-cli-mcp-test-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        dir
    }

    #[test]
    fn mcp_initialize_and_tools_list_work() {
        let root = temp_root("init");
        let mut transport = MockTransport::new(false, root);

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {}
        });
        let resp = handle_jsonrpc_message(&init, &mut transport).unwrap();
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(resp["result"]["serverInfo"]["name"], "magicdown-mcp");

        let notif = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized"
        });
        assert!(handle_jsonrpc_message(&notif, &mut transport).is_none());

        let list = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/list"
        });
        let list_resp = handle_jsonrpc_message(&list, &mut transport).unwrap();
        let tools = list_resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "magicdown_add_download",
                "magicdown_list_downloads",
                "magicdown_get_status",
                "magicdown_wait_download",
                "magicdown_probe_url",
            ]
        );
    }

    #[test]
    fn mcp_rejects_tool_calls_when_opt_in_disabled() {
        let root = temp_root("disabled");
        let mut transport = MockTransport::new(false, root);

        let call = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "magicdown_list_downloads",
                "arguments": {}
            }
        });
        let resp = handle_jsonrpc_message(&call, &mut transport).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("disabled"));
        // Must only have sent GetSettings, never GetSnapshot.
        assert_eq!(transport.recorded_commands.len(), 1);
        assert_eq!(transport.recorded_commands[0], DaemonCommand::GetSettings);
    }

    #[test]
    fn mcp_add_download_rejects_ssrf_and_path_traversal() {
        let root = temp_root("sec");
        let mut transport = MockTransport::new(true, root.clone());

        // Reject 127.0.0.1 SSRF
        let ssrf_call = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "magicdown_add_download",
                "arguments": {
                    "url": "http://127.0.0.1:8080/secret"
                }
            }
        });
        let resp = handle_jsonrpc_message(&ssrf_call, &mut transport).unwrap();
        assert_eq!(resp["result"]["isError"], true);
        assert!(
            resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("blocked target host")
        );

        // Reject path traversal save_dir
        let traversal_call = json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "magicdown_add_download",
                "arguments": {
                    "url": "https://93.184.216.34/file.zip",
                    "save_dir": "..\\..\\Windows\\System32"
                }
            }
        });
        let resp2 = handle_jsonrpc_message(&traversal_call, &mut transport).unwrap();
        assert_eq!(resp2["result"]["isError"], true);
        assert!(
            resp2["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("path traversal")
        );

        // Reject absolute path outside configured root
        let escape_call = json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "magicdown_add_download",
                "arguments": {
                    "url": "https://93.184.216.34/file.zip",
                    "save_dir": "C:\\Windows\\System32"
                }
            }
        });
        let resp3 = handle_jsonrpc_message(&escape_call, &mut transport).unwrap();
        assert_eq!(resp3["result"]["isError"], true);

        // Accept valid public IP + subfolder under root
        let ok_call = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "magicdown_add_download",
                "arguments": {
                    "url": "https://93.184.216.34/file.zip",
                    "save_dir": "sub"
                }
            }
        });
        let resp4 = handle_jsonrpc_message(&ok_call, &mut transport).unwrap();
        assert_eq!(resp4["result"]["isError"], false);
        assert!(
            resp4["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("dl-123")
        );

        // Case-insensitive valid Windows absolute subfolder under root must succeed
        let upper_sub = PathBuf::from(root.to_string_lossy().to_uppercase()).join("CaseSub");
        assert!(validate_mcp_save_dir(&upper_sub, &root).is_ok());

        // Escaping path must NOT be created on disk
        let outside_dir = root.parent().unwrap().join("mcp-outside-never-created");
        assert!(validate_mcp_save_dir(&outside_dir, &root).is_err());
        assert!(!outside_dir.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_get_status_never_exposes_sensitive_headers() {
        let root = temp_root("redact");
        let mut transport = MockTransport::new(true, root.clone());

        let call = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "magicdown_get_status",
                "arguments": { "id": "dl-123" }
            }
        });
        let resp = handle_jsonrpc_message(&call, &mut transport).unwrap();
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!text.contains("super-secret"));
        assert!(!text.contains("top-secret"));
        assert!(!text.contains("Basic secret"));
        assert!(text.contains("[REDACTED]"));
        assert!(text.contains("MagicDown/0.1"));

        // Case-insensitive valid Windows absolute subfolder under root must succeed
        let upper_sub = PathBuf::from(root.to_string_lossy().to_uppercase()).join("CaseSub");
        assert!(validate_mcp_save_dir(&upper_sub, &root).is_ok());

        // Escaping path must NOT be created on disk
        let outside_dir = root.parent().unwrap().join("mcp-outside-never-created");
        assert!(validate_mcp_save_dir(&outside_dir, &root).is_err());
        assert!(!outside_dir.exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn mcp_stdio_loop_handles_multiple_messages() {
        let root = temp_root("stdio");
        let mut transport = MockTransport::new(true, root.clone());
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"magicdown_probe_url\",\"arguments\":{\"url\":\"https://93.184.216.34/archive.zip\"}}}\n"
        );
        let mut reader = Cursor::new(input.as_bytes());
        let mut out = Vec::new();
        run_mcp_stdio(&mut reader, &mut out, &mut transport).unwrap();

        let output_str = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = output_str.lines().collect();
        assert_eq!(lines.len(), 2);
        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"]["isError"], false);
        assert!(
            r2["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("archive.zip")
        );

        // Case-insensitive valid Windows absolute subfolder under root must succeed
        let upper_sub = PathBuf::from(root.to_string_lossy().to_uppercase()).join("CaseSub");
        assert!(validate_mcp_save_dir(&upper_sub, &root).is_ok());

        // Escaping path must NOT be created on disk
        let outside_dir = root.parent().unwrap().join("mcp-outside-never-created");
        assert!(validate_mcp_save_dir(&outside_dir, &root).is_err());
        assert!(!outside_dir.exists());

        let _ = std::fs::remove_dir_all(&root);
    }
}

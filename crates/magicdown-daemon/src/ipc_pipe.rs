use crate::autostart;
use crate::ui_launcher::UiLauncher;
use magicdown_core::{AuthContext, DownloadAddPolicy, DownloadManager, MediaProbeCache};
use magicdown_protocol::{
    BridgeInfo, ClientKind, DaemonCommand, DaemonEvent, DaemonMessage, DownloadTaskKind,
    MAX_IPC_FRAME_BYTES, RpcRequest, RpcResponse, RpcResult, UpdateInfo,
};
use std::os::windows::io::AsRawHandle;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};
use tokio::sync::{RwLock, broadcast, watch};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::System::Pipes::GetNamedPipeClientProcessId;

/// Caller identity and trust policy for daemon RPC dispatch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientOrigin {
    Ui,
    Cli,
    Nmh,
    Mcp,
    WebBridge,
    Unknown,
}

impl ClientOrigin {
    pub fn is_untrusted(self) -> bool {
        !matches!(self, Self::Ui | Self::Cli)
    }

    pub fn is_mcp(self) -> bool {
        matches!(self, Self::Mcp)
    }

    pub fn can_get_bridge_info(self) -> bool {
        matches!(self, Self::Ui | Self::Cli | Self::Nmh)
    }
}

/// Shared daemon state passed to both Named Pipe IPC and HTTP/WS bridge handlers.
#[derive(Clone)]
pub struct DaemonContext {
    pub manager: Arc<DownloadManager>,
    pub ui_launcher: UiLauncher,
    pub bridge_info: BridgeInfo,
    pub ui_events_tx: broadcast::Sender<DaemonEvent>,
    pub media_probe_cache: MediaProbeCache,
    /// Last release metadata independently fetched and verified by the daemon itself.
    pub verified_update: Arc<RwLock<Option<UpdateInfo>>>,
    /// Mirrors `settings.clipboard_monitor_enabled` for the blocking listener thread.
    pub clipboard_enabled: Arc<AtomicBool>,
    /// Links captured while no UI was connected; replayed only on a UI `ClientHello`.
    pub pending_clipboard: Arc<std::sync::Mutex<crate::clipboard::PendingClipboard>>,
    /// Live switch for the aria2 JSON-RPC listener (None in tests that do not serve aria2).
    pub aria2_ctl: Option<crate::aria2_rpc::Aria2Ctl>,
}

/// Disables the aria2 endpoint before its credentials are cleared so a restart cannot re-mint.
pub(crate) async fn disable_aria2_for_clear(manager: &DownloadManager) -> Result<(), String> {
    let mut settings = manager.settings().await;
    settings.aria2_rpc_enabled = false;
    manager
        .update_settings(settings)
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Disables the endpoint and deletes the stored token in one auditable step.
pub(crate) async fn clear_aria2_credentials(manager: &DownloadManager) -> Result<(), String> {
    disable_aria2_for_clear(manager).await?;
    crate::aria2_rpc::clear_token(manager).await
}

/// Advertised aria2 port: the bound runtime port while listening, the configured port otherwise.
pub(crate) fn advertised_port(listening: bool, runtime_port: u16, configured_port: u16) -> u16 {
    if listening && runtime_port > 0 {
        runtime_port
    } else {
        configured_port
    }
}

/// Runs the hardened SID-scoped Windows Named Pipe server until `shutdown_rx` becomes true.
pub async fn run_pipe_server(
    pipe_name: String,
    ctx: DaemonContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let mut server = create_pipe_instance(&pipe_name, true)?;

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            res = server.connect() => {
                if let Err(e) = res {
                    tracing::warn!("named pipe accept error: {e}");
                    continue;
                }
                let connected = server;
                // Prepare next pipe instance immediately before handling the connected client.
                server = create_pipe_instance(&pipe_name, false)?;

                let c_ctx = ctx.clone();
                let c_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    handle_pipe_client(connected, c_ctx, c_shutdown).await;
                });
            }
        }
    }

    // Drop `server` here before caller releases the single-instance mutex.
    drop(server);
    Ok(())
}

fn create_pipe_instance(pipe_name: &str, first: bool) -> std::io::Result<NamedPipeServer> {
    let mut opts = ServerOptions::new();
    opts.first_pipe_instance(first)
        .reject_remote_clients(true)
        .in_buffer_size(64 * 1024)
        .out_buffer_size(64 * 1024);
    opts.create(pipe_name)
}

async fn recv_opt(
    rx: &mut Option<broadcast::Receiver<DaemonEvent>>,
) -> Result<DaemonEvent, broadcast::error::RecvError> {
    match rx.as_mut() {
        Some(r) => r.recv().await,
        None => std::future::pending().await,
    }
}

async fn handle_pipe_client(
    pipe: NamedPipeServer,
    ctx: DaemonContext,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut client_pid: u32 = 0;
    let raw_handle = pipe.as_raw_handle() as HANDLE;
    unsafe {
        let _ = GetNamedPipeClientProcessId(raw_handle, &mut client_pid);
    }
    let mut client_kind: Option<ClientKind> = None;
    let mut is_ui_client = false;

    let (read_half, mut write_half) = tokio::io::split(pipe);
    let mut reader = BufReader::new(read_half);
    // Only subscribe to event broadcasts once a client identifies as `ClientKind::Ui`.
    // Persistent request-response clients (NMH / CLI / MCP) never receive async broadcasts,
    // preventing 64 KiB pipe buffer deadlocks during active downloads.
    let mut mgr_events: Option<broadcast::Receiver<DaemonEvent>> = None;
    let mut ui_events: Option<broadcast::Receiver<DaemonEvent>> = None;
    let mut line_buf = Vec::with_capacity(4096);

    loop {
        line_buf.clear();
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            ev = recv_opt(&mut mgr_events), if mgr_events.is_some() => {
                match ev {
                    Ok(event) => {
                        if send_frame(&mut write_half, &DaemonMessage::Event(event)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let snap = ctx.manager.get_snapshot().await;
                        if send_frame(&mut write_half, &DaemonMessage::Event(DaemonEvent::Snapshot(snap))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            ev = recv_opt(&mut ui_events), if ui_events.is_some() => {
                if let Ok(event) = ev
                    && send_frame(&mut write_half, &DaemonMessage::Event(event)).await.is_err()
                {
                    break;
                }
            }
            read_res = read_bounded_line(&mut reader, &mut line_buf, MAX_IPC_FRAME_BYTES) => {
                match read_res {
                    Ok(0) => break, // EOF
                    Ok(_) => {
                        let req: RpcRequest = match serde_json::from_slice(&line_buf) {
                            Ok(r) => r,
                            Err(e) => {
                                let err = DaemonMessage::Response(RpcResponse {
                                    id: String::new(),
                                    result: RpcResult::Error {
                                        code: "bad_request".into(),
                                        message: format!("invalid JSON frame: {e}"),
                                    },
                                });
                                let _ = send_frame(&mut write_half, &err).await;
                                continue;
                            }
                        };

                        if let DaemonCommand::ClientHello { kind } = &req.command {
                            // Refuse role changes on an already-identified pipe (prevents NMH/MCP -> UI escalation).
                            if let Some(existing) = client_kind
                                && existing != *kind
                            {
                                let err = DaemonMessage::Response(RpcResponse {
                                    id: req.id,
                                    result: RpcResult::Error {
                                        code: "forbidden".into(),
                                        message: "client kind cannot be changed after initial ClientHello".into(),
                                    },
                                });
                                if send_frame(&mut write_half, &err).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            client_kind = Some(*kind);
                            if *kind == ClientKind::Ui {
                                is_ui_client = true;
                                // Subscribe before publishing the connected pid, then publish
                                // and drain under the same FIFO lock used by captures. A capture
                                // either queues before this drain, or sees the pid afterwards
                                // and is delivered directly (never lost, never out of order).
                                if mgr_events.is_none() {
                                    mgr_events = Some(ctx.manager.subscribe());
                                }
                                if ui_events.is_none() {
                                    ui_events = Some(ctx.ui_events_tx.subscribe());
                                }
                                ctx.ui_launcher.ui_client_connected();
                                match ctx.pending_clipboard.lock() {
                                    Ok(mut queue) => {
                                        if client_pid != 0 {
                                            ctx.ui_launcher.set_connected_ui_pid(client_pid);
                                        }
                                        let pending = queue.drain();
                                        for candidate in pending {
                                            if let Err(e) = ctx.ui_events_tx.send(
                                                DaemonEvent::ClipboardUrlDetected { candidate },
                                            ) {
                                                tracing::warn!(
                                                    "failed to replay a clipboard candidate: {e}"
                                                );
                                            }
                                        }
                                    }
                                    Err(_) => {
                                        if client_pid != 0 {
                                            ctx.ui_launcher.set_connected_ui_pid(client_pid);
                                        }
                                        tracing::warn!("clipboard pending queue lock poisoned");
                                    }
                                }
                            }
                        }

                        let origin = match client_kind {
                            Some(ClientKind::Ui) => ClientOrigin::Ui,
                            Some(ClientKind::Cli) => ClientOrigin::Cli,
                            Some(ClientKind::Nmh) => ClientOrigin::Nmh,
                            Some(ClientKind::Mcp) => ClientOrigin::Mcp,
                            None => ClientOrigin::Unknown,
                        };
                        let resp = dispatch_command_with_origin(&ctx, req, origin).await;
                        if send_frame(&mut write_half, &DaemonMessage::Response(resp)).await.is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::debug!("pipe read error: {e}");
                        break;
                    }
                }
            }
        }
    }

    if is_ui_client {
        // The last desktop UI going away ends its capture session: drop every pending add
        // so nothing is left stuck waiting for a dialog that no longer exists.
        if !ctx.ui_launcher.ui_client_disconnected() {
            ctx.ui_launcher.clear_pending_adds().await;
        }
        if client_pid != 0 {
            ctx.ui_launcher.clear_connected_ui_pid(client_pid);
        }
    }
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if total + take > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "IPC frame exceeded 1 MiB limit",
                ));
            }
            buf.extend_from_slice(&available[..pos]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        if total + len > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "IPC frame exceeded 1 MiB limit",
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

async fn send_frame<W: tokio::io::AsyncWrite + Unpin>(
    writer: &mut W,
    msg: &DaemonMessage,
) -> std::io::Result<()> {
    let mut data = serde_json::to_vec(msg).map_err(std::io::Error::other)?;
    data.push(b'\n');
    writer.write_all(&data).await?;
    writer.flush().await
}

/// Executes any `DaemonCommand` and returns a correlated `RpcResponse`.
/// Convenience wrapper mapping `untrusted_source` to `ClientOrigin::WebBridge` vs `ClientOrigin::Cli`.
pub async fn dispatch_command(
    ctx: &DaemonContext,
    req: RpcRequest,
    untrusted_source: bool,
) -> RpcResponse {
    let origin = if untrusted_source {
        ClientOrigin::WebBridge
    } else {
        ClientOrigin::Cli
    };
    dispatch_command_with_origin(ctx, req, origin).await
}

/// Executes any `DaemonCommand` under the explicit `ClientOrigin` trust policy.
pub async fn dispatch_command_with_origin(
    ctx: &DaemonContext,
    req: RpcRequest,
    origin: ClientOrigin,
) -> RpcResponse {
    let id = req.id;
    let untrusted_source = origin.is_untrusted();
    let result = match req.command {
        DaemonCommand::ClientHello { .. } => RpcResult::Ok,
        DaemonCommand::AddDownload(mut add_req) => {
            let settings = ctx.manager.settings().await;
            if origin.is_mcp() {
                if !settings.mcp_enabled {
                    RpcResult::Error {
                        code: "forbidden".into(),
                        message: "MCP server is disabled in settings".into(),
                    }
                } else {
                    // Defense-in-depth for MCP: never accept raw cookies/headers and never reach LAN/loopback.
                    add_req.headers.clear();
                    add_req.cookies = None;
                    add_req.referrer = None;
                    add_req.user_agent = None;
                    add_req.confirm_in_ui = false;
                    let policy = DownloadAddPolicy {
                        strip_save_dir: false,
                        enforce_under_root: true,
                        force_disallow_local_network: true,
                    };
                    match ctx.manager.add_download_with_policy(add_req, policy).await {
                        Ok(dl_id) => RpcResult::AddDownloadAck {
                            download_id: Some(dl_id),
                            queued: true,
                            pending_add_id: None,
                        },
                        Err(e) => RpcResult::Error {
                            code: "add_failed".into(),
                            message: e.to_string(),
                        },
                    }
                }
            } else {
                if untrusted_source {
                    // Never allow browser extension / unidentified sources to propose arbitrary save_dir.
                    add_req.save_dir = None;
                }
                // A browser HTTP handoff always asks first unless the capture dialog was disabled
                // in settings (even if an older extension omits `confirm_in_ui`); global
                // `confirm_in_ui` still forces confirmation for media handoffs too.
                // The extension's bulk picker is already an explicit user confirmation, so
                // `bulk_confirmed` skips pending_add capture and queues every selected item.
                let should_confirm = untrusted_source
                    && !add_req.bulk_confirmed
                    && (settings.confirm_in_ui
                        || (settings.capture_popup_enabled
                            && (add_req.confirm_in_ui
                                || matches!(add_req.task_kind, DownloadTaskKind::Http))));
                if should_confirm {
                    let pending_id = ctx.ui_launcher.store_pending_add(add_req).await;
                    ctx.ui_launcher
                        .show_or_launch_ui(Some(pending_id.clone()), &ctx.ui_events_tx);
                    RpcResult::AddDownloadAck {
                        download_id: None,
                        queued: false,
                        pending_add_id: Some(pending_id),
                    }
                } else {
                    match ctx.manager.add_download(add_req, untrusted_source).await {
                        Ok(dl_id) => RpcResult::AddDownloadAck {
                            download_id: Some(dl_id),
                            queued: true,
                            pending_add_id: None,
                        },
                        Err(e) => RpcResult::Error {
                            code: "add_failed".into(),
                            message: e.to_string(),
                        },
                    }
                }
            }
        }
        DaemonCommand::ProbeUrl {
            url,
            headers,
            cookies,
            referrer,
            user_agent,
        } => {
            let auth = if origin.is_mcp() {
                AuthContext::default()
            } else {
                AuthContext {
                    headers,
                    cookies,
                    referrer,
                    user_agent,
                }
            };
            let allow_local_override = if origin.is_mcp() { Some(false) } else { None };
            match ctx
                .manager
                .probe_url_with_policy(&url, &auth, None, allow_local_override)
                .await
            {
                Ok(r) => RpcResult::ProbeUrlResult(r),
                Err(e) => RpcResult::Error {
                    code: "probe_failed".into(),
                    message: e.to_string(),
                },
            }
        }
        DaemonCommand::ProbeMedia {
            url,
            headers,
            cookies,
            referrer,
            user_agent,
        } => {
            let allow_local = if origin.is_mcp() {
                false
            } else {
                ctx.manager.settings().await.allow_local_network_downloads
            };
            if let Err(e) = magicdown_core::probe::validate_url_target(&url, allow_local).await {
                RpcResult::Error {
                    code: "media_probe_failed".into(),
                    message: e.to_string(),
                }
            } else {
                let auth = AuthContext {
                    headers,
                    cookies,
                    referrer,
                    user_agent,
                };
                match ctx
                    .media_probe_cache
                    .probe_or_cached_with_policy(&url, &auth, allow_local)
                    .await
                {
                    Ok(res) => RpcResult::ProbeMediaResult(res),
                    Err(e) => RpcResult::Error {
                        code: "media_probe_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::GetMediaToolsStatus => {
            RpcResult::MediaToolsStatus(magicdown_core::inspect_media_tools())
        }
        DaemonCommand::InstallMediaTool { tool } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "media tool installation is only permitted from desktop UI".into(),
                }
            } else {
                let proxy = ctx.manager.settings().await.proxy;
                match magicdown_core::install_media_tool(tool, &proxy).await {
                    Ok(status) => RpcResult::MediaToolsStatus(status),
                    Err(e) => RpcResult::Error {
                        code: "tool_install_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::Pause { id: dl_id } => match ctx.manager.pause(&dl_id).await {
            Ok(()) => RpcResult::Ok,
            Err(e) => RpcResult::Error {
                code: "pause_failed".into(),
                message: e.to_string(),
            },
        },
        DaemonCommand::Resume { id: dl_id } => match ctx.manager.resume(&dl_id).await {
            Ok(()) => RpcResult::Ok,
            Err(e) => RpcResult::Error {
                code: "resume_failed".into(),
                message: e.to_string(),
            },
        },
        DaemonCommand::UpdateDownload(req) => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "editing downloads is only permitted from trusted local UI/CLI clients"
                        .into(),
                }
            } else {
                match ctx.manager.update_download(req).await {
                    Ok(()) => RpcResult::Ok,
                    Err(e) => RpcResult::Error {
                        code: "update_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::Cancel { id: dl_id } => match ctx.manager.cancel(&dl_id).await {
            Ok(()) => RpcResult::Ok,
            Err(e) => RpcResult::Error {
                code: "cancel_failed".into(),
                message: e.to_string(),
            },
        },
        DaemonCommand::Remove {
            id: dl_id,
            delete_file,
        } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "removing downloads is only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                match ctx.manager.remove(&dl_id, delete_file).await {
                    Ok(()) => RpcResult::Ok,
                    Err(e) => RpcResult::Error {
                        code: "remove_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::PauseAll => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "PauseAll is only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                ctx.manager.pause_all().await;
                RpcResult::Ok
            }
        }
        DaemonCommand::ResumeAll => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "ResumeAll is only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                ctx.manager.resume_all().await;
                RpcResult::Ok
            }
        }
        DaemonCommand::GetSnapshot => RpcResult::Snapshot(ctx.manager.get_snapshot().await),
        DaemonCommand::GetSettings => {
            if untrusted_source && !origin.is_mcp() {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "settings read is not permitted from browser bridge".into(),
                }
            } else {
                let mut settings = ctx.manager.settings().await;
                settings.proxy = settings.proxy.redacted();
                RpcResult::Settings(settings)
            }
        }
        DaemonCommand::GetDownloadDetails { id: dl_id } => {
            if untrusted_source && !origin.is_mcp() {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "download details are not permitted from browser bridge".into(),
                }
            } else {
                match ctx.manager.get_download_details(&dl_id).await {
                    Ok(details) => RpcResult::DownloadDetails(details),
                    Err(e) => RpcResult::Error {
                        code: "not_found".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::GetBridgeInfo => {
            if !origin.can_get_bridge_info() {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "GetBridgeInfo is only permitted for local UI, CLI, or NMH clients".into(),
                }
            } else {
                RpcResult::BridgeInfo(ctx.bridge_info.clone())
            }
        }
        DaemonCommand::GetPendingAdd { pending_add_id } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "GetPendingAdd is only permitted from desktop UI".into(),
                }
            } else {
                let settings = ctx.manager.settings().await;
                match ctx
                    .ui_launcher
                    .get_pending_add(&pending_add_id, &settings)
                    .await
                {
                    Some(payload) => RpcResult::PendingAdd(payload),
                    None => RpcResult::Error {
                        code: "not_found".into(),
                        message: "pending add not found or expired".into(),
                    },
                }
            }
        }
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
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "ConfirmPendingAdd is only permitted from desktop UI".into(),
                }
            } else if let Some(mut add_req) = ctx.ui_launcher.take_pending_add(&pending_add_id).await
            {
                // What the dialog shows is what gets downloaded: the edited address replaces
                // the pending one and is validated by `add_download` exactly like any other.
                if let Some(edited) = url {
                    add_req.url = edited.trim().to_string();
                }
                if filename_override.is_some() {
                    add_req.filename_hint = filename_override;
                }
                let explicit_save_dir = save_dir.is_some();
                if save_dir.is_some() {
                    add_req.save_dir = save_dir;
                }
                if category.is_some() {
                    add_req.category = category;
                }
                if connections.is_some() {
                    add_req.connections = connections;
                }
                if let Some(tk) = task_kind {
                    add_req.task_kind = tk;
                }
                if let Some(note) = note {
                    let trimmed = note.trim();
                    add_req.note = (!trimmed.is_empty()).then(|| trimmed.to_string());
                }
                if let Some(queue_id) = queue_id {
                    let trimmed = queue_id.trim();
                    if !trimmed.is_empty() {
                        add_req.queue_id = Some(trimmed.to_string());
                    }
                }
                add_req.start_immediately = start_immediately;
                add_req.confirm_in_ui = false;
                let retry = add_req.clone();
                // Untouched browser captures keep the same containment as browser/MCP adds;
                // a folder the user explicitly entered in the desktop dialog is trusted.
                let untrusted_source = !explicit_save_dir;
                match ctx.manager.add_download(add_req, untrusted_source).await {
                    Ok(dl_id) => RpcResult::AddDownloadAck {
                        download_id: Some(dl_id),
                        queued: start_immediately,
                        pending_add_id: None,
                    },
                    Err(e) => {
                        // A rejected edit must not consume the slot: the user can correct the
                        // field and retry from the still-open dialog (or cancel it explicitly).
                        ctx.ui_launcher
                            .restore_pending_add(&pending_add_id, retry)
                            .await;
                        RpcResult::Error {
                            code: "add_failed".into(),
                            message: e.to_string(),
                        }
                    }
                }
            } else {
                RpcResult::Error {
                    code: "not_found".into(),
                    message: "pending add not found".into(),
                }
            }
        }
        DaemonCommand::DiscardPendingAdd { pending_add_id } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "DiscardPendingAdd is only permitted from desktop UI".into(),
                }
            } else {
                ctx.ui_launcher.discard_pending_add(&pending_add_id).await;
                RpcResult::Ok
            }
        }
        DaemonCommand::UpdateSettings(new_settings) => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "settings cannot be modified from browser bridge".into(),
                }
            } else {
                let clipboard_enabled = new_settings.clipboard_monitor_enabled;
                let _ = autostart::set_autostart(new_settings.autostart_with_windows);
                let aria2_enabled = new_settings.aria2_rpc_enabled;
                let aria2_port = new_settings.aria2_rpc_port;
                // Never open an unauthenticated loopback write surface: enabling mints a token.
                let token_result = if aria2_enabled {
                    crate::aria2_rpc::ensure_token(&ctx.manager).await.map(|_| ())
                } else {
                    Ok(())
                };
                match token_result {
                    Err(e) => RpcResult::Error {
                        code: "settings_failed".into(),
                        message: e,
                    },
                    Ok(()) => match ctx.manager.update_settings(new_settings).await {
                        Ok(_) => {
                            ctx.clipboard_enabled
                                .store(clipboard_enabled, Ordering::Relaxed);
                            if let Some(ctl) = &ctx.aria2_ctl {
                                if aria2_enabled {
                                    ctl.set_token(
                                        crate::aria2_rpc::load_token(&ctx.manager).await,
                                    );
                                }
                                ctl.apply_settings(aria2_enabled, aria2_port);
                            }
                            RpcResult::Ok
                        }
                        Err(e) => RpcResult::Error {
                            code: "settings_failed".into(),
                            message: e.to_string(),
                        },
                    },
                }
            }
        }
        DaemonCommand::SetAria2RpcToken { token, clear } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "aria2 RPC credentials cannot be modified from browser bridge".into(),
                }
            } else {
                if clear {
                    // Clearing credentials must also disable the endpoint, otherwise the next
                    // daemon start would auto-mint a token and silently reopen it.
                    match clear_aria2_credentials(&ctx.manager).await {
                        Ok(()) => {
                            if let Some(ctl) = &ctx.aria2_ctl {
                                ctl.set_token(None);
                                ctl.apply_settings(
                                    false,
                                    ctx.manager.settings().await.aria2_rpc_port,
                                );
                            }
                            RpcResult::Ok
                        }
                        Err(e) => RpcResult::Error {
                            code: "settings_failed".into(),
                            message: e,
                        },
                    }
                } else if token.trim().is_empty() {
                    // Empty field means "keep the stored token"; clearing is explicit.
                    RpcResult::Ok
                } else {
                    match crate::aria2_rpc::save_token(&ctx.manager, token.trim()).await {
                        Ok(()) => {
                            if let Some(ctl) = &ctx.aria2_ctl {
                                ctl.set_token(crate::aria2_rpc::load_token(&ctx.manager).await);
                            }
                            RpcResult::Ok
                        }
                        Err(e) => RpcResult::Error {
                            code: "settings_failed".into(),
                            message: e,
                        },
                    }
                }
            }
        }
        DaemonCommand::GetAria2Status => {
            if matches!(origin, ClientOrigin::Ui | ClientOrigin::Cli) {
                let settings = ctx.manager.settings().await;
                let token = crate::aria2_rpc::load_token(&ctx.manager).await;
                let runtime = ctx
                    .aria2_ctl
                    .as_ref()
                    .map(|c| c.status())
                    .unwrap_or_default();
                let port = advertised_port(
                    runtime.listening,
                    runtime.port,
                    settings.aria2_rpc_port,
                );
                RpcResult::Aria2Status {
                    enabled: settings.aria2_rpc_enabled,
                    port,
                    endpoint: crate::aria2_rpc::endpoint(port),
                    token_configured: token.is_some(),
                    listening: runtime.listening,
                    error: runtime.error,
                    token,
                }
            } else {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "aria2 RPC status is only permitted for local UI or CLI clients".into(),
                }
            }
        }
        DaemonCommand::SetProxyAuth { username, password } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "proxy credentials cannot be modified from browser bridge".into(),
                }
            } else {
                match ctx.manager.set_proxy_auth(username, password).await {
                    Ok(_) => RpcResult::Ok,
                    Err(e) => RpcResult::Error {
                        code: "settings_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::SetSiteCredential {
            host,
            username,
            password,
        } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "site credentials cannot be modified from browser bridge".into(),
                }
            } else {
                match ctx.manager.set_site_credential(host, username, password).await {
                    Ok(()) => RpcResult::Ok,
                    Err(e) => RpcResult::Error {
                        code: "settings_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::ShowUi { pending_add_id } => {
            ctx.ui_launcher
                .show_or_launch_ui(pending_add_id, &ctx.ui_events_tx);
            RpcResult::Ok
        }
        DaemonCommand::RepairNativeMessaging => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "native messaging repair is only permitted from desktop UI".into(),
                }
            } else {
                match magicdown_core::register_native_messaging_hosts(None) {
                    Ok(report) => RpcResult::NativeMessagingRepaired {
                        manifest_dir: report.manifest_dir,
                        browsers: report.browsers,
                    },
                    Err(e) => RpcResult::Error {
                        code: "nmh_repair_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::GetQueues => RpcResult::Queues {
            queues: ctx.manager.get_queues().await,
        },
        DaemonCommand::UpsertQueue(queue) => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "queues cannot be modified from browser bridge".into(),
                }
            } else {
                match ctx.manager.upsert_queue(queue).await {
                    Ok(queues) => RpcResult::Queues { queues },
                    Err(e) => RpcResult::Error {
                        code: "queue_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::DeleteQueue { id } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "queues cannot be deleted from browser bridge".into(),
                }
            } else {
                match ctx.manager.delete_queue(&id).await {
                    Ok(queues) => RpcResult::Queues { queues },
                    Err(e) => RpcResult::Error {
                        code: "queue_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::StartQueue { id } => {
            match ctx.manager.start_queue(&id).await {
                Ok(_) => RpcResult::Ok,
                Err(e) => RpcResult::Error {
                    code: "queue_failed".into(),
                    message: e.to_string(),
                },
            }
        }
        DaemonCommand::StopQueue { id } => {
            match ctx.manager.stop_queue(&id).await {
                Ok(_) => RpcResult::Ok,
                Err(e) => RpcResult::Error {
                    code: "queue_failed".into(),
                    message: e.to_string(),
                },
            }
        }
        DaemonCommand::GetSchedules => RpcResult::Schedules {
            schedules: ctx.manager.get_schedules().await,
        },
        DaemonCommand::UpsertSchedule(rule) => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "schedules cannot be modified from browser bridge".into(),
                }
            } else {
                match ctx.manager.upsert_schedule(rule).await {
                    Ok(schedules) => RpcResult::Schedules { schedules },
                    Err(e) => RpcResult::Error {
                        code: "schedule_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::DeleteSchedule { id } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "schedules cannot be deleted from browser bridge".into(),
                }
            } else {
                match ctx.manager.delete_schedule(&id).await {
                    Ok(schedules) => RpcResult::Schedules { schedules },
                    Err(e) => RpcResult::Error {
                        code: "schedule_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::ExpandBatchUrls { pattern } => {
            match magicdown_core::expand_batch_pattern(&pattern) {
                Ok(urls) => RpcResult::BatchExpanded { urls },
                Err(e) => RpcResult::Error {
                    code: "batch_pattern_failed".into(),
                    message: e.to_string(),
                },
            }
        }
        DaemonCommand::AddBatchDownloads(batch_req) => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "batch downloads are only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                let (download_ids, failed) = ctx
                    .manager
                    .add_batch_downloads(batch_req, untrusted_source)
                    .await;
                RpcResult::BatchAdded {
                    download_ids,
                    failed,
                }
            }
        }
        DaemonCommand::ImportDownloads {
            format,
            content,
            save_dir,
            queue_id,
            start_immediately,
        } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "import is only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                match ctx
                    .manager
                    .import_downloads(
                        format,
                        &content,
                        save_dir,
                        queue_id,
                        start_immediately,
                        untrusted_source,
                    )
                    .await
                {
                    Ok((download_ids, failed)) => RpcResult::BatchAdded {
                        download_ids,
                        failed,
                    },
                    Err(e) => RpcResult::Error {
                        code: "import_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::ExportDownloads { format, ids } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "exporting download history is only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                match ctx.manager.export_downloads(format, ids.as_deref()).await {
                    Ok((content, count)) => RpcResult::ExportedDownloads {
                        format,
                        content,
                        count,
                    },
                    Err(e) => RpcResult::Error {
                        code: "export_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::ScanSite(grab_req) => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "site grabber is only permitted from trusted local UI/CLI clients".into(),
                }
            } else {
                match ctx.manager.scan_site(&grab_req).await {
                    Ok(res) => RpcResult::SiteGrabResult(res),
                    Err(e) => RpcResult::Error {
                        code: "site_grab_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::ConfirmPostQueueAction { action } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "post-queue action cannot be confirmed from browser bridge".into(),
                }
            } else {
                match ctx.manager.confirm_post_queue_action(action).await {
                    Ok(()) => RpcResult::Ok,
                    Err(e) => RpcResult::Error {
                        code: "post_action_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::CancelPostQueueAction => {
            ctx.manager.cancel_post_queue_action().await;
            RpcResult::Ok
        }
        DaemonCommand::CheckClipboardText { text } => {
            let candidate = ctx.manager.check_clipboard_text(&text).await;
            RpcResult::ClipboardMatch { candidate }
        }
        DaemonCommand::CheckForUpdates { include_skipped } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "update checks are only permitted from local desktop/CLI clients"
                        .into(),
                }
            } else {
                let settings = ctx.manager.settings().await;
                let skipped = if include_skipped {
                    None
                } else {
                    settings.skipped_update_version.as_deref()
                };
                match magicdown_core::check_for_updates(
                    env!("CARGO_PKG_VERSION"),
                    &settings.proxy,
                    settings.allow_local_network_downloads,
                    skipped,
                    None,
                )
                .await
                {
                    Ok(info) => {
                        if info.update_available {
                            *ctx.verified_update.write().await = Some(info.clone());
                        }
                        RpcResult::UpdateCheck(info)
                    }
                    Err(e) => RpcResult::Error {
                        code: "update_check_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::SkipUpdateVersion { version } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "update settings cannot be modified from browser bridge".into(),
                }
            } else {
                let mut settings = ctx.manager.settings().await;
                settings.skipped_update_version = version
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty());
                match ctx.manager.update_settings(settings).await {
                    Ok(_) => RpcResult::Ok,
                    Err(e) => RpcResult::Error {
                        code: "settings_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::DownloadAndInstallUpdate { info } => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "installing updates is only permitted from desktop UI".into(),
                }
            } else {
                // Only install the release metadata independently verified by the daemon itself.
                let verified = {
                    let guard = ctx.verified_update.read().await;
                    guard
                        .as_ref()
                        .filter(|v| v.update_available && v.latest_version == info.latest_version)
                        .cloned()
                };
                let Some(verified_info) = verified else {
                    return RpcResponse {
                        id,
                        result: RpcResult::Error {
                            code: "unverified_update".into(),
                            message: "update metadata was not verified by daemon; run CheckForUpdates first".into(),
                        },
                    };
                };

                let settings = ctx.manager.settings().await;
                let updates_dir = magicdown_core::default_updates_dir();
                match magicdown_core::download_and_verify_update(
                    &verified_info,
                    &updates_dir,
                    &settings.proxy,
                    settings.allow_local_network_downloads,
                )
                .await
                {
                    Ok((installer_path, sha256)) => {
                        match magicdown_core::launch_silent_installer(&installer_path) {
                            Ok(()) => {
                                let mgr = Arc::clone(&ctx.manager);
                                tokio::spawn(async move {
                                    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
                                    mgr.request_exit();
                                });
                                RpcResult::UpdateInstallStarted(
                                    magicdown_protocol::UpdateInstallResult {
                                        version: verified_info.latest_version,
                                        installer_path,
                                        sha256,
                                        launched: true,
                                    },
                                )
                            }
                            Err(e) => RpcResult::Error {
                                code: "update_launch_failed".into(),
                                message: e.to_string(),
                            },
                        }
                    }
                    Err(e) => RpcResult::Error {
                        code: "update_download_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
        }
        DaemonCommand::ShutdownDaemon => {
            if untrusted_source {
                RpcResult::Error {
                    code: "forbidden".into(),
                    message: "daemon shutdown is only permitted from local clients".into(),
                }
            } else {
                let mgr = Arc::clone(&ctx.manager);
                tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    mgr.request_exit();
                });
                RpcResult::Ok
            }
        }
    };

    RpcResponse { id, result }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn clearing_token_disables_endpoint_so_restart_cannot_reopen_it() {
        let dir = std::env::temp_dir().join(format!("magicdown-clear-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        crate::aria2_rpc::save_token(&manager, "tok").await.unwrap();
        let mut settings = manager.settings().await;
        settings.aria2_rpc_enabled = true;
        manager.update_settings(settings).await.unwrap();

        clear_aria2_credentials(&manager).await.unwrap();
        assert!(!manager.settings().await.aria2_rpc_enabled);
        assert!(
            crate::aria2_rpc::load_token(&manager).await.is_none(),
            "clear must delete the stored token"
        );

        // A restart must not auto-mint/reopen: the persisted flag is off.
        manager.shutdown().await;
        let reopened = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        assert!(!reopened.settings().await.aria2_rpc_enabled);
        assert!(crate::aria2_rpc::load_token(&reopened).await.is_none());
        reopened.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn advertised_port_uses_bound_port_while_listening() {
        // Failed rebind: old listener stays on 6800 while settings ask for 6801.
        assert_eq!(advertised_port(true, 6800, 6801), 6800);
        assert_eq!(advertised_port(true, 6800, 6800), 6800);
        // Not listening: show the configured target so the next enable uses it.
        assert_eq!(advertised_port(false, 0, 6801), 6801);
        assert_eq!(advertised_port(false, 6800, 6801), 6801);
    }
}

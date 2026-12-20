#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod aria2_rpc;
mod autostart;
mod clipboard;
mod ipc_pipe;
mod notify;
mod single_instance;
mod tray;
mod ui_launcher;
mod ws_bridge;

use crate::ipc_pipe::DaemonContext;
use crate::notify::ToastClick;
use crate::single_instance::{
    acquire_daemon_singleton, forward_show_ui_to_running_daemon,
    forward_shutdown_to_running_daemon, pipe_name_for_current_user, trim_working_set,
};
use crate::tray::{TrayAction, TrayState, TrayUpdater, spawn_tray_thread};
use crate::ui_launcher::UiLauncher;
use crate::ws_bridge::{
    bind_loopback_listener, load_or_generate_bridge_token, run_ws_bridge, write_bridge_json_atomic,
};
use magicdown_core::{
    DownloadManager, StatusNotifyHook, TerminalNotification, default_app_data_dir, default_db_path,
};
use magicdown_protocol::{
    BridgeInfo, ClipboardUrlCandidate, DaemonEvent, LocaleMode, UpdateInfo,
};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use tokio::sync::{RwLock, broadcast, mpsc, watch};

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();

    // Installer / maintenance CLI flags (execute before acquiring singleton mutex).
    if args.iter().any(|a| a == "--register-nmh") {
        if let Err(e) = magicdown_core::register_native_messaging_hosts(None) {
            tracing::error!("failed to register Native Messaging hosts: {e}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--unregister-nmh") {
        if let Err(e) = magicdown_core::unregister_native_messaging_hosts() {
            tracing::error!("failed to unregister Native Messaging hosts: {e}");
            std::process::exit(1);
        }
        return;
    }
    if args.iter().any(|a| a == "--quit") {
        let _ = forward_shutdown_to_running_daemon();
        return;
    }

    let minimized = args.iter().any(|a| a == "--minimized");

    // 1. Enforce session-scoped single instance (`Local\MagicDownDaemonSingleton`).
    let _singleton_guard = match acquire_daemon_singleton() {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            if !minimized {
                let _ = forward_show_ui_to_running_daemon();
            }
            return;
        }
        Err(e) => {
            tracing::error!("failed to acquire daemon mutex: {e}");
            return;
        }
    };

    // 2. Slim 2-worker Tokio runtime (disk I/O is offloaded to blocking pool in magicdown-core).
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("magicdown-daemon")
        .enable_all()
        .build()
        .expect("build tokio runtime");

    rt.block_on(async move {
        let app_data = default_app_data_dir();
        let db_path = default_db_path();

        // DownloadManager already purges its own MediaProbeCache inside check_idle_cleanup;
        // share that exact MediaProbeCache instance with DaemonContext (no duplicate cache).
        let idle_hook = Arc::new(move || {
            trim_working_set();
        });

        let manager = match DownloadManager::new(db_path, Some(idle_hook)).await {
            Ok(m) => m,
            Err(e) => {
                tracing::error!("failed to initialize DownloadManager: {e}");
                return;
            }
        };
        let media_probe_cache = manager.media_probe_cache().clone();

        // Sync initial autostart state from Windows Registry into Settings
        let mut settings = manager.settings().await;
        let reg_autostart = autostart::is_autostart_enabled();
        if settings.autostart_with_windows != reg_autostart {
            settings.autostart_with_windows = reg_autostart;
            let _ = manager.update_settings(settings.clone()).await;
        }

        // Bind loopback HTTP/WS bridge (41920..=41930) & atomically persist bridge.json
        let (listener, port) = match bind_loopback_listener().await {
            Ok(v) => v,
            Err(e) => {
                tracing::error!("failed to bind loopback bridge: {e}");
                return;
            }
        };
        let bridge_info = BridgeInfo {
            port,
            token: load_or_generate_bridge_token(&app_data),
            pid: std::process::id(),
        };
        if let Err(e) = write_bridge_json_atomic(&app_data, &bridge_info) {
            tracing::error!("failed to write bridge.json: {e}");
            return;
        }

        let (ui_events_tx, _) = broadcast::channel::<DaemonEvent>(64);
        let ui_launcher = UiLauncher::new();
        let verified_update = Arc::new(RwLock::new(None::<UpdateInfo>));
        let clipboard_enabled = Arc::new(AtomicBool::new(settings.clipboard_monitor_enabled));
        let pending_clipboard: Arc<std::sync::Mutex<clipboard::PendingClipboard>> =
            Arc::new(std::sync::Mutex::new(clipboard::PendingClipboard::default()));
        let (shutdown_tx, shutdown_rx) = watch::channel(false);

        // aria2-compatible JSON-RPC listener (loopback only, opt-in, never fatal on bind failure).
        let aria2_token = if settings.aria2_rpc_enabled {
            match aria2_rpc::ensure_token(&manager).await {
                Ok((token, _)) => Some(token),
                Err(e) => {
                    tracing::warn!("aria2 RPC token could not be created: {e}");
                    None
                }
            }
        } else {
            aria2_rpc::load_token(&manager).await
        };
        let (aria2_ctl, aria2_handle) = aria2_rpc::spawn(
            Arc::clone(&manager),
            settings.aria2_rpc_enabled,
            settings.aria2_rpc_port,
            aria2_token,
            shutdown_rx.clone(),
        );
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: ui_launcher.clone(),
            bridge_info: bridge_info.clone(),
            ui_events_tx: ui_events_tx.clone(),
            media_probe_cache,
            verified_update: Arc::clone(&verified_update),
            clipboard_enabled: Arc::clone(&clipboard_enabled),
            pending_clipboard: Arc::clone(&pending_clipboard),
            aria2_ctl: Some(aria2_ctl),
        };

        // Background notifications + clipboard capture keep working while the UI is closed.
        let (toast_click_tx, mut toast_click_rx) = mpsc::unbounded_channel::<ToastClick>();
        let (clip_tx, mut clip_rx) = mpsc::unbounded_channel::<String>();
        let clipboard_listener =
            clipboard::spawn_listener(clip_tx, Arc::clone(&clipboard_enabled));
        manager.set_status_notify_hook(background_notify_hook(
            ui_launcher.clone(),
            toast_click_tx.clone(),
        ));
        // Start Named Pipe server (SID-scoped)
        let pipe_name = pipe_name_for_current_user();
        let pipe_ctx = ctx.clone();
        let pipe_shutdown = shutdown_rx.clone();
        let pipe_handle = tokio::spawn(async move {
            if let Err(e) = ipc_pipe::run_pipe_server(pipe_name, pipe_ctx, pipe_shutdown).await {
                tracing::error!("named pipe server exited: {e}");
            }
        });

        // Start loopback HTTP/WS bridge
        let ws_ctx = ctx.clone();
        let ws_shutdown = shutdown_rx.clone();
        let ws_handle = tokio::spawn(async move {
            if let Err(e) = run_ws_bridge(listener, ws_ctx, ws_shutdown).await {
                tracing::error!("ws bridge exited: {e}");
            }
        });

        // Start Win32 System Tray + WM_ENDSESSION pump
        let (tray_tx, mut tray_rx) = mpsc::unbounded_channel::<TrayAction>();
        let initial_tray = tray_state_of(&manager.get_snapshot().await);
        let tray_updater = spawn_tray_thread(initial_tray, tray_tx)
            .ok()
            .map(|(_thread, updater)| updater);
        let tray_handle = tray_updater.clone().map(|updater| {
            let mgr = Arc::clone(&manager);
            let shutdown = shutdown_rx.clone();
            tokio::spawn(async move { run_tray_state_sync(mgr, updater, shutdown).await })
        });

        // Start periodic 24h auto-update check (delayed 60s so boot stays instant & 0-network)
        let upd_mgr = Arc::clone(&manager);
        let upd_tx = ui_events_tx.clone();
        let upd_cache = Arc::clone(&verified_update);
        let upd_shutdown = shutdown_rx.clone();
        let upd_handle = tokio::spawn(async move {
            run_periodic_update_checker(upd_mgr, upd_tx, upd_cache, upd_shutdown).await;
        });

        let mut exit_rx = manager.subscribe_exit();

        // If launched without `--minimized`, immediately open the UI
        if !minimized {
            ui_launcher.show_or_launch_ui(None, &ui_events_tx);
        }

        // Trim initial idle pages once startup finishes
        trim_working_set();

        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    break;
                }
                res = exit_rx.changed() => {
                    if res.is_ok() && *exit_rx.borrow() {
                        break;
                    }
                }
                action = tray_rx.recv() => {
                    match action {
                        Some(TrayAction::OpenUi) => {
                            ui_launcher.show_or_launch_ui(None, &ui_events_tx);
                        }
                        Some(TrayAction::OpenSettings) => {
                            ui_launcher.show_settings(&ui_events_tx);
                        }
                        Some(TrayAction::PauseAll) => {
                            manager.pause_all().await;
                        }
                        Some(TrayAction::ResumeAll) => {
                            manager.resume_all().await;
                        }
                        Some(TrayAction::ToggleAutostart(enabled)) => {
                            let _ = autostart::set_autostart(enabled);
                            let mut s = manager.settings().await;
                            s.autostart_with_windows = enabled;
                            let _ = manager.update_settings(s).await;
                            if let Some(updater) = &tray_updater {
                                updater.update(tray_state_of(&manager.get_snapshot().await));
                            }
                        }
                        Some(TrayAction::Quit) | Some(TrayAction::WindowsSessionEnding) | None => {
                            break;
                        }
                    }
                }
                // A captured clipboard link is validated syntactically (no network I/O) and
                // forwarded to the UI, or surfaced as a balloon while the window is closed.
                Some(text) = clip_rx.recv() => {
                    let settings = manager.settings().await;
                    if !settings.clipboard_monitor_enabled {
                        continue;
                    }
                    let Some(candidate) = manager.check_clipboard_text(&text).await else {
                        continue;
                    };
                    let queued = deliver_or_queue_clipboard(
                        candidate.clone(),
                        &pending_clipboard,
                        &ui_launcher,
                        &ui_events_tx,
                    );
                    if queued {
                        if settings.toast_notifications_enabled {
                            show_clipboard_toast(&candidate, settings.locale, &toast_click_tx);
                        }
                        if settings.sound_notifications_enabled {
                            notify::play_notification_sound(
                                notify::NotificationKind::Info,
                                settings.notification_sound.as_deref(),
                            );
                        }
                    }
                }
                Some(click) = toast_click_rx.recv() => {
                    handle_toast_click(click, &pending_clipboard, &ui_launcher, &ui_events_tx);
                }
            }
        }

        clipboard_listener.shutdown();
        notify::shutdown_notifications();

        // Clean shutdown order: close Named Pipe & WS bridge FIRST, flush DB WAL, THEN release mutex.
        let _ = shutdown_tx.send(true);
        let _ = pipe_handle.await;
        let _ = ws_handle.await;
        let _ = aria2_handle.await;
        let _ = upd_handle.await;
        if let Some(handle) = tray_handle {
            let _ = handle.await;
        }
        manager.shutdown().await;
    });
    // `_singleton_guard` drops here AFTER Named Pipe is closed.
}

/// Forward a captured candidate to a connected UI, or queue it while the window is closed.
///
/// The UI-pid check and the FIFO push happen under the same lock that the UI `ClientHello`
/// drain uses. That closes the race where a hello drains an empty queue just before a capture
/// stores: either the capture queues first and the hello drains it, or the hello connects
/// first and the capture delivers directly.
fn deliver_or_queue_clipboard(
    candidate: ClipboardUrlCandidate,
    pending: &Arc<std::sync::Mutex<clipboard::PendingClipboard>>,
    launcher: &UiLauncher,
    ui_events_tx: &broadcast::Sender<DaemonEvent>,
) -> bool {
    match pending.lock() {
        Ok(mut queue) => {
            if launcher.connected_ui_pid() != 0 {
                send_clipboard_event(ui_events_tx, candidate);
                false
            } else {
                queue.push(candidate);
                true
            }
        }
        Err(_) => {
            // Poisoned lock: still deliver to a connected UI rather than panicking. A closed
            // UI loses the item, which is preferable to crashing the daemon.
            if launcher.connected_ui_pid() != 0 {
                send_clipboard_event(ui_events_tx, candidate);
            }
            false
        }
    }
}

/// Broadcast a clipboard candidate and leave a trace if the UI receiver disappeared.
fn send_clipboard_event(
    ui_events_tx: &broadcast::Sender<DaemonEvent>,
    candidate: ClipboardUrlCandidate,
) {
    if let Err(e) = ui_events_tx.send(DaemonEvent::ClipboardUrlDetected { candidate }) {
        tracing::warn!("clipboard candidate could not be delivered to a connected UI: {e}");
    }
}

/// Handles a click on a background balloon.
fn handle_toast_click(
    click: ToastClick,
    pending: &Arc<std::sync::Mutex<clipboard::PendingClipboard>>,
    launcher: &UiLauncher,
    ui_events_tx: &broadcast::Sender<DaemonEvent>,
) {
    match click {
        ToastClick::OpenUi => launcher.show_or_launch_ui(None, ui_events_tx),
        ToastClick::Clipboard(candidate) => {
            let queued =
                deliver_or_queue_clipboard(candidate.clone(), pending, launcher, ui_events_tx);
            if queued {
                // The UI renders the last delivered candidate, so a clicked link is replayed
                // after the rest of the queue instead of being overwritten by a newer copy.
                if let Ok(mut queue) = pending.lock() {
                    queue.focus(&candidate);
                }
                launcher.show_or_launch_ui(None, ui_events_tx);
            }
        }
    }
}

/// Background notifications are only raised when no UI is connected and either channel is on.
/// A connected UI owns the surface (floating popup when enabled, in-app toast otherwise), so the
/// daemon must never add a second balloon for the same event.
fn background_notification_allowed(
    ui_connected: bool,
    toast_enabled: bool,
    sound_enabled: bool,
) -> bool {
    !ui_connected && (toast_enabled || sound_enabled)
}

/// Builds the terminal-download hook used for background notifications.
///
/// The desktop UI already raises a toast while it is connected, so this hook is a no-op in
/// that case; otherwise it raises a Windows balloon (and optional chime) whose click opens
/// the UI. The hook only enqueues work and never blocks the download engine.
fn background_notify_hook(
    launcher: UiLauncher,
    click_tx: mpsc::UnboundedSender<ToastClick>,
) -> StatusNotifyHook {
    Arc::new(move |n: TerminalNotification| {
        if !background_notification_allowed(
            launcher.is_ui_connected(),
            n.toast_enabled,
            n.sound_enabled,
        ) {
            return;
        }
        let vietnamese = ui_is_vietnamese(n.locale);
        let kind = if n.failed {
            notify::NotificationKind::Failed
        } else {
            notify::NotificationKind::Completed
        };
        if n.toast_enabled {
            let title = match (n.failed, vietnamese) {
                (true, true) => "Tải thất bại",
                (true, false) => "Download failed",
                (false, true) => "Tải hoàn tất",
                (false, false) => "Download complete",
            };
            let mut body = n.filename.clone();
            if let Some(err) = n.error.as_deref().filter(|e| !e.trim().is_empty()) {
                body.push_str(": ");
                body.push_str(err.trim());
            }
            notify::show_windows_toast(
                title,
                &body,
                n.failed,
                Some((click_tx.clone(), ToastClick::OpenUi)),
            );
        }
        if n.sound_enabled {
            notify::play_notification_sound(kind, n.custom_sound.as_deref());
        }
    })
}

/// Raises the "link captured" balloon while no UI window is connected.
fn show_clipboard_toast(
    candidate: &ClipboardUrlCandidate,
    locale: LocaleMode,
    click_tx: &mpsc::UnboundedSender<ToastClick>,
) {
    let title = if ui_is_vietnamese(locale) {
        "Đã bắt link tải xuống"
    } else {
        "Downloadable link captured"
    };
    notify::show_windows_toast(
        title,
        &candidate.filename,
        false,
        Some((click_tx.clone(), ToastClick::Clipboard(candidate.clone()))),
    );
}

/// Tray language and activity derived from one daemon snapshot.
fn tray_state_of(snapshot: &magicdown_protocol::DaemonSnapshot) -> TrayState {
    TrayState {
        vietnamese: ui_is_vietnamese(snapshot.settings.locale),
        active_downloads: snapshot.active_count,
        autostart: snapshot.settings.autostart_with_windows,
    }
}

/// Keeps the tray tooltip ("Idle" / "N downloading") and menu language in step with the daemon:
/// recomputed only when a status or the settings change, never on progress ticks.
async fn run_tray_state_sync(
    manager: Arc<DownloadManager>,
    tray: TrayUpdater,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut events = manager.subscribe();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    return;
                }
            }
            event = events.recv() => match event {
                Ok(DaemonEvent::StatusChanged { .. })
                | Ok(DaemonEvent::SettingsUpdated(_))
                | Ok(DaemonEvent::Snapshot(_))
                | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    tray.update(tray_state_of(&manager.get_snapshot().await));
                }
                Ok(_) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
            },
        }
    }
}

/// Mirrors the UI locale resolution so background notifications match the app language.
fn ui_is_vietnamese(locale: LocaleMode) -> bool {
    match locale {
        LocaleMode::Vi => true,
        LocaleMode::En => false,
        LocaleMode::System => {
            #[cfg(windows)]
            unsafe {
                (windows_sys::Win32::Globalization::GetUserDefaultUILanguage() & 0x03ff) == 0x2a
            }
            #[cfg(not(windows))]
            false
        }
    }
}

async fn run_periodic_update_checker(
    manager: Arc<DownloadManager>,
    ui_events_tx: broadcast::Sender<DaemonEvent>,
    verified_update: Arc<RwLock<Option<UpdateInfo>>>,
    mut shutdown: watch::Receiver<bool>,
) {
    // Wait 60s after boot so startup stays instant and offline-friendly.
    tokio::select! {
        _ = shutdown.changed() => {
            if *shutdown.borrow() {
                return;
            }
        }
        _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
    }

    let mut interval = tokio::time::interval(std::time::Duration::from_secs(24 * 60 * 60));
    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    break;
                }
            }
            _ = interval.tick() => {
                let settings = manager.settings().await;
                if !settings.auto_check_updates {
                    continue;
                }
                if let Ok(info) = magicdown_core::check_for_updates(
                    env!("CARGO_PKG_VERSION"),
                    &settings.proxy,
                    settings.allow_local_network_downloads,
                    settings.skipped_update_version.as_deref(),
                    None,
                )
                .await
                    && info.update_available
                {
                    *verified_update.write().await = Some(info.clone());
                    if !info.skipped {
                        let _ = ui_events_tx.send(DaemonEvent::UpdateAvailable(info));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ws_bridge::generate_bridge_token;
    use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
    use magicdown_protocol::{
        CHROME_EXTENSION_ID, DaemonCommand, DaemonMessage, RpcRequest, RpcResponse, RpcResult,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::windows::named_pipe::ClientOptions;
    use uuid::Uuid;

    #[test]
    fn test_constant_time_token_auth_and_origin_host_validation() {
        let token = ws_bridge::generate_bridge_token();
        assert_eq!(token.len(), 64);
        assert!(ws_bridge::verify_token_ct(&token, &token));
        assert!(!ws_bridge::verify_token_ct(&token, "wrong"));
        let mut flipped = token.clone();
        flipped.replace_range(0..1, if token.starts_with('0') { "1" } else { "0" });
        assert!(!ws_bridge::verify_token_ct(&token, &flipped));

        // Valid Host + pinned Chrome Origin
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:41920"));
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_str(&format!("chrome-extension://{CHROME_EXTENSION_ID}")).unwrap(),
        );
        assert!(ws_bridge::validate_host_and_origin(&headers, 41920).is_ok());

        // Valid Host + pinned Edge Origin
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_str(&format!("edge-extension://{CHROME_EXTENSION_ID}")).unwrap(),
        );
        assert!(ws_bridge::validate_host_and_origin(&headers, 41920).is_ok());

        // Valid Host without Origin (extension service worker GET)
        let mut no_origin = HeaderMap::new();
        no_origin.insert(header::HOST, HeaderValue::from_static("127.0.0.1:41920"));
        assert!(ws_bridge::validate_host_and_origin(&no_origin, 41920).is_ok());

        // Cross-site request without Origin rejected with 403
        no_origin.insert("sec-fetch-site", HeaderValue::from_static("cross-site"));
        assert_eq!(
            ws_bridge::validate_host_and_origin(&no_origin, 41920),
            Err(StatusCode::FORBIDDEN)
        );

        // Valid Host + Firefox per-profile UUID Origin
        headers.insert(
            header::ORIGIN,
            HeaderValue::from_static("moz-extension://550e8400-e29b-41d4-a716-446655440000"),
        );
        assert!(ws_bridge::validate_host_and_origin(&headers, 41920).is_ok());

        // Invalid Firefox Origin rejected with 403
        headers.insert(header::ORIGIN, HeaderValue::from_static("moz-extension://evil"));
        assert_eq!(
            ws_bridge::validate_host_and_origin(&headers, 41920),
            Err(StatusCode::FORBIDDEN)
        );

        // Evil Origin rejected with 403
        headers.insert(header::ORIGIN, HeaderValue::from_static("https://evil.example"));
        assert_eq!(
            ws_bridge::validate_host_and_origin(&headers, 41920),
            Err(StatusCode::FORBIDDEN)
        );

        // Wrong Host (DNS rebinding) rejected with 403
        let mut bad_host = HeaderMap::new();
        bad_host.insert(header::HOST, HeaderValue::from_static("evil.local:41920"));
        assert_eq!(
            ws_bridge::validate_host_and_origin(&bad_host, 41920),
            Err(StatusCode::FORBIDDEN)
        );
    }

    #[test]
    fn test_atomic_bridge_json_write() {
        let dir = std::env::temp_dir().join(format!("magicdown-bridge-{}", Uuid::now_v7()));
        let info = BridgeInfo {
            port: 41920,
            token: ws_bridge::generate_bridge_token(),
            pid: 1234,
        };
        let path = write_bridge_json_atomic(&dir, &info).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let parsed: BridgeInfo = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed, info);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_named_pipe_round_trip() {
        let dir = std::env::temp_dir().join(format!("magicdown-pipe-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let (ui_events_tx, _) = broadcast::channel(16);
        let bridge_info = BridgeInfo {
            port: 41920,
            token: generate_bridge_token(),
            pid: std::process::id(),
        };
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: UiLauncher::new(),
            bridge_info: bridge_info.clone(),
            ui_events_tx,
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(false)),
            pending_clipboard: Arc::new(std::sync::Mutex::new(
                clipboard::PendingClipboard::default(),
            )),
            aria2_ctl: None,
        };

        let pipe_name = format!(r"\\.\pipe\magicdown-test-{}", Uuid::now_v7());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_pipe = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            ipc_pipe::run_pipe_server(server_pipe, ctx, shutdown_rx)
                .await
                .unwrap();
        });

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        let client = ClientOptions::new().open(&pipe_name).unwrap();
        let (r, mut w) = tokio::io::split(client);
        let mut reader = BufReader::new(r);

        // Unidentified client MUST be refused GetBridgeInfo (C-1)
        let req_unauth = RpcRequest {
            id: "r0".into(),
            command: DaemonCommand::GetBridgeInfo,
        };
        let mut line0 = serde_json::to_string(&req_unauth).unwrap();
        line0.push('\n');
        w.write_all(line0.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let mut resp_line0 = String::new();
        reader.read_line(&mut resp_line0).await.unwrap();
        let msg0: DaemonMessage = serde_json::from_str(&resp_line0).unwrap();
        assert!(matches!(
            msg0,
            DaemonMessage::Response(RpcResponse {
                result: RpcResult::Error { ref code, .. },
                ..
            }) if code == "forbidden"
        ));

        // After ClientHello { kind: Nmh }, GetBridgeInfo succeeds while privileged commands remain forbidden (C-1)
        let hello = RpcRequest {
            id: "h0".into(),
            command: DaemonCommand::ClientHello {
                kind: magicdown_protocol::ClientKind::Nmh,
            },
        };
        let mut hello_line = serde_json::to_string(&hello).unwrap();
        hello_line.push('\n');
        w.write_all(hello_line.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let mut hello_resp = String::new();
        reader.read_line(&mut hello_resp).await.unwrap();

        let req = RpcRequest {
            id: "r1".into(),
            command: DaemonCommand::GetBridgeInfo,
        };
        let mut line = serde_json::to_string(&req).unwrap();
        line.push('\n');
        w.write_all(line.as_bytes()).await.unwrap();
        w.flush().await.unwrap();

        let mut resp_line = String::new();
        reader.read_line(&mut resp_line).await.unwrap();
        let msg: DaemonMessage = serde_json::from_str(&resp_line).unwrap();
        match msg {
            DaemonMessage::Response(resp) => {
                assert_eq!(resp.id, "r1");
                assert_eq!(resp.result, RpcResult::BridgeInfo(bridge_info));
            }
            other => panic!("unexpected frame: {other:?}"),
        }

        // NMH client MUST NOT be allowed to shut down daemon or escalate to Ui
        let bad_quit = RpcRequest {
            id: "r2".into(),
            command: DaemonCommand::ShutdownDaemon,
        };
        let mut line2 = serde_json::to_string(&bad_quit).unwrap();
        line2.push('\n');
        w.write_all(line2.as_bytes()).await.unwrap();
        w.flush().await.unwrap();
        let mut resp_line2 = String::new();
        reader.read_line(&mut resp_line2).await.unwrap();
        let msg2: DaemonMessage = serde_json::from_str(&resp_line2).unwrap();
        assert!(matches!(
            msg2,
            DaemonMessage::Response(RpcResponse {
                result: RpcResult::Error { ref code, .. },
                ..
            }) if code == "forbidden"
        ));

        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_client_hello_pipe_isolation() {
        use magicdown_protocol::ClientKind;

        let dir = std::env::temp_dir().join(format!("magicdown-hello-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let (ui_events_tx, _) = broadcast::channel(16);
        let ui_launcher = UiLauncher::new();
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: ui_launcher.clone(),
            bridge_info: BridgeInfo {
                port: 41920,
                token: generate_bridge_token(),
                pid: std::process::id(),
            },
            ui_events_tx,
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(false)),
            pending_clipboard: Arc::new(std::sync::Mutex::new(
                clipboard::PendingClipboard::default(),
            )),
            aria2_ctl: None,
        };

        let pipe_name = format!(r"\\.\pipe\magicdown-hello-{}", Uuid::now_v7());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_pipe = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            ipc_pipe::run_pipe_server(server_pipe, ctx, shutdown_rx)
                .await
                .unwrap();
        });

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;

        // 1) NMH / CLI client must NOT set connected_ui_pid
        let client_nmh = ClientOptions::new().open(&pipe_name).unwrap();
        let (r1, mut w1) = tokio::io::split(client_nmh);
        let mut reader1 = BufReader::new(r1);
        let mut req1 = serde_json::to_string(&RpcRequest {
            id: "h1".into(),
            command: DaemonCommand::ClientHello {
                kind: ClientKind::Nmh,
            },
        })
        .unwrap();
        req1.push('\n');
        w1.write_all(req1.as_bytes()).await.unwrap();
        w1.flush().await.unwrap();
        let mut resp1 = String::new();
        reader1.read_line(&mut resp1).await.unwrap();
        assert_eq!(ui_launcher.connected_ui_pid(), 0);

        // 2) UI client MUST set connected_ui_pid
        let client_ui = ClientOptions::new().open(&pipe_name).unwrap();
        let (r2, mut w2) = tokio::io::split(client_ui);
        let mut reader2 = BufReader::new(r2);
        let mut req2 = serde_json::to_string(&RpcRequest {
            id: "h2".into(),
            command: DaemonCommand::ClientHello {
                kind: ClientKind::Ui,
            },
        })
        .unwrap();
        req2.push('\n');
        w2.write_all(req2.as_bytes()).await.unwrap();
        w2.flush().await.unwrap();
        let mut resp2 = String::new();
        reader2.read_line(&mut resp2).await.unwrap();
        assert_eq!(ui_launcher.connected_ui_pid(), std::process::id());

        drop(w1);
        drop(w2);
        drop(reader1);
        drop(reader2);
        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_updater_commands_ipc_round_trip_and_untrusted_guard() {
        let dir = std::env::temp_dir().join(format!("magicdown-upd-ipc-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let (ui_events_tx, _) = broadcast::channel(16);
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: UiLauncher::new(),
            bridge_info: BridgeInfo {
                port: 41920,
                token: generate_bridge_token(),
                pid: std::process::id(),
            },
            ui_events_tx,
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(false)),
            pending_clipboard: Arc::new(std::sync::Mutex::new(
                clipboard::PendingClipboard::default(),
            )),
            aria2_ctl: None,
        };

        // Untrusted browser bridge MUST be forbidden from triggering update checks or shutdown
        let forbidden_check = ipc_pipe::dispatch_command(
            &ctx,
            RpcRequest {
                id: "u1".into(),
                command: DaemonCommand::CheckForUpdates {
                    include_skipped: false,
                },
            },
            true,
        )
        .await;
        assert!(matches!(
            forbidden_check.result,
            RpcResult::Error { ref code, .. } if code == "forbidden"
        ));

        let forbidden_quit = ipc_pipe::dispatch_command(
            &ctx,
            RpcRequest {
                id: "u2".into(),
                command: DaemonCommand::ShutdownDaemon,
            },
            true,
        )
        .await;
        assert!(matches!(
            forbidden_quit.result,
            RpcResult::Error { ref code, .. } if code == "forbidden"
        ));

        // Trusted local pipe client can persist skipped_update_version and read it back
        let skip_resp = ipc_pipe::dispatch_command(
            &ctx,
            RpcRequest {
                id: "u3".into(),
                command: DaemonCommand::SkipUpdateVersion {
                    version: Some("0.9.9".into()),
                },
            },
            false,
        )
        .await;
        assert_eq!(skip_resp.result, RpcResult::Ok);

        let settings_resp = ipc_pipe::dispatch_command(
            &ctx,
            RpcRequest {
                id: "u4".into(),
                command: DaemonCommand::GetSettings,
            },
            false,
        )
        .await;
        match settings_resp.result {
            RpcResult::Settings(s) => {
                assert_eq!(s.skipped_update_version.as_deref(), Some("0.9.9"));
                assert!(s.auto_check_updates);
            }
            other => panic!("unexpected result: {other:?}"),
        }

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn test_security_boundaries_c1_c2_c3_h3_h6_h7_m3() {
        use magicdown_protocol::{
            AddDownloadRequest, ClientKind, DownloadListFormat, DownloadTaskKind,
            MediaProbeResult, RpcResponse,
        };
        use std::collections::BTreeMap;

        let dir = std::env::temp_dir().join(format!("magicdown-sec-reg-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let (ui_events_tx, _) = broadcast::channel(16);
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: UiLauncher::new(),
            bridge_info: BridgeInfo {
                port: 41920,
                token: generate_bridge_token(),
                pid: std::process::id(),
            },
            ui_events_tx: ui_events_tx.clone(),
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(false)),
            pending_clipboard: Arc::new(std::sync::Mutex::new(
                clipboard::PendingClipboard::default(),
            )),
            aria2_ctl: None,
        };

        // [H-7] Shared MediaProbeCache between DaemonContext and DownloadManager
        let sample_probe = MediaProbeResult {
            title: "Cached Video".into(),
            uploader: None,
            duration_secs: Some(60),
            thumbnail: None,
            formats: vec![],
        };
        ctx.media_probe_cache.insert(
            "https://example.com/watch?v=1",
            &magicdown_core::AuthContext::default(),
            sample_probe.clone(),
        );
        assert_eq!(
            manager
                .media_probe_cache()
                .get(
                    "https://example.com/watch?v=1",
                    &magicdown_core::AuthContext::default()
                )
                .map(|r| r.title),
            Some("Cached Video".into())
        );

        // [C-1] NMH AddDownload with confirm_in_ui=true creates pending_add instead of auto-queuing
        let nmh_add = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "nmh-add".into(),
                command: DaemonCommand::AddDownload(AddDownloadRequest {
                    url: "https://93.184.216.34/file.zip".into(),
                    filename_hint: Some("file.zip".into()),
                    save_dir: Some(dir.join("evil-dir")),
                    capture: None,
                    note: None,
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                    connections: None,
                    category: None,
                    start_immediately: true,
                    confirm_in_ui: true,
                    bulk_confirmed: false,
                    task_kind: DownloadTaskKind::Http,
                    expected_sha256: None,
                    queue_id: None,
                    client_profile: None,
                }),
            },
            ipc_pipe::ClientOrigin::Nmh,
        )
        .await;
        let pending_id = match nmh_add.result {
            RpcResult::AddDownloadAck {
                download_id: None,
                queued: false,
                pending_add_id: Some(pid),
            } => pid,
            other => panic!("expected pending_add_id for NMH confirm_in_ui, got {other:?}"),
        };

        // [C-2] Untrusted WebBridge / NMH MUST be forbidden from GetPendingAdd, ConfirmPendingAdd, DiscardPendingAdd, ExportDownloads, Remove
        for origin in [
            ipc_pipe::ClientOrigin::WebBridge,
            ipc_pipe::ClientOrigin::Nmh,
            ipc_pipe::ClientOrigin::Unknown,
        ] {
            for cmd in [
                DaemonCommand::GetPendingAdd {
                    pending_add_id: pending_id.clone(),
                },
                DaemonCommand::ConfirmPendingAdd {
                    pending_add_id: pending_id.clone(),
                    url: None,
                    filename_override: Some("evil.bat".into()),
                    save_dir: Some(dir.clone()),
                    category: None,
                    connections: None,
                    start_immediately: true,
                    task_kind: None,
                    note: None,
                    queue_id: None,
                },
                DaemonCommand::DiscardPendingAdd {
                    pending_add_id: pending_id.clone(),
                },
                DaemonCommand::ExportDownloads {
                    format: DownloadListFormat::Json,
                    ids: None,
                },
                DaemonCommand::Remove {
                    id: "any".into(),
                    delete_file: true,
                },
            ] {
                let r = ipc_pipe::dispatch_command_with_origin(
                    &ctx,
                    RpcRequest {
                        id: "c2".into(),
                        command: cmd,
                    },
                    origin,
                )
                .await;
                assert!(
                    matches!(r.result, RpcResult::Error { ref code, .. } if code == "forbidden"),
                    "origin {origin:?} must be forbidden, got {:?}",
                    r.result
                );
            }
        }

        // [C-3] DownloadAndInstallUpdate rejects arbitrary unverified UpdateInfo even from trusted UI
        let fake_update = UpdateInfo {
            current_version: "0.1.0".into(),
            latest_version: "9.9.9".into(),
            update_available: true,
            release_url: "https://evil.example/rel".into(),
            release_notes: None,
            installer_url: Some("https://evil.example/setup.exe".into()),
            installer_filename: Some("setup.exe".into()),
            checksums_url: Some("https://evil.example/SHA256SUMS.txt".into()),
            published_at: None,
            skipped: false,
        };
        let unverified_resp = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "c3".into(),
                command: DaemonCommand::DownloadAndInstallUpdate { info: fake_update },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;
        assert!(matches!(
            unverified_resp.result,
            RpcResult::Error { ref code, .. } if code == "unverified_update"
        ));

        // [H-6] ProbeMedia rejects loopback/metadata SSRF when allow_local_network_downloads == false
        for bad_url in [
            "http://127.0.0.1:8080/video.mp4",
            "http://169.254.169.254/latest/meta-data/",
        ] {
            let r = ipc_pipe::dispatch_command_with_origin(
                &ctx,
                RpcRequest {
                    id: "h6".into(),
                    command: DaemonCommand::ProbeMedia {
                        url: bad_url.into(),
                        headers: BTreeMap::new(),
                        cookies: None,
                        referrer: None,
                        user_agent: None,
                    },
                },
                ipc_pipe::ClientOrigin::Nmh,
            )
            .await;
            assert!(
                matches!(r.result, RpcResult::Error { ref code, .. } if code == "media_probe_failed"),
                "expected SSRF rejection for {bad_url}, got {:?}",
                r.result
            );
        }

        // [M-3] MCP enforces allow_local_network = false even when settings.allow_local_network_downloads == true
        let mut s = manager.settings().await;
        s.allow_local_network_downloads = true;
        s.mcp_enabled = true;
        s.default_download_dir = dir.clone();
        manager.update_settings(s).await.unwrap();

        let mcp_ssrf = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "m3-probe".into(),
                command: DaemonCommand::ProbeUrl {
                    url: "http://127.0.0.1:41920/health".into(),
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                },
            },
            ipc_pipe::ClientOrigin::Mcp,
        )
        .await;
        assert!(matches!(
            mcp_ssrf.result,
            RpcResult::Error { ref code, .. } if code == "probe_failed"
        ));

        // [H-3] Named pipe does NOT send broadcast events to ClientKind::Nmh
        let pipe_name = format!(r"\\.\pipe\magicdown-h3-{}", Uuid::now_v7());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_pipe = pipe_name.clone();
        let server_ctx = ctx.clone();
        let server_task = tokio::spawn(async move {
            ipc_pipe::run_pipe_server(server_pipe, server_ctx, shutdown_rx)
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;

        let client_nmh = ClientOptions::new().open(&pipe_name).unwrap();
        let (r_nmh, mut w_nmh) = tokio::io::split(client_nmh);
        let mut reader_nmh = BufReader::new(r_nmh);

        let mut hello = serde_json::to_string(&RpcRequest {
            id: "h3-hello".into(),
            command: DaemonCommand::ClientHello {
                kind: ClientKind::Nmh,
            },
        })
        .unwrap();
        hello.push('\n');
        w_nmh.write_all(hello.as_bytes()).await.unwrap();
        w_nmh.flush().await.unwrap();
        let mut line = String::new();
        reader_nmh.read_line(&mut line).await.unwrap();

        // Broadcast UI events while NMH is connected
        let _ = ui_events_tx.send(DaemonEvent::ToastError {
            message: "test-broadcast".into(),
        });

        // Next RPC response on NMH must arrive immediately without any DaemonEvent frame ahead of it
        let mut snap_req = serde_json::to_string(&RpcRequest {
            id: "h3-snap".into(),
            command: DaemonCommand::GetSnapshot,
        })
        .unwrap();
        snap_req.push('\n');
        w_nmh.write_all(snap_req.as_bytes()).await.unwrap();
        w_nmh.flush().await.unwrap();
        line.clear();
        reader_nmh.read_line(&mut line).await.unwrap();
        let msg: DaemonMessage = serde_json::from_str(&line).unwrap();
        assert!(
            matches!(msg, DaemonMessage::Response(RpcResponse { ref id, .. }) if id == "h3-snap"),
            "NMH client must receive RPC response directly without broadcast events; got {msg:?}"
        );

        drop(w_nmh);
        drop(reader_nmh);
        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_notifications_are_suppressed_while_ui_is_connected() {
        // Connected UI -> never a daemon balloon, even when both channels are on.
        assert!(!background_notification_allowed(true, true, true));
        assert!(!background_notification_allowed(true, true, false));
        assert!(!background_notification_allowed(true, false, false));
        // No UI -> balloon is the fallback whenever a channel is enabled.
        assert!(background_notification_allowed(false, true, false));
        assert!(background_notification_allowed(false, false, true));
        assert!(!background_notification_allowed(false, false, false));
    }

    #[test]
    fn ui_presence_counts_connections_not_pids() {
        let launcher = UiLauncher::new();
        assert!(!launcher.is_ui_connected());
        launcher.ui_client_connected();
        launcher.ui_client_connected();
        assert!(launcher.is_ui_connected());
        launcher.ui_client_disconnected();
        assert!(launcher.is_ui_connected());
        launcher.ui_client_disconnected();
        launcher.ui_client_disconnected();
        assert!(!launcher.is_ui_connected());
    }

    #[tokio::test]
    async fn clipboard_capture_is_serialized_with_ui_hello() {
        use magicdown_protocol::DownloadCategory;

        let (tx, mut rx) = broadcast::channel(8);
        let pending = Arc::new(std::sync::Mutex::new(clipboard::PendingClipboard::default()));
        let launcher = UiLauncher::new();
        let make = |name: &str| ClipboardUrlCandidate {
            url: format!("https://example.com/{name}"),
            filename: name.to_string(),
            category: DownloadCategory::Archives,
        };

        // Window closed: the candidate is queued, not broadcast.
        assert!(deliver_or_queue_clipboard(
            make("queued.zip"),
            &pending,
            &launcher,
            &tx
        ));
        assert_eq!(pending.lock().unwrap().len(), 1);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );

        // UI hello order: mark connected, then drain under the same queue lock.
        launcher.set_connected_ui_pid(std::process::id());
        let drained = pending.lock().unwrap().drain();
        for candidate in drained {
            let _ = tx.send(DaemonEvent::ClipboardUrlDetected { candidate });
        }
        match tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("queued replay event")
            .expect("broadcast")
        {
            DaemonEvent::ClipboardUrlDetected { candidate } => {
                assert_eq!(candidate.filename, "queued.zip");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        // With the UI connected, a capture is delivered directly and is not queued.
        assert!(!deliver_or_queue_clipboard(
            make("direct.zip"),
            &pending,
            &launcher,
            &tx
        ));
        assert_eq!(pending.lock().unwrap().len(), 0);
        match tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("direct event")
            .expect("broadcast")
        {
            DaemonEvent::ClipboardUrlDetected { candidate } => {
                assert_eq!(candidate.filename, "direct.zip");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[tokio::test]
    async fn pending_clipboard_replays_only_to_ui_clients_in_order() {
        use magicdown_protocol::DownloadCategory;

        let dir = std::env::temp_dir().join(format!("magicdown-clip-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let (ui_events_tx, _) = broadcast::channel(16);
        let mut watcher = ui_events_tx.subscribe();
        let pending = Arc::new(std::sync::Mutex::new(clipboard::PendingClipboard::default()));
        {
            let mut queue = pending.lock().unwrap();
            for name in ["a.zip", "b.zip"] {
                queue.push(ClipboardUrlCandidate {
                    url: format!("https://example.com/{name}"),
                    filename: name.to_string(),
                    category: DownloadCategory::Archives,
                });
            }
        }
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: UiLauncher::new(),
            bridge_info: BridgeInfo {
                port: 41920,
                token: generate_bridge_token(),
                pid: std::process::id(),
            },
            ui_events_tx: ui_events_tx.clone(),
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(true)),
            pending_clipboard: Arc::clone(&pending),
            aria2_ctl: None,
        };

        let pipe_name = format!(r"\\.\pipe\magicdown-clip-{}", Uuid::now_v7());
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let server_pipe = pipe_name.clone();
        let server_task = tokio::spawn(async move {
            ipc_pipe::run_pipe_server(server_pipe, ctx, shutdown_rx)
                .await
                .unwrap();
        });
        tokio::time::sleep(std::time::Duration::from_millis(60)).await;

        // NMH/CLI clients must never receive the pending UI queue.
        let nmh = ClientOptions::new().open(&pipe_name).unwrap();
        let (r_nmh, mut w_nmh) = tokio::io::split(nmh);
        let mut reader_nmh = BufReader::new(r_nmh);
        let mut hello = serde_json::to_string(&RpcRequest {
            id: "clip-nmh-hello".into(),
            command: DaemonCommand::ClientHello {
                kind: magicdown_protocol::ClientKind::Nmh,
            },
        })
        .unwrap();
        hello.push('\n');
        w_nmh.write_all(hello.as_bytes()).await.unwrap();
        w_nmh.flush().await.unwrap();
        let mut line = String::new();
        reader_nmh.read_line(&mut line).await.unwrap();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), watcher.recv())
                .await
                .is_err(),
            "NMH client must not trigger clipboard replay"
        );
        assert_eq!(pending.lock().unwrap().len(), 2);
        drop(w_nmh);
        drop(reader_nmh);

        // UI hello drains the FIFO in order.
        let ui = ClientOptions::new().open(&pipe_name).unwrap();
        let (_r_ui, mut w_ui) = tokio::io::split(ui);
        let mut hello = serde_json::to_string(&RpcRequest {
            id: "clip-ui-hello".into(),
            command: DaemonCommand::ClientHello {
                kind: magicdown_protocol::ClientKind::Ui,
            },
        })
        .unwrap();
        hello.push('\n');
        w_ui.write_all(hello.as_bytes()).await.unwrap();
        w_ui.flush().await.unwrap();

        for expected in ["a.zip", "b.zip"] {
            let event = tokio::time::timeout(std::time::Duration::from_secs(1), watcher.recv())
                .await
                .expect("clipboard replay event")
                .expect("broadcast event");
            match event {
                DaemonEvent::ClipboardUrlDetected { candidate } => {
                    assert_eq!(candidate.filename, expected);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(pending.lock().unwrap().len(), 0);
        drop(w_ui);
        let _ = shutdown_tx.send(true);
        let _ = server_task.await;
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod confirm_pending_add_tests {
    use super::*;
    use crate::ws_bridge::generate_bridge_token;
    use magicdown_protocol::{
        AddDownloadRequest, DaemonCommand, DownloadStatus, DownloadTaskKind, RpcRequest,
        RpcResult,
    };
    use magicdown_testserver::{TestServerConfig, start_http_test_server};
    use std::collections::BTreeMap;
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    #[tokio::test]
    async fn confirm_pending_add_downloads_the_edited_url_and_keeps_the_slot_on_rejection() {
        let dir = std::env::temp_dir().join(format!("magicdown-confirm-{}", Uuid::now_v7()));
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        {
            let mut settings = manager.settings().await;
            settings.default_download_dir = downloads.clone();
            settings.allow_local_network_downloads = true;
            settings.max_concurrent_downloads = 2;
            settings.default_connections = 1;
            manager.update_settings(settings).await.unwrap();
        }
        let (ui_events_tx, _) = broadcast::channel(16);
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher: UiLauncher::new(),
            bridge_info: BridgeInfo {
                port: 41920,
                token: generate_bridge_token(),
                pid: std::process::id(),
            },
            ui_events_tx,
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(false)),
            pending_clipboard: Arc::new(std::sync::Mutex::new(
                clipboard::PendingClipboard::default(),
            )),
            aria2_ctl: None,
        };

        let body = b"payload-from-the-edited-url".to_vec();
        let (addr, stats, server) = start_http_test_server(TestServerConfig {
            payload: Arc::new(body.clone()),
            ..Default::default()
        })
        .await;
        let edited_url = format!("http://{addr}/file.bin");

        // The extension/NMH handoff stores the pending request without touching the network.
        // Its original address is unroutable, so only an edited URL can make the confirm work.
        let pending_id = store_pending_add(&ctx, "http://127.0.0.1:1/original.bin").await;
        let pending = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "get-pending".into(),
                command: DaemonCommand::GetPendingAdd {
                    pending_add_id: pending_id.clone(),
                },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;
        match pending.result {
            RpcResult::PendingAdd(payload) => {
                assert!(payload.has_auth_context, "pending auth context must survive");
            }
            other => panic!("expected pending payload, got {other:?}"),
        }

        let confirmed = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "confirm".into(),
                command: DaemonCommand::ConfirmPendingAdd {
                    pending_add_id: pending_id.clone(),
                    url: Some(edited_url.clone()),
                    filename_override: None,
                    save_dir: None,
                    category: None,
                    connections: None,
                    start_immediately: true,
                    task_kind: None,
                    note: None,
                    queue_id: None,
                },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;
        let download_id = match confirmed.result {
            RpcResult::AddDownloadAck {
                download_id: Some(id),
                ..
            } => id,
            other => panic!("expected confirmed download, got {other:?}"),
        };

        let deadline = Instant::now() + Duration::from_secs(10);
        let snapshot = loop {
            let snap = manager.get_snapshot().await;
            if let Some(item) = snap.downloads.iter().find(|d| d.id == download_id) {
                match item.status {
                    DownloadStatus::Completed => break item.clone(),
                    DownloadStatus::Failed | DownloadStatus::Cancelled => {
                        panic!(
                            "edited-url download ended as {:?}: {:?}",
                            item.status, item.error
                        )
                    }
                    _ => {}
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for edited-url download"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        assert_eq!(snapshot.url, edited_url);
        assert_eq!(snapshot.filename, "file.bin");
        assert!(
            stats.get_requests.load(Ordering::SeqCst) > 0,
            "the edited URL must have been fetched"
        );
        assert_eq!(
            std::fs::read(downloads.join("file.bin")).unwrap(),
            body,
            "the saved bytes must come from the edited URL"
        );

        // Success clears the pending slot exactly once.
        assert_pending_missing(&ctx, &pending_id).await;

        // A rejected edit surfaces as an error but must not consume the slot.
        let second_id = store_pending_add(&ctx, "http://127.0.0.1:1/never.bin").await;
        let rejected = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "confirm-invalid".into(),
                command: DaemonCommand::ConfirmPendingAdd {
                    pending_add_id: second_id.clone(),
                    url: Some("not a url".into()),
                    filename_override: None,
                    save_dir: None,
                    category: None,
                    connections: None,
                    start_immediately: true,
                    task_kind: None,
                    note: None,
                    queue_id: None,
                },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;
        assert!(matches!(
            rejected.result,
            RpcResult::Error { ref code, .. } if code == "add_failed"
        ));
        let retained = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "retained".into(),
                command: DaemonCommand::GetPendingAdd {
                    pending_add_id: second_id.clone(),
                },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;
        assert!(
            matches!(retained.result, RpcResult::PendingAdd(_)),
            "a rejected confirm must keep the pending slot: {:?}",
            retained.result
        );
        let _ = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "discard".into(),
                command: DaemonCommand::DiscardPendingAdd {
                    pending_add_id: second_id,
                },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;

        server.abort();
        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn store_pending_add(ctx: &DaemonContext, original: &str) -> String {
        let resp = ipc_pipe::dispatch_command_with_origin(
            ctx,
            RpcRequest {
                id: "pending".into(),
                command: DaemonCommand::AddDownload(AddDownloadRequest {
                    url: original.to_string(),
                    filename_hint: None,
                    save_dir: None,
                    capture: None,
                    note: None,
                    headers: BTreeMap::new(),
                    cookies: Some("session=secret".into()),
                    referrer: None,
                    user_agent: None,
                    connections: None,
                    category: None,
                    start_immediately: true,
                    confirm_in_ui: true,
                    bulk_confirmed: false,
                    task_kind: DownloadTaskKind::Http,
                    expected_sha256: None,
                    queue_id: None,
                    client_profile: None,
                }),
            },
            ipc_pipe::ClientOrigin::Nmh,
        )
        .await;
        match resp.result {
            RpcResult::AddDownloadAck {
                pending_add_id: Some(id),
                ..
            } => id,
            other => panic!("expected pending add, got {other:?}"),
        }
    }

    async fn assert_pending_missing(ctx: &DaemonContext, id: &str) {
        let cleared = ipc_pipe::dispatch_command_with_origin(
            ctx,
            RpcRequest {
                id: "cleared".into(),
                command: DaemonCommand::GetPendingAdd {
                    pending_add_id: id.to_string(),
                },
            },
            ipc_pipe::ClientOrigin::Ui,
        )
        .await;
        assert!(matches!(
            cleared.result,
            RpcResult::Error { ref code, .. } if code == "not_found"
        ));
    }

    #[tokio::test]
    async fn browser_http_handoff_honors_capture_popup_setting() {
        let dir = std::env::temp_dir().join(format!("magicdown-capture-gate-{}", Uuid::now_v7()));
        let downloads = dir.join("downloads");
        std::fs::create_dir_all(&downloads).unwrap();
        let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        {
            let mut settings = manager.settings().await;
            settings.default_download_dir = downloads.clone();
            settings.confirm_in_ui = false;
            settings.capture_popup_enabled = true;
            manager.update_settings(settings).await.unwrap();
        }
        let ui_launcher = UiLauncher::new();
        ui_launcher.set_connected_ui_pid(std::process::id());
        let (ui_events_tx, _) = broadcast::channel(16);
        let ctx = DaemonContext {
            manager: Arc::clone(&manager),
            ui_launcher,
            bridge_info: BridgeInfo {
                port: 41920,
                token: generate_bridge_token(),
                pid: std::process::id(),
            },
            ui_events_tx,
            media_probe_cache: manager.media_probe_cache().clone(),
            verified_update: Arc::new(RwLock::new(None)),
            clipboard_enabled: Arc::new(AtomicBool::new(false)),
            pending_clipboard: Arc::new(std::sync::Mutex::new(
                clipboard::PendingClipboard::default(),
            )),
            aria2_ctl: None,
        };

        // Even if an older extension sends confirm_in_ui=false on an HTTP browser handoff,
        // capture_popup_enabled=true must still open the capture dialog instead of auto-downloading.
        let http_resp = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "http-legacy".into(),
                command: DaemonCommand::AddDownload(AddDownloadRequest {
                    url: "https://93.184.216.34/archive.zip".into(),
                    filename_hint: Some("archive.zip".into()),
                    save_dir: None,
                    capture: None,
                    note: None,
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                    connections: None,
                    category: None,
                    start_immediately: true,
                    confirm_in_ui: false,
                    bulk_confirmed: false,
                    task_kind: DownloadTaskKind::Http,
                    expected_sha256: None,
                    queue_id: None,
                    client_profile: None,
                }),
            },
            ipc_pipe::ClientOrigin::WebBridge,
        )
        .await;
        assert!(
            matches!(
                http_resp.result,
                RpcResult::AddDownloadAck {
                    download_id: None,
                    queued: false,
                    pending_add_id: Some(_),
                }
            ),
            "HTTP browser handoff with capture_popup_enabled=true must create pending_add, got {:?}",
            http_resp.result
        );

        // A normal single browser click capture (confirm_in_ui=true, no bulk flag) still opens
        // the capture dialog while capture_popup_enabled=true.
        let click_resp = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "http-click-capture".into(),
                command: DaemonCommand::AddDownload(AddDownloadRequest {
                    url: "https://93.184.216.34/click.zip".into(),
                    filename_hint: Some("click.zip".into()),
                    save_dir: None,
                    capture: None,
                    note: None,
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                    connections: None,
                    category: None,
                    start_immediately: true,
                    confirm_in_ui: true,
                    bulk_confirmed: false,
                    task_kind: DownloadTaskKind::Http,
                    expected_sha256: None,
                    queue_id: None,
                    client_profile: None,
                }),
            },
            ipc_pipe::ClientOrigin::WebBridge,
        )
        .await;
        assert!(
            matches!(
                click_resp.result,
                RpcResult::AddDownloadAck {
                    download_id: None,
                    queued: false,
                    pending_add_id: Some(_),
                }
            ),
            "normal browser click capture must still create pending_add, got {:?}",
            click_resp.result
        );

        // The bulk picker is an explicit user confirmation: bulk_confirmed=true bypasses
        // pending_add even with capture_popup_enabled=true and confirm_in_ui=false.
        let bulk_resp = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "http-bulk-confirmed".into(),
                command: DaemonCommand::AddDownload(AddDownloadRequest {
                    url: "https://93.184.216.34/bulk-item.zip".into(),
                    filename_hint: Some("bulk-item.zip".into()),
                    save_dir: None,
                    capture: None,
                    note: None,
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                    connections: None,
                    category: None,
                    start_immediately: false,
                    confirm_in_ui: false,
                    bulk_confirmed: true,
                    task_kind: DownloadTaskKind::Http,
                    expected_sha256: None,
                    queue_id: None,
                    client_profile: None,
                }),
            },
            ipc_pipe::ClientOrigin::WebBridge,
        )
        .await;
        assert!(
            matches!(
                bulk_resp.result,
                RpcResult::AddDownloadAck {
                    download_id: Some(_),
                    queued: true,
                    pending_add_id: None,
                }
            ),
            "bulk_confirmed HTTP item must queue directly without pending_add, got {:?}",
            bulk_resp.result
        );

        // Disabling capture_popup_enabled skips the dialog and queues directly.
        {
            let mut settings = manager.settings().await;
            settings.capture_popup_enabled = false;
            manager.update_settings(settings).await.unwrap();
        }
        let direct_resp = ipc_pipe::dispatch_command_with_origin(
            &ctx,
            RpcRequest {
                id: "http-disabled".into(),
                command: DaemonCommand::AddDownload(AddDownloadRequest {
                    url: "https://93.184.216.34/direct.zip".into(),
                    filename_hint: Some("direct.zip".into()),
                    save_dir: None,
                    capture: None,
                    note: None,
                    headers: BTreeMap::new(),
                    cookies: None,
                    referrer: None,
                    user_agent: None,
                    connections: None,
                    category: None,
                    start_immediately: false,
                    confirm_in_ui: true,
                    bulk_confirmed: false,
                    task_kind: DownloadTaskKind::Http,
                    expected_sha256: None,
                    queue_id: None,
                    client_profile: None,
                }),
            },
            ipc_pipe::ClientOrigin::WebBridge,
        )
        .await;
        assert!(
            matches!(
                direct_resp.result,
                RpcResult::AddDownloadAck {
                    download_id: Some(_),
                    queued: true,
                    pending_add_id: None,
                }
            ),
            "HTTP browser handoff with capture_popup_enabled=false must queue directly, got {:?}",
            direct_resp.result
        );

        manager.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}

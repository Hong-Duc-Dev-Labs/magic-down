use crate::ipc_pipe::{DaemonContext, dispatch_command};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use magicdown_core::{AuthContext, MediaError};
use magicdown_protocol::{
    AddDownloadRequest, BRIDGE_PORT_RANGE_END, BridgeInfo, CHROME_EXTENSION_ID, ClientWsMessage,
    DEFAULT_BRIDGE_PORT, DaemonCommand, DaemonEvent, DaemonMessage, FIREFOX_EXTENSION_ID,
    RpcRequest, RpcResult,
};
use rand::RngCore;
use serde::Deserialize;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

const MAX_WS_CLIENTS: usize = 16;
const WS_AUTH_TIMEOUT: Duration = Duration::from_secs(2);
// Idle sockets are reaped after 5 minutes instead of 45 seconds. The MV3 extension
// only heartbeats while downloads are active, so an idle service worker may sleep
// and reconnect later; the longer deadline avoids reconnect/snapshot churn and
// does not lose state because every reconnect receives a fresh snapshot.
const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone)]
pub struct BridgeState {
    pub ctx: DaemonContext,
    pub ws_clients: Arc<AtomicUsize>,
}

#[derive(Debug, Deserialize)]
struct MediaProbeHttpRequest {
    url: String,
    #[serde(default)]
    headers: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    cookies: Option<String>,
    #[serde(default)]
    referrer: Option<String>,
    #[serde(default)]
    user_agent: Option<String>,
}

/// Generates a 64-character hex authentication token (32 random bytes).
pub fn generate_bridge_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    hex::encode(bytes)
}

/// Reuses the existing 64-char hex token from `bridge.json` across restarts so paired
/// extensions stay connected seamlessly, generating a fresh token if missing/invalid.
pub fn load_or_generate_bridge_token(app_data_dir: &std::path::Path) -> String {
    let path = app_data_dir.join("bridge.json");
    if let Ok(raw) = std::fs::read_to_string(&path)
        && let Ok(info) = serde_json::from_str::<BridgeInfo>(&raw)
        && info.token.len() == 64
        && info.token.chars().all(|c| c.is_ascii_hexdigit())
    {
        return info.token;
    }
    generate_bridge_token()
}

/// Binds strictly on `127.0.0.1` trying `41920..=41930` (handles Hyper-V/WSL2 excluded ports).
pub async fn bind_loopback_listener() -> std::io::Result<(TcpListener, u16)> {
    let mut last_err = None;
    for port in DEFAULT_BRIDGE_PORT..=BRIDGE_PORT_RANGE_END {
        match TcpListener::bind(("127.0.0.1", port)).await {
            Ok(l) => return Ok((l, port)),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::AddrInUse,
            "all loopback bridge ports 41920..=41930 are unavailable",
        )
    }))
}

/// Atomically writes `bridge.json` (temp file + `MoveFileExW`) in `app_data_dir`.
pub fn write_bridge_json_atomic(
    app_data_dir: &std::path::Path,
    info: &BridgeInfo,
) -> std::io::Result<PathBuf> {
    std::fs::create_dir_all(app_data_dir)?;
    let final_path = app_data_dir.join("bridge.json");
    let tmp_path = app_data_dir.join(format!("bridge.{}.tmp", std::process::id()));
    let json = serde_json::to_vec_pretty(info).map_err(std::io::Error::other)?;
    std::fs::write(&tmp_path, &json)?;

    let src_w = to_wide_null(tmp_path.as_os_str());
    let dst_w = to_wide_null(final_path.as_os_str());
    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if ok == 0 {
        let err = std::io::Error::last_os_error();
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(final_path)
}

/// Constant-time token comparison using `subtle::ConstantTimeEq`.
pub fn verify_token_ct(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    bool::from(a.ct_eq(b))
}

/// Validates `Host == 127.0.0.1:<port>` and pins `Origin` (if present) to deterministic extension IDs.
pub fn validate_host_and_origin(headers: &HeaderMap, port: u16) -> Result<(), StatusCode> {
    let expected_host = format!("127.0.0.1:{port}");
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host.eq_ignore_ascii_case(&expected_host) {
        return Err(StatusCode::FORBIDDEN);
    }

    if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
        let allowed_chrome = format!("chrome-extension://{CHROME_EXTENSION_ID}");
        let allowed_edge = format!("edge-extension://{CHROME_EXTENSION_ID}");
        let allowed_firefox_id = format!("moz-extension://{FIREFOX_EXTENSION_ID}");
        // Firefox uses a per-profile random UUID in moz-extension:// Origin headers (all requests still require Bearer/WS auth).
        let is_firefox_uuid = origin
            .strip_prefix("moz-extension://")
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok());
        if origin != allowed_chrome
            && origin != allowed_edge
            && origin != allowed_firefox_id
            && !is_firefox_uuid
        {
            return Err(StatusCode::FORBIDDEN);
        }
    } else if headers
        .get("sec-fetch-site")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
    {
        // Reject cross-site browser requests that omit Origin.
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(())
}

fn verify_bearer(headers: &HeaderMap, expected_token: &str) -> Result<(), StatusCode> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.strip_prefix("Bearer "))
        .ok_or(StatusCode::UNAUTHORIZED)?;

    if verify_token_ct(expected_token, auth) {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

async fn cors_and_origin_middleware(
    State(st): State<BridgeState>,
    req: Request,
    next: Next,
) -> Response {
    if let Err(code) = validate_host_and_origin(req.headers(), st.ctx.bridge_info.port) {
        return code.into_response();
    }
    let origin = req.headers().get(header::ORIGIN).cloned();

    let mut resp = if req.method() == Method::OPTIONS {
        let mut r = StatusCode::NO_CONTENT.into_response();
        let h = r.headers_mut();
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("Authorization, Content-Type"),
        );
        h.insert(
            HeaderName::from_static("access-control-allow-private-network"),
            HeaderValue::from_static("true"),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        r
    } else {
        next.run(req).await
    };

    if let Some(orig) = origin {
        resp.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, orig);
        resp.headers_mut()
            .insert(header::VARY, HeaderValue::from_static("Origin"));
    }
    resp
}

pub fn build_bridge_router(state: BridgeState) -> Router {
    Router::new()
        .route("/pair", get(handle_pair))
        .route("/health", get(handle_health))
        .route("/downloads", get(handle_list_downloads).post(handle_add_download))
        .route("/downloads/{id}/pause", post(handle_pause))
        .route("/downloads/{id}/resume", post(handle_resume))
        .route("/downloads/{id}/cancel", post(handle_cancel))
        .route("/media/probe", post(handle_probe_media))
        .route("/show-ui", post(handle_show_ui))
        .route("/ws", get(handle_ws_upgrade))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            cors_and_origin_middleware,
        ))
        .with_state(state)
}

pub async fn run_ws_bridge(
    listener: TcpListener,
    ctx: DaemonContext,
    mut shutdown_rx: watch::Receiver<bool>,
) -> std::io::Result<()> {
    let state = BridgeState {
        ctx,
        ws_clients: Arc::new(AtomicUsize::new(0)),
    };
    let app = build_bridge_router(state);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = shutdown_rx.wait_for(|v| *v).await;
        })
        .await
}

/// Auto-pairing handshake restricted to loopback `Host` and extension/non-cross-site requests.
/// Extension service workers/background scripts may omit `Origin` on `GET` requests, while web pages
/// sending `http://`/`https://` `Origin` or `Sec-Fetch-Site: cross-site` are rejected with 403.
async fn handle_pair(State(st): State<BridgeState>, headers: HeaderMap) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    Json(serde_json::json!({
        "port": st.ctx.bridge_info.port,
        "token": st.ctx.bridge_info.token,
        "protocol_version": magicdown_protocol::PROTOCOL_VERSION,
    }))
    .into_response()
}

async fn handle_health(State(st): State<BridgeState>, headers: HeaderMap) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    Json(serde_json::json!({
        "status": "ok",
        "protocol_version": magicdown_protocol::PROTOCOL_VERSION,
        "port": st.ctx.bridge_info.port,
    }))
    .into_response()
}

async fn handle_list_downloads(State(st): State<BridgeState>, headers: HeaderMap) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    Json(st.ctx.manager.get_snapshot().await).into_response()
}

async fn handle_add_download(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    Json(mut req): Json<AddDownloadRequest>,
) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    // Trust-boundary enforcement: reject arbitrary save_dir from browser extension bridge.
    if req.save_dir.is_some() {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "error": "save_dir is not permitted via browser bridge" })),
        )
            .into_response();
    }
    req.save_dir = None;

    let rpc = RpcRequest {
        id: "http-add".into(),
        command: DaemonCommand::AddDownload(req),
    };
    let resp = dispatch_command(&st.ctx, rpc, true).await;
    match resp.result {
        RpcResult::Error { code, message } => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({ "code": code, "message": message })),
        )
            .into_response(),
        other => (StatusCode::OK, Json(other)).into_response(),
    }
}

async fn handle_pause(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    let resp = dispatch_command(
        &st.ctx,
        RpcRequest {
            id: "http-pause".into(),
            command: DaemonCommand::Pause { id },
        },
        true,
    )
    .await;
    Json(resp.result).into_response()
}

async fn handle_resume(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    let resp = dispatch_command(
        &st.ctx,
        RpcRequest {
            id: "http-resume".into(),
            command: DaemonCommand::Resume { id },
        },
        true,
    )
    .await;
    Json(resp.result).into_response()
}

async fn handle_cancel(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    let resp = dispatch_command(
        &st.ctx,
        RpcRequest {
            id: "http-cancel".into(),
            command: DaemonCommand::Cancel { id },
        },
        true,
    )
    .await;
    Json(resp.result).into_response()
}

async fn handle_probe_media(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    Json(req): Json<MediaProbeHttpRequest>,
) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }

    let url = req.url.trim().to_string();
    let allow_local = st.ctx.manager.settings().await.allow_local_network_downloads;
    if let Err(e) = magicdown_core::probe::validate_url_target(&url, allow_local).await {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "code": "media_probe_failed",
                "message": e.to_string(),
            })),
        )
            .into_response();
    }

    let auth = AuthContext {
        headers: req.headers,
        cookies: req.cookies,
        referrer: req.referrer,
        user_agent: req.user_agent,
    };

    match st
        .ctx
        .media_probe_cache
        .probe_or_cached_with_policy(&url, &auth, allow_local)
        .await
    {
        Ok(result) => (StatusCode::OK, Json(result)).into_response(),
        Err(MediaError::ToolNotFound(tool)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "code": "tool_not_found",
                "message": format!("Tool '{tool}' not found in %LOCALAPPDATA%\\MagicDown\\tools\\"),
            })),
        )
            .into_response(),
        Err(MediaError::ChecksumMismatch(tool, reason)) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "code": "tool_unverified",
                "message": format!("Tool '{tool}' failed verification: {reason}"),
            })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({
                "code": "media_probe_failed",
                "message": e.to_string(),
            })),
        )
            .into_response(),
    }
}

async fn handle_show_ui(State(st): State<BridgeState>, headers: HeaderMap) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    if let Err(code) = verify_bearer(&headers, &st.ctx.bridge_info.token) {
        return code.into_response();
    }
    st.ctx
        .ui_launcher
        .show_or_launch_ui(None, &st.ctx.ui_events_tx);
    StatusCode::OK.into_response()
}

async fn handle_ws_upgrade(
    State(st): State<BridgeState>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
    ws: WebSocketUpgrade,
) -> Response {
    if let Err(code) = validate_host_and_origin(&headers, st.ctx.bridge_info.port) {
        return code.into_response();
    }
    // Security invariant: completely ban `?token=` query parameters.
    if query.contains_key("token") {
        return (
            StatusCode::BAD_REQUEST,
            "query-string tokens are forbidden; use first-frame JSON Auth",
        )
            .into_response();
    }
    let current = st.ws_clients.load(Ordering::Relaxed);
    if current >= MAX_WS_CLIENTS {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }

    ws.max_message_size(magicdown_protocol::MAX_IPC_FRAME_BYTES)
        .on_upgrade(move |socket| handle_ws_socket(socket, st))
}

async fn handle_ws_socket(mut socket: WebSocket, st: BridgeState) {
    st.ws_clients.fetch_add(1, Ordering::Relaxed);
    let _guard = WsCountGuard(Arc::clone(&st.ws_clients));

    // Mandatory first-frame JSON auth within 2 seconds.
    let first_msg = tokio::time::timeout(WS_AUTH_TIMEOUT, socket.recv()).await;
    let authed = match first_msg {
        Ok(Some(Ok(Message::Text(text)))) => {
            match serde_json::from_str::<ClientWsMessage>(text.as_str()) {
                Ok(ClientWsMessage::Auth { token }) => {
                    verify_token_ct(&st.ctx.bridge_info.token, &token)
                }
                _ => false,
            }
        }
        _ => false,
    };

    if !authed {
        let _ = socket.send(Message::Close(None)).await;
        return;
    }

    // Send initial snapshot immediately upon successful authentication.
    let snap = st.ctx.manager.get_snapshot().await;
    if send_ws_msg(&mut socket, &DaemonMessage::Event(DaemonEvent::Snapshot(snap)))
        .await
        .is_err()
    {
        return;
    }

    let mut events_rx = st.ctx.manager.subscribe();
    let mut idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;

    loop {
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(idle_deadline) => {
                // 5-minute idle/pong reaper (see WS_IDLE_TIMEOUT).
                let _ = socket.send(Message::Close(None)).await;
                break;
            }
            ev = events_rx.recv() => {
                match ev {
                    Ok(event) => {
                        if send_ws_msg(&mut socket, &DaemonMessage::Event(event)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let snap = st.ctx.manager.get_snapshot().await;
                        if send_ws_msg(&mut socket, &DaemonMessage::Event(DaemonEvent::Snapshot(snap))).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;
                        match serde_json::from_str::<ClientWsMessage>(text.as_str()) {
                            Ok(ClientWsMessage::Ping) => {
                                if send_ws_msg(&mut socket, &DaemonMessage::Pong).await.is_err() {
                                    break;
                                }
                            }
                            Ok(ClientWsMessage::Rpc(rpc)) => {
                                let resp = dispatch_command(&st.ctx, rpc, true).await;
                                if send_ws_msg(&mut socket, &DaemonMessage::Response(resp)).await.is_err() {
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_))) => {
                        idle_deadline = tokio::time::Instant::now() + WS_IDLE_TIMEOUT;
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }
}

async fn send_ws_msg(socket: &mut WebSocket, msg: &DaemonMessage) -> Result<(), axum::Error> {
    let text = serde_json::to_string(msg).unwrap_or_default();
    socket.send(Message::Text(text.into())).await
}

struct WsCountGuard(Arc<AtomicUsize>);
impl Drop for WsCountGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

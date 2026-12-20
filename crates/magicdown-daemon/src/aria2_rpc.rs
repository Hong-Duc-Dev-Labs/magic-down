//! Loopback-only, aria2-compatible JSON-RPC facade.
//!
//! Third-party aria2 clients (AriaNg, Motrix-style tools, scripts) talk to
//! `http://127.0.0.1:<port>/jsonrpc`. Requests are mapped onto `DownloadManager`
//! and the stable GID map in SQLite; no aria2 protocol types leak into the core.

use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use magicdown_core::DownloadManager;
use magicdown_protocol::{
    AddDownloadRequest, AppSettings, DownloadSnapshot, DownloadStatus, DownloadTaskKind,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::net::TcpListener;
use tokio::sync::{RwLock, mpsc, watch};
use tokio::task::JoinHandle;

const ARIA2_VERSION: &str = "1.37.0";
const UNAUTHORIZED_DELAY: Duration = Duration::from_secs(1);
const TOKEN_SECRET_KEY: &str = "aria2_rpc_token";

/// Runtime switch for the aria2 listener; sent from settings changes and token updates.
#[derive(Debug, Clone)]
pub enum Aria2Cmd {
    Settings { enabled: bool, port: u16 },
    Token(Option<String>),
}

#[derive(Clone)]
struct Aria2State {
    manager: Arc<DownloadManager>,
    token: Arc<RwLock<Option<String>>>,
}

enum CallFailure {
    Unauthorized,
    Rpc(RpcError),
}

#[derive(Debug, Clone)]
struct RpcError {
    code: i64,
    message: String,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct RpcCall {
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Live listener status exposed to the UI/CLI so the card never lies about a bind failure.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Aria2RuntimeStatus {
    pub listening: bool,
    pub port: u16,
    pub error: Option<String>,
}

/// Copyable handle used by IPC dispatch to reconfigure the listener without restarting the daemon.
#[derive(Clone)]
pub struct Aria2Ctl {
    tx: mpsc::UnboundedSender<Aria2Cmd>,
    status: Arc<std::sync::RwLock<Aria2RuntimeStatus>>,
}

impl Aria2Ctl {
    pub fn apply_settings(&self, enabled: bool, port: u16) {
        let _ = self.tx.send(Aria2Cmd::Settings { enabled, port });
    }

    pub fn set_token(&self, token: Option<String>) {
        let _ = self.tx.send(Aria2Cmd::Token(token));
    }

    pub fn status(&self) -> Aria2RuntimeStatus {
        self.status
            .read()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

}

struct ListenerHandle {
    port: u16,
    stop: watch::Sender<bool>,
    handle: JoinHandle<()>,
}

async fn stop_listener(listener: ListenerHandle) {
    let _ = listener.stop.send(true);
    let _ = listener.handle.await;
}

/// Binds a listener and starts serving. Errors are returned to the supervisor, never fatal.
async fn bind_and_serve(
    manager: Arc<DownloadManager>,
    token: Arc<RwLock<Option<String>>>,
    port: u16,
) -> Result<ListenerHandle, String> {
    let listener = TcpListener::bind(("127.0.0.1", port))
        .await
        .map_err(|e| format!("failed to bind 127.0.0.1:{port}: {e}"))?;
    tracing::info!("aria2 RPC listening on http://127.0.0.1:{port}/jsonrpc");
    let state = Aria2State { manager, token };
    let app = Router::new()
        .route(
            "/jsonrpc",
            post(handle_post).get(handle_get).options(handle_options),
        )
        .with_state(state);
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let handle = tokio::spawn(async move {
        let serve = axum::serve(listener, app).with_graceful_shutdown(async move {
            let _ = stop_rx.wait_for(|v| *v).await;
        });
        if let Err(e) = serve.await {
            tracing::warn!("aria2 RPC server exited: {e}");
        }
    });
    Ok(ListenerHandle {
        port,
        stop: stop_tx,
        handle,
    })
}

/// Spawns the aria2 supervisor: binds the new port *before* stopping a working listener and
/// keeps the old listener when a rebind fails. The listener never opens without a token.
pub fn spawn(
    manager: Arc<DownloadManager>,
    enabled: bool,
    port: u16,
    token: Option<String>,
    shutdown: watch::Receiver<bool>,
) -> (Aria2Ctl, JoinHandle<()>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<Aria2Cmd>();
    let status = Arc::new(std::sync::RwLock::new(Aria2RuntimeStatus {
        listening: false,
        port,
        error: None,
    }));
    let ctl = Aria2Ctl {
        tx,
        status: Arc::clone(&status),
    };
    let token_state = Arc::new(RwLock::new(token));
    let mut shutdown = shutdown;
    let handle = tokio::spawn(async move {
        let mut enabled = enabled;
        let mut port = port;
        let mut running: Option<ListenerHandle> = None;

        let publish = |running: &Option<ListenerHandle>, port: u16, error: Option<String>| {
            if let Ok(mut guard) = status.write() {
                *guard = Aria2RuntimeStatus {
                    listening: running.is_some(),
                    port: running.as_ref().map(|r| r.port).unwrap_or(port),
                    error,
                };
            }
        };

        if enabled {
            if token_state.read().await.is_none() {
                publish(&running, port, Some("token required before enabling aria2 RPC".into()));
            } else {
                match bind_and_serve(Arc::clone(&manager), Arc::clone(&token_state), port).await {
                    Ok(h) => {
                        running = Some(h);
                        publish(&running, port, None);
                    }
                    Err(e) => {
                        tracing::warn!("aria2 RPC disabled: {e}");
                        publish(&running, port, Some(e));
                    }
                }
            }
        } else {
            publish(&running, port, None);
        }

        loop {
            tokio::select! {
                biased;
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        break;
                    }
                }
                cmd = rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    match cmd {
                        Aria2Cmd::Token(t) => {
                            let had_token = t.is_some();
                            *token_state.write().await = t;
                            if !had_token {
                                // Never keep an unauthenticated HTTP surface alive.
                                if let Some(old) = running.take() {
                                    stop_listener(old).await;
                                }
                                publish(&running, port, Some("token required before enabling aria2 RPC".into()));
                            } else if enabled && running.is_none() {
                                match bind_and_serve(Arc::clone(&manager), Arc::clone(&token_state), port).await {
                                    Ok(h) => {
                                        running = Some(h);
                                        publish(&running, port, None);
                                    }
                                    Err(e) => publish(&running, port, Some(e)),
                                }
                            }
                        }
                        Aria2Cmd::Settings { enabled: next_enabled, port: next_port } => {
                            enabled = next_enabled;
                            port = next_port;
                            if !enabled {
                                if let Some(old) = running.take() {
                                    stop_listener(old).await;
                                }
                                publish(&running, port, None);
                            } else if running.as_ref().is_some_and(|r| r.port == port) {
                                publish(&running, port, None);
                            } else if token_state.read().await.is_none() {
                                if let Some(old) = running.take() {
                                    stop_listener(old).await;
                                }
                                publish(&running, port, Some("token required before enabling aria2 RPC".into()));
                            } else {
                                // Bind the new port first; only then retire the old listener.
                                match bind_and_serve(Arc::clone(&manager), Arc::clone(&token_state), port).await {
                                    Ok(new_listener) => {
                                        if let Some(old) = running.replace(new_listener) {
                                            stop_listener(old).await;
                                        }
                                        publish(&running, port, None);
                                    }
                                    Err(e) => {
                                        tracing::warn!("aria2 RPC rebind failed: {e}");
                                        publish(&running, port, Some(e));
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        if let Some(old) = running.take() {
            stop_listener(old).await;
        }
        publish(&running, port, None);
    });
    (ctl, handle)
}

/// Loads the DPAPI-protected aria2 token (if any).
pub async fn load_token(manager: &DownloadManager) -> Option<String> {
    manager
        .db()
        .load_secret(TOKEN_SECRET_KEY.to_string())
        .await
        .ok()
        .flatten()
}

/// Generates a 64-hex token (32 bytes).
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut bytes);
    hex::encode(bytes)
}

/// Persists a non-empty token; an empty value is a no-op (use [`clear_token`] to delete).
pub async fn save_token(manager: &DownloadManager, token: &str) -> Result<(), String> {
    let token = token.trim();
    if token.is_empty() {
        return Ok(());
    }
    manager
        .db()
        .save_secret(TOKEN_SECRET_KEY.to_string(), Some(token.to_string()))
        .await
        .map_err(|e| e.to_string())
}

/// Explicitly deletes the stored token.
pub async fn clear_token(manager: &DownloadManager) -> Result<(), String> {
    manager
        .db()
        .save_secret(TOKEN_SECRET_KEY.to_string(), None)
        .await
        .map_err(|e| e.to_string())
}

/// Returns the existing token or generates and persists one when the listener is being enabled.
pub async fn ensure_token(manager: &DownloadManager) -> Result<(String, bool), String> {
    if let Some(token) = load_token(manager).await {
        return Ok((token, false));
    }
    let token = generate_token();
    manager
        .db()
        .save_secret(TOKEN_SECRET_KEY.to_string(), Some(token.clone()))
        .await
        .map_err(|e| e.to_string())?;
    Ok((token, true))
}

fn unauthorized_response() -> Response {
    let mut resp = StatusCode::UNAUTHORIZED.into_response();
    resp.headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Basic"));
    add_cors(&mut resp);
    resp
}

fn add_cors(resp: &mut Response) {
    let h = resp.headers_mut();
    h.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("POST, GET, OPTIONS"),
    );
    h.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Content-Type, Authorization, Accept, Origin"),
    );
    h.insert(
        header::ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static("86400"),
    );
}

async fn handle_options(headers: HeaderMap) -> Response {
    let mut resp = StatusCode::NO_CONTENT.into_response();
    add_cors(&mut resp);
    // Echo the browser's requested header list so custom aria2 client headers pass preflight.
    if let Some(requested) = headers.get(header::ACCESS_CONTROL_REQUEST_HEADERS) {
        resp.headers_mut()
            .insert(header::ACCESS_CONTROL_ALLOW_HEADERS, requested.clone());
    }
    resp
}

fn rpc_ok_value(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err_value(id: Value, err: RpcError) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": err.code, "message": err.message },
    })
}

fn rpc_ok(id: Value, result: Value) -> Response {
    let mut resp = Json(rpc_ok_value(id, result)).into_response();
    add_cors(&mut resp);
    resp
}

fn rpc_err(id: Value, err: RpcError) -> Response {
    let mut resp = Json(rpc_err_value(id, err)).into_response();
    add_cors(&mut resp);
    resp
}

async fn handle_post(State(st): State<Aria2State>, body: String) -> Response {
    let trimmed = body.trim_start();
    if trimmed.starts_with('[') {
        let values: Vec<Value> = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                return rpc_err(Value::Null, RpcError::new(-32700, format!("parse error: {e}")));
            }
        };
        if values.is_empty() {
            return rpc_err(Value::Null, RpcError::new(-32600, "empty batch"));
        }
        let mut responses = Vec::with_capacity(values.len());
        for value in values {
            let call: RpcCall = match serde_json::from_value(value) {
                Ok(c) => c,
                Err(e) => {
                    responses.push(rpc_err_value(
                        Value::Null,
                        RpcError::new(-32600, format!("invalid request: {e}")),
                    ));
                    continue;
                }
            };
            let id = call.id.clone();
            match execute_single(&st, id.clone(), call.method, call.params).await {
                Ok(result) => responses.push(rpc_ok_value(id, result)),
                Err(CallFailure::Unauthorized) => return unauthorized_response(),
                Err(CallFailure::Rpc(err)) => responses.push(rpc_err_value(id, err)),
            }
        }
        let mut resp = Json(Value::Array(responses)).into_response();
        add_cors(&mut resp);
        return resp;
    }
    let call: RpcCall = match serde_json::from_str(&body) {
        Ok(c) => c,
        Err(e) => {
            return rpc_err(Value::Null, RpcError::new(-32700, format!("parse error: {e}")));
        }
    };
    execute_call(st, call.id, call.method, call.params).await
}

async fn handle_get(
    State(st): State<Aria2State>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(method) = q.get("method").cloned() else {
        return rpc_err(Value::Null, RpcError::new(-32600, "missing method"));
    };
    let params = match q.get("params") {
        Some(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(v) => v,
            Err(e) => return rpc_err(Value::Null, RpcError::new(-32700, format!("parse error: {e}"))),
        },
        None => Value::Array(Vec::new()),
    };
    let id = q
        .get("id")
        .map(|raw| serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.clone())))
        .unwrap_or(Value::Null);
    execute_call(st, id, method, params).await
}

async fn execute_call(st: Aria2State, id: Value, method: String, params: Value) -> Response {
    match execute_single(&st, id.clone(), method, params).await {
        Ok(result) => rpc_ok(id, result),
        Err(CallFailure::Unauthorized) => unauthorized_response(),
        Err(CallFailure::Rpc(err)) => rpc_err(id, err),
    }
}

async fn execute_single(
    st: &Aria2State,
    _id: Value,
    method: String,
    params: Value,
) -> Result<Value, CallFailure> {
    let mut params: Vec<Value> = match params {
        Value::Array(v) => v,
        Value::Null => Vec::new(),
        other => {
            return Err(CallFailure::Rpc(RpcError::new(
                -32602,
                format!("params must be an array, got {other}"),
            )));
        }
    };

    let required = st.token.read().await.clone();
    let outer_token = params
        .first()
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("token:"));
    if !authorize(&required, &method, &mut params) {
        tokio::time::sleep(UNAUTHORIZED_DELAY).await;
        return Err(CallFailure::Unauthorized);
    }
    // aria2 1.37 multicall carries the token per nested call; a legacy outer token is honored
    // and then nested tokens are optional, so both client shapes work.
    let nested_required = if outer_token {
        None
    } else {
        required.as_deref()
    };

    dispatch(&st.manager, &method, &params, nested_required)
        .await
        .map_err(CallFailure::Rpc)
}

/// Token auth: outer `token:` for normal calls; for `system.multicall` aria2 puts the token in
/// each nested call, so the batch is authorized when at least one nested token matches.
fn authorize(required: &Option<String>, method: &str, params: &mut Vec<Value>) -> bool {
    let Some(required) = required.as_deref() else {
        take_token(params);
        return true;
    };
    if let Some(provided) = take_token(params) {
        return constant_time_eq(required, &provided);
    }
    if method == "system.multicall" {
        return params
            .first()
            .and_then(Value::as_array)
            .is_some_and(|calls| {
                calls.iter().any(|call| {
                    nested_call(call)
                        .and_then(|(_, mut inner)| take_token(&mut inner))
                        .is_some_and(|token| constant_time_eq(required, &token))
                })
            });
    }
    false
}

/// Extracts `(methodName, params)` from an aria2 multicall entry object.
fn nested_call(call: &Value) -> Option<(&str, Vec<Value>)> {
    let obj = call.as_object()?;
    let method = obj.get("methodName")?.as_str()?;
    let params = obj
        .get("params")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    Some((method, params))
}

fn constant_time_eq(expected: &str, provided: &str) -> bool {
    let a = expected.as_bytes();
    let b = provided.as_bytes();
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

/// aria2 clients prepend `token:<secret>` as the first positional parameter.
fn take_token(params: &mut Vec<Value>) -> Option<String> {
    if params
        .first()
        .and_then(Value::as_str)
        .is_some_and(|s| s.starts_with("token:"))
    {
        let token = params.remove(0).as_str().map(|s| s[6..].to_string());
        return token;
    }
    None
}

async fn dispatch(
    manager: &Arc<DownloadManager>,
    method: &str,
    params: &[Value],
    required_token: Option<&str>,
) -> Result<Value, RpcError> {
    match method {
        "aria2.getVersion" => Ok(json!({
            "version": ARIA2_VERSION,
            "enabledFeatures": ["GZip", "HTTPS", "Message Digest"],
        })),
        "aria2.getGlobalStat" => global_stat(manager).await,
        "aria2.tellStatus" => tell_status(manager, params).await,
        "aria2.tellActive" => tell_active(manager, params).await,
        "aria2.tellWaiting" => tell_waiting(manager, params).await,
        "aria2.tellStopped" => tell_stopped(manager, params).await,
        "aria2.addUri" => add_uri(manager, params).await,
        "aria2.remove" | "aria2.forceRemove" => {
            let (gid, id) = resolve_gid(manager, params.first()).await?;
            manager
                .cancel(&id)
                .await
                .map_err(|e| RpcError::new(1, e.to_string()))?;
            Ok(json!(gid))
        }
        "aria2.pause" | "aria2.forcePause" => {
            let (gid, id) = resolve_gid(manager, params.first()).await?;
            manager
                .pause(&id)
                .await
                .map_err(|e| RpcError::new(1, e.to_string()))?;
            Ok(json!(gid))
        }
        "aria2.unpause" => {
            let (gid, id) = resolve_gid(manager, params.first()).await?;
            manager
                .resume(&id)
                .await
                .map_err(|e| RpcError::new(1, e.to_string()))?;
            Ok(json!(gid))
        }
        "aria2.pauseAll" => {
            manager.pause_all().await;
            Ok(json!("OK"))
        }
        "aria2.unpauseAll" => {
            manager.resume_all().await;
            Ok(json!("OK"))
        }
        "aria2.getGlobalOption" => global_option(manager).await,
        "aria2.changeGlobalOption" => change_global_option(manager, params).await,
        "aria2.getOption" => get_option(manager, params).await,
        "aria2.changeOption" => change_option(manager, params).await,
        "aria2.removeDownloadResult" => {
            let (_gid, id) = resolve_gid(manager, params.first()).await?;
            manager
                .purge_download_result(&id)
                .await
                .map_err(|e| RpcError::new(1, e.to_string()))?;
            Ok(json!("OK"))
        }
        "aria2.purgeDownloadResult" => {
            manager
                .purge_download_results()
                .await
                .map_err(|e| RpcError::new(1, e.to_string()))?;
            Ok(json!("OK"))
        }
        "system.multicall" => multicall(manager, params, required_token).await,
        "aria2.addTorrent" | "aria2.addMetalink" => Err(RpcError::new(
            1,
            format!("{method} is not supported by Magic Down"),
        )),
        "aria2.getPeers" | "aria2.getServers" | "aria2.getUris" | "aria2.getFiles" => {
            Err(RpcError::new(1, format!("{method} is not supported for HTTP downloads")))
        }
        "aria2.saveSession" | "aria2.shutdown" | "aria2.forceShutdown" => {
            Err(RpcError::new(1, format!("{method} is not supported by Magic Down")))
        }
        other => Err(RpcError::new(-32601, format!("unknown method: {other}"))),
    }
}

async fn multicall(
    manager: &Arc<DownloadManager>,
    params: &[Value],
    required_token: Option<&str>,
) -> Result<Value, RpcError> {
    let calls = params
        .first()
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::new(-32602, "system.multicall expects an array of calls"))?;
    let mut results = Vec::with_capacity(calls.len());
    for call in calls {
        let Some((method, mut inner_params)) = nested_call(call) else {
            results.push(json!({ "code": -32602, "message": "invalid multicall entry" }));
            continue;
        };
        let nested_token = take_token(&mut inner_params);
        if let Some(required) = required_token
            && !nested_token
                .as_deref()
                .is_some_and(|token| constant_time_eq(required, token))
        {
            results.push(json!({ "code": 29, "message": "Unauthorized" }));
            continue;
        }
        let method = method.to_string();
        match Box::pin(dispatch(
            manager,
            &method,
            &inner_params,
            required_token,
        ))
        .await
        {
            Ok(v) => results.push(json!([v])),
            Err(e) => results.push(json!({ "code": e.code, "message": e.message })),
        }
    }
    Ok(Value::Array(results))
}

async fn global_stat(manager: &Arc<DownloadManager>) -> Result<Value, RpcError> {
    let snap = manager.get_snapshot().await;
    let mut num_active = 0u32;
    let mut num_waiting = 0u32;
    let mut num_stopped = 0u32;
    for d in &snap.downloads {
        match aria2_status(d.status) {
            "active" => num_active += 1,
            "waiting" | "paused" => num_waiting += 1,
            "complete" | "error" | "removed" => num_stopped += 1,
            _ => {}
        }
    }
    Ok(json!({
        "downloadSpeed": snap.global_speed_bps.to_string(),
        "uploadSpeed": "0",
        "numActive": num_active.to_string(),
        "numWaiting": num_waiting.to_string(),
        "numStopped": num_stopped.to_string(),
        "numStoppedTotal": num_stopped.to_string(),
    }))
}

async fn tell_status(manager: &Arc<DownloadManager>, params: &[Value]) -> Result<Value, RpcError> {
    let (gid, id) = resolve_gid(manager, params.first()).await?;
    let snap = manager
        .snapshot_of(&id)
        .await
        .ok_or_else(|| RpcError::new(3, format!("GID {gid} not found")))?;
    let value = filter_status_keys(status_json(&gid, &snap), params.get(1).and_then(Value::as_array));
    Ok(value)
}

async fn tell_active(
    manager: &Arc<DownloadManager>,
    params: &[Value],
) -> Result<Value, RpcError> {
    let snap = manager.get_snapshot().await;
    let keys = params.first().and_then(Value::as_array);
    let mut out = Vec::new();
    for d in snap
        .downloads
        .iter()
        .filter(|d| aria2_status(d.status) == "active")
    {
        let gid = manager
            .aria2_gid(&d.id)
            .await
            .map_err(|e| RpcError::new(1, e.to_string()))?;
        out.push(filter_status_keys(status_json(&gid, d), keys));
    }
    Ok(Value::Array(out))
}

async fn tell_waiting(manager: &Arc<DownloadManager>, params: &[Value]) -> Result<Value, RpcError> {
    let offset = int_param(params, 0).unwrap_or(0);
    let num = int_param(params, 1).unwrap_or(i64::MAX).max(0) as usize;
    let its = list_by_status(manager, &["waiting", "paused"]).await?;
    Ok(Value::Array(slice(its, offset, num)))
}

async fn tell_stopped(manager: &Arc<DownloadManager>, params: &[Value]) -> Result<Value, RpcError> {
    let offset = int_param(params, 0).unwrap_or(0);
    let num = int_param(params, 1).unwrap_or(i64::MAX).max(0) as usize;
    let its = list_by_status(manager, &["complete", "error", "removed"]).await?;
    Ok(Value::Array(slice(its, offset, num)))
}

fn slice(items: Vec<Value>, offset: i64, num: usize) -> Vec<Value> {
    items.into_iter().skip(offset.max(0) as usize).take(num).collect()
}

async fn list_by_status(
    manager: &Arc<DownloadManager>,
    wanted: &[&str],
) -> Result<Vec<Value>, RpcError> {
    let mut snap = manager.get_snapshot().await.downloads;
    snap.sort_by_key(|d| d.created_at_ms);
    let mut out = Vec::new();
    for d in snap {
        if !wanted.contains(&aria2_status(d.status)) {
            continue;
        }
        let gid = manager
            .aria2_gid(&d.id)
            .await
            .map_err(|e| RpcError::new(1, e.to_string()))?;
        out.push(status_json(&gid, &d));
    }
    Ok(out)
}

async fn resolve_gid(
    manager: &Arc<DownloadManager>,
    value: Option<&Value>,
) -> Result<(String, String), RpcError> {
    let gid = value
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::new(-32602, "missing gid"))?
        .to_string();
    let id = manager
        .db()
        .aria2_lookup_gid(gid.clone())
        .await
        .map_err(|e| RpcError::new(1, e.to_string()))?
        .ok_or_else(|| RpcError::new(3, format!("GID {gid} not found")))?;
    Ok((gid, id))
}

async fn add_uri(manager: &Arc<DownloadManager>, params: &[Value]) -> Result<Value, RpcError> {
    let urls: Vec<String> = match params.first() {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect(),
        _ => return Err(RpcError::new(-32602, "missing url")),
    };
    let Some(url) = urls.into_iter().next() else {
        return Err(RpcError::new(-32602, "empty url list"));
    };
    let options = params.get(1).and_then(Value::as_object);

    let mut headers = BTreeMap::new();
    let mut referrer = None;
    let mut user_agent = None;
    if let Some(opts) = options {
        if let Some(raw) = opts.get("header") {
            let values: Vec<&str> = match raw {
                Value::Array(a) => a.iter().filter_map(Value::as_str).collect(),
                Value::String(s) => s.split('\n').collect(),
                _ => Vec::new(),
            };
            for line in values {
                if let Some((k, v)) = line.split_once(':') {
                    let (k, v) = (k.trim(), v.trim());
                    if !k.is_empty() && !v.is_empty() {
                        headers.insert(k.to_string(), v.to_string());
                    }
                }
            }
        }
        referrer = opt_str(opts, "referer").map(str::to_string);
        user_agent = opt_str(opts, "user-agent").map(str::to_string);
    }

    let connections = options
        .and_then(|o| opt_str(o, "split").or_else(|| opt_str(o, "max-connection-per-server")))
        .and_then(|s| s.parse::<u8>().ok())
        .map(|c| c.clamp(1, 32));
    let pause = options
        .and_then(|o| opt_str(o, "pause"))
        .is_some_and(|v| v.eq_ignore_ascii_case("true"));
    let expected_sha256 = options
        .and_then(|o| opt_str(o, "checksum"))
        .and_then(|s| {
            s.strip_prefix("sha-256=")
                .or_else(|| s.strip_prefix("sha-256:"))
                .map(|h| h.trim().to_string())
        })
        .filter(|h| h.len() == 64);
    let save_dir = options
        .and_then(|o| opt_str(o, "dir"))
        .filter(|d| !d.trim().is_empty())
        .map(std::path::PathBuf::from);
    let filename_hint = options
        .and_then(|o| opt_str(o, "out"))
        .filter(|f| !f.trim().is_empty())
        .map(str::to_string);

    let req = AddDownloadRequest {
        url,
        filename_hint,
        save_dir,
        capture: None,
        note: None,
        headers,
        cookies: None,
        referrer,
        user_agent,
        connections,
        category: None,
        start_immediately: !pause,
        confirm_in_ui: false,
        bulk_confirmed: false,
        task_kind: DownloadTaskKind::Http,
        expected_sha256,
        queue_id: None,
        client_profile: None,
    };
    let id = manager
        .add_download(req, false)
        .await
        .map_err(|e| RpcError::new(1, e.to_string()))?;
    let gid = manager
        .aria2_gid(&id)
        .await
        .map_err(|e| RpcError::new(1, e.to_string()))?;
    Ok(json!(gid))
}

async fn global_option(manager: &Arc<DownloadManager>) -> Result<Value, RpcError> {
    let settings = manager.settings().await;
    Ok(json!({
        "dir": settings.default_download_dir.to_string_lossy(),
        "max-concurrent-downloads": settings.max_concurrent_downloads.to_string(),
        "max-overall-download-limit": settings.global_speed_limit_bps.unwrap_or(0).to_string(),
        "split": settings.default_connections.to_string(),
        "continue": "true",
        "seed-ratio": "0.0",
    }))
}

async fn change_global_option(
    manager: &Arc<DownloadManager>,
    params: &[Value],
) -> Result<Value, RpcError> {
    let opts = params
        .first()
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::new(-32602, "missing options object"))?;
    let mut settings: AppSettings = manager.settings().await;
    if let Some(v) = opt_str(opts, "max-concurrent-downloads").and_then(|s| s.parse::<u8>().ok()) {
        settings.max_concurrent_downloads = v.clamp(1, 16);
    }
    if let Some(v) = opt_str(opts, "max-overall-download-limit")
        .and_then(|s| s.parse::<u64>().ok())
    {
        settings.global_speed_limit_bps = (v > 0).then_some(v);
    }
    if let Some(v) = opt_str(opts, "dir").filter(|d| !d.trim().is_empty()) {
        settings.default_download_dir = std::path::PathBuf::from(v);
    }
    if let Some(v) = opt_str(opts, "split").and_then(|s| s.parse::<u8>().ok()) {
        settings.default_connections = v.clamp(1, 32);
    }
    manager
        .update_settings(settings)
        .await
        .map_err(|e| RpcError::new(1, e.to_string()))?;
    Ok(json!("OK"))
}

async fn get_option(manager: &Arc<DownloadManager>, params: &[Value]) -> Result<Value, RpcError> {
    let (_, id) = resolve_gid(manager, params.first()).await?;
    let details = manager
        .get_download_details(&id)
        .await
        .map_err(|e| RpcError::new(3, e.to_string()))?;
    let header: Vec<String> = details
        .redacted_headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect();
    Ok(json!({
        "dir": details.snapshot.save_dir.to_string_lossy(),
        "out": details.snapshot.filename,
        "split": details.snapshot.connections.to_string(),
        "header": header,
    }))
}

async fn change_option(manager: &Arc<DownloadManager>, params: &[Value]) -> Result<Value, RpcError> {
    let (_, id) = resolve_gid(manager, params.first()).await?;
    let opts = params
        .get(1)
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::new(-32602, "missing options object"))?;
    if opts.is_empty() {
        return Ok(json!("OK"));
    }
    // URL/header edits for a live task are exposed through the native UpdateDownload command;
    // aria2's option names do not map cleanly, so reject instead of silently ignoring.
    let _ = id;
    Err(RpcError::new(
        1,
        "aria2.changeOption is not supported; use Magic Down's download editor",
    ))
}

fn aria2_status(status: DownloadStatus) -> &'static str {
    match status {
        DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging => "active",
        DownloadStatus::Queued => "waiting",
        DownloadStatus::Paused => "paused",
        DownloadStatus::Completed => "complete",
        DownloadStatus::Failed => "error",
        DownloadStatus::Cancelled => "removed",
    }
}

fn filter_status_keys(mut value: Value, keys: Option<&Vec<Value>>) -> Value {
    if let Some(keys) = keys
        && !keys.is_empty()
        && let Some(obj) = value.as_object_mut()
    {
        let keep: Vec<String> = keys
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        obj.retain(|k, _| keep.iter().any(|w| w == k));
    }
    value
}

/// Strips the Windows verbatim path prefix so aria2 clients see a portable absolute path.
fn display_path(p: &std::path::Path) -> String {
    let raw = p.to_string_lossy().to_string();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

fn status_json(gid: &str, d: &DownloadSnapshot) -> Value {
    let path = d.save_dir.join(&d.filename);
    let total = d.total_bytes.unwrap_or(0);
    let connections = d
        .segments
        .iter()
        .filter(|s| matches!(s.state, magicdown_protocol::SegmentState::Active))
        .count();
    let mut obj = Map::new();
    obj.insert("gid".into(), json!(gid));
    obj.insert("status".into(), json!(aria2_status(d.status)));
    obj.insert("totalLength".into(), json!(total.to_string()));
    obj.insert("completedLength".into(), json!(d.downloaded_bytes.to_string()));
    obj.insert("uploadLength".into(), json!("0"));
    obj.insert("downloadSpeed".into(), json!(d.speed_bps.to_string()));
    obj.insert("uploadSpeed".into(), json!("0"));
    obj.insert("connections".into(), json!(connections.to_string()));
    obj.insert("dir".into(), json!(display_path(&d.save_dir)));
    obj.insert("bitfield".into(), json!(""));
    obj.insert("numPieces".into(), json!("1"));
    obj.insert("pieceLength".into(), json!("1048576"));
    obj.insert("verifiedLength".into(), json!("0"));
    obj.insert("verifyIntegrityPending".into(), json!("false"));
    obj.insert(
        "files".into(),
        json!([{
            "index": "1",
            "path": display_path(&path),
            "length": total.to_string(),
            "completedLength": d.downloaded_bytes.to_string(),
            "selected": "true",
            "uris": [{ "uri": d.url, "status": "used" }],
        }]),
    );
    if d.status == DownloadStatus::Failed {
        obj.insert("errorCode".into(), json!("1"));
        obj.insert(
            "errorMessage".into(),
            json!(d.error.clone().unwrap_or_else(|| "download failed".into())),
        );
    }
    Value::Object(obj)
}

fn opt_str<'a>(opts: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    opts.get(key).and_then(Value::as_str)
}

fn int_param(params: &[Value], index: usize) -> Option<i64> {
    params.get(index).and_then(|v| match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.parse().ok(),
        _ => None,
    })
}

/// Convenience for settings cards: the endpoint shown to users.
pub fn endpoint(port: u16) -> String {
    format!("http://127.0.0.1:{port}/jsonrpc")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_strip_and_constant_time_compare() {
        let mut params = vec![json!("token:abc"), json!("gid")];
        assert_eq!(take_token(&mut params).as_deref(), Some("abc"));
        assert_eq!(params, vec![json!("gid")]);
        assert!(take_token(&mut params).is_none());
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secreT"));
        assert!(!constant_time_eq("secret", "secret "));
    }

    #[test]
    fn status_mapping_matches_aria2_vocabulary() {
        assert_eq!(aria2_status(DownloadStatus::Downloading), "active");
        assert_eq!(aria2_status(DownloadStatus::Queued), "waiting");
        assert_eq!(aria2_status(DownloadStatus::Paused), "paused");
        assert_eq!(aria2_status(DownloadStatus::Completed), "complete");
        assert_eq!(aria2_status(DownloadStatus::Failed), "error");
        assert_eq!(aria2_status(DownloadStatus::Cancelled), "removed");
    }

    #[test]
    fn status_json_uses_absolute_path_and_string_lengths() {
        let d = DownloadSnapshot {
            id: "dl".into(),
            url: "https://example.com/a.bin".into(),
            filename: "a.bin".into(),
            save_dir: std::path::PathBuf::from(r"C:\Downloads"),
            category: magicdown_protocol::DownloadCategory::Other,
            task_kind: DownloadTaskKind::Http,
            status: DownloadStatus::Downloading,
            total_bytes: Some(100),
            downloaded_bytes: 40,
            allocating_bytes: None,
            speed_bps: 10,
            eta_secs: Some(6),
            supports_range: true,
            connections: 2,
            connections_effective: 2,
            connections_clamped_by_host_cap: false,
            segments: Vec::new(),
            error: None,
            expected_sha256: None,
            actual_sha256: None,
            queue_id: "main".into(),
            client_profile: None,
            note: None,
            created_at_ms: 0,
            updated_at_ms: 0,
        };
        let v = status_json("abc", &d);
        assert_eq!(v["gid"], "abc");
        assert_eq!(v["totalLength"], "100");
        assert_eq!(v["completedLength"], "40");
        assert_eq!(v["files"][0]["path"], r"C:\Downloads\a.bin");
        assert_eq!(v["files"][0]["uris"][0]["uri"], "https://example.com/a.bin");
    }
}

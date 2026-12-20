//! End-to-end aria2 JSON-RPC tests against `magicdown-testserver`.
//!
//! The daemon crate is a binary-only crate, so the module is included directly;
//! this keeps the test on the real handler, manager, SQLite GID map and listener.

#[path = "../src/aria2_rpc.rs"]
mod aria2_rpc;

use magicdown_core::DownloadManager;
use magicdown_testserver::{TestServerConfig, start_http_test_server};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

fn temp_dir(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "magicdown-aria2-{label}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn free_port() -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    listener.local_addr().unwrap().port()
}

async fn wait_port(port: u16) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
            return;
        }
        assert!(Instant::now() < deadline, "aria2 listener did not bind port {port}");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn port_closed(port: u16) -> bool {
    tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err()
}

async fn wait_ready(client: &reqwest::Client, url: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if client
            .post(url)
            .json(&json!({"jsonrpc":"2.0","id":"ping","method":"aria2.getVersion","params":[]}))
            .send()
            .await
            .is_ok()
        {
            return;
        }
        assert!(Instant::now() < deadline, "aria2 listener did not start");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn rpc(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: Value,
) -> (StatusCode, Value) {
    let resp = client
        .post(url)
        .json(&json!({"jsonrpc":"2.0","id":"t","method":method,"params":params}))
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let body = resp.json::<Value>().await.unwrap_or(Value::Null);
    (status, body)
}

use reqwest::StatusCode;

#[tokio::test]
async fn aria2_facade_adduri_status_auth_cors_and_lifecycle() {
    let dir = temp_dir("e2e");
    let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
    {
        let mut settings = manager.settings().await;
        settings.default_download_dir = dir.clone();
        settings.allow_local_network_downloads = true;
        settings.max_concurrent_downloads = 4;
        manager.update_settings(settings).await.unwrap();
    }

    // Primary payload (1 MiB) served with range support.
    let payload = Arc::new(
        (0..1024 * 1024u32)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<u8>>(),
    );
    let (addr, _stats, server) = start_http_test_server(TestServerConfig {
        payload: Arc::clone(&payload),
        ..Default::default()
    })
    .await;

    // Secondary slow payload to observe pause/unpause deterministically.
    let slow_payload = Arc::new(vec![7u8; 512 * 1024]);
    let (slow_addr, _slow_stats, slow_server) = start_http_test_server(TestServerConfig {
        payload: Arc::clone(&slow_payload),
        per_request_delay_ms: 400,
        ..Default::default()
    })
    .await;

    let port = free_port().await;
    let token = "s3cr3t-token";
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_ctl, server_task) = aria2_rpc::spawn(
        Arc::clone(&manager),
        true,
        port,
        Some(token.to_string()),
        shutdown_rx,
    );
    let url = format!("http://127.0.0.1:{port}/jsonrpc");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    wait_ready(&client, &url).await;

    // --- 401 after ~1s delay on a missing/wrong token -------------------------
    let started = Instant::now();
    let (status, _) = rpc(&client, &url, "aria2.getVersion", json!(["token:wrong"])).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(
        elapsed >= Duration::from_millis(900),
        "bad-token rejection must be delayed, got {elapsed:?}"
    );
    let (status, _) = rpc(&client, &url, "aria2.getVersion", json!([])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // --- CORS preflight --------------------------------------------------------
    let preflight = client
        .request(reqwest::Method::OPTIONS, &url)
        .header("Origin", "http://ariang.local")
        .header("Access-Control-Request-Method", "POST")
        .header("Access-Control-Request-Headers", "content-type")
        .send()
        .await
        .unwrap();
    assert_eq!(preflight.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        preflight
            .headers()
            .get("access-control-allow-origin")
            .unwrap(),
        "*"
    );

    // --- addUri -> tellStatus -> complete -------------------------------------
    let file_url = format!("http://{addr}/file.bin");
    let (_, add) = rpc(
        &client,
        &url,
        "aria2.addUri",
        json!([
            format!("token:{token}"),
            [file_url],
            {"dir": dir.to_string_lossy(), "out": "aria2.bin", "split": "8"}
        ]),
    )
    .await;
    let gid = add["result"].as_str().expect("addUri gid").to_string();
    assert_eq!(gid.len(), 16);
    assert!(gid.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));

    #[allow(unused_assignments)]
    let mut last = Value::Null;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (s, status) = rpc(
            &client,
            &url,
            "aria2.tellStatus",
            json!([format!("token:{token}"), gid]),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(status["result"]["gid"], gid, "GID must stay stable");
        last = status["result"].clone();
        if last["status"] == "complete" {
            break;
        }
        assert_eq!(last["status"], "active", "unexpected status: {last}");
        assert!(Instant::now() < deadline, "download did not complete: {last}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(last["totalLength"], payload.len().to_string());
    assert_eq!(last["completedLength"], payload.len().to_string());
    assert_eq!(
        last["files"][0]["path"].as_str().unwrap(),
        std::fs::canonicalize(dir.join("aria2.bin"))
            .unwrap()
            .to_string_lossy()
            .strip_prefix(r"\\?\")
            .unwrap_or_default()
    );
    let on_disk = std::fs::read(dir.join("aria2.bin")).unwrap();
    assert_eq!(on_disk, *payload);

    // --- getGlobalStat / list surfaces ---------------------------------------
    let (_, stat) = rpc(
        &client,
        &url,
        "aria2.getGlobalStat",
        json!([format!("token:{token}")]),
    )
    .await;
    assert!(stat["result"]["numStopped"].as_str().is_some());
    let (_, stopped) = rpc(
        &client,
        &url,
        "aria2.tellStopped",
        json!([format!("token:{token}"), 0, 10]),
    )
    .await;
    assert!(stopped["result"].as_array().unwrap().iter().any(|d| d["gid"] == gid));

    // --- pause / unpause ------------------------------------------------------
    let slow_url = format!("http://{slow_addr}/file.bin");
    let (_, add_slow) = rpc(
        &client,
        &url,
        "aria2.addUri",
        json!([
            format!("token:{token}"),
            [slow_url],
            {"dir": dir.to_string_lossy(), "out": "slow.bin", "split": "2"}
        ]),
    )
    .await;
    let slow_gid = add_slow["result"].as_str().unwrap().to_string();
    let (_, paused) = rpc(
        &client,
        &url,
        "aria2.pause",
        json!([format!("token:{token}"), slow_gid]),
    )
    .await;
    assert_eq!(paused["result"], slow_gid);
    let (_, slow_status) = rpc(
        &client,
        &url,
        "aria2.tellStatus",
        json!([format!("token:{token}"), slow_gid]),
    )
    .await;
    assert_eq!(slow_status["result"]["status"], "paused");

    let (_, unpaused) = rpc(
        &client,
        &url,
        "aria2.unpause",
        json!([format!("token:{token}"), slow_gid]),
    )
    .await;
    assert_eq!(unpaused["result"], slow_gid);

    // --- purgeDownloadResult drops the mapping --------------------------------
    let (_, purged) = rpc(
        &client,
        &url,
        "aria2.purgeDownloadResult",
        json!([format!("token:{token}")]),
    )
    .await;
    assert_eq!(purged["result"], "OK");
    let (_, gone) = rpc(
        &client,
        &url,
        "aria2.tellStatus",
        json!([format!("token:{token}"), gid]),
    )
    .await;
    assert_eq!(gone["error"]["code"], 3);
    let (_, stopped_after) = rpc(
        &client,
        &url,
        "aria2.tellStopped",
        json!([format!("token:{token}"), 0, 100]),
    )
    .await;
    assert!(
        stopped_after["result"].as_array().unwrap().is_empty(),
        "purged results must disappear from tellStopped: {stopped_after}"
    );
    let (_, stat_after) = rpc(
        &client,
        &url,
        "aria2.getGlobalStat",
        json!([format!("token:{token}")]),
    )
    .await;
    assert_eq!(stat_after["result"]["numStopped"], "0");

    // Cancel the still-running slow download before teardown.
    let _ = rpc(
        &client,
        &url,
        "aria2.forceRemove",
        json!([format!("token:{token}"), slow_gid]),
    )
    .await;

    let _ = shutdown_tx.send(true);
    let _ = server_task.await;
    manager.shutdown().await;
    server.abort();
    slow_server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn aria2_system_multicall_spec_shape_errors_and_batch_body() {
    let dir = temp_dir("mc");
    let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
    let port = free_port().await;
    let token = "s3cr3t";
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_ctl, server_task) = aria2_rpc::spawn(
        Arc::clone(&manager),
        true,
        port,
        Some(token.to_string()),
        shutdown_rx,
    );
    let url = format!("http://127.0.0.1:{port}/jsonrpc");
    let client = reqwest::Client::new();
    wait_port(port).await;

    // aria2 1.37 wire shape: one array of { methodName, params } objects, token in each nested call.
    let spec_batch = json!([[
        {"methodName": "aria2.getVersion", "params": [format!("token:{token}")]},
        {"methodName": "aria2.addTorrent", "params": [format!("token:{token}"), "dGVzdA=="]}
    ]]);
    let (status, body) = rpc(&client, &url, "system.multicall", spec_batch).await;
    assert_eq!(status, StatusCode::OK);
    let results = body["result"].as_array().expect("multicall result array");
    assert_eq!(results[0][0]["version"], "1.37.0");
    assert_eq!(results[1]["code"], 1);

    // A spec-compliant batch without any nested token is rejected at HTTP level.
    let (status, _) = rpc(
        &client,
        &url,
        "system.multicall",
        json!([[
            {"methodName": "aria2.getVersion", "params": []}
        ]]),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // Mixed tokens: only the unauthorized entry fails, the batch stays usable.
    let (status, body) = rpc(
        &client,
        &url,
        "system.multicall",
        json!([[
            {"methodName": "aria2.getVersion", "params": ["token:wrong"]},
            {"methodName": "aria2.getVersion", "params": [format!("token:{token}")]}
        ]]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let results = body["result"].as_array().unwrap();
    assert_eq!(results[0]["code"], 29);
    assert_eq!(results[1][0]["version"], "1.37.0");

    // JSON-RPC batch body (array of requests) is answered with an array.
    let batch = json!([
        {"jsonrpc":"2.0","id":"a","method":"aria2.getVersion","params":[format!("token:{token}")]},
        {"jsonrpc":"2.0","id":"b","method":"aria2.getGlobalStat","params":[format!("token:{token}")]}
    ]);
    let resp = client.post(&url).json(&batch).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let body: Value = resp.json().await.unwrap();
    let arr = body.as_array().expect("batch response array");
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["id"], "a");
    assert_eq!(arr[0]["result"]["version"], "1.37.0");
    assert_eq!(arr[1]["id"], "b");

    let (_, unknown) = rpc(
        &client,
        &url,
        "aria2.notARealMethod",
        json!([format!("token:{token}")]),
    )
    .await;
    assert_eq!(unknown["error"]["code"], -32601);

    let _ = shutdown_tx.send(true);
    let _ = server_task.await;
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn aria2_endpoint_requires_token_and_reports_listener_state() {
    let dir = temp_dir("token-state");
    let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
    let port_a = free_port().await;
    let port_b = free_port().await;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (ctl, server_task) =
        aria2_rpc::spawn(Arc::clone(&manager), true, port_a, None, shutdown_rx);
    tokio::time::sleep(Duration::from_millis(150)).await;

    // M3: enabled without a token must not open the HTTP write surface.
    assert!(port_closed(port_a).await, "listener opened without a token");
    let status = ctl.status();
    assert!(!status.listening);
    assert!(
        status.error.as_deref().unwrap_or("").contains("token"),
        "status must explain the refusal: {status:?}"
    );

    // Supplying a token opens it.
    ctl.set_token(Some("tok".into()));
    wait_port(port_a).await;
    assert!(ctl.status().listening);

    // M6: a failing rebind keeps the old listener alive and reports the error.
    let blocker = std::net::TcpListener::bind(("127.0.0.1", port_b)).unwrap();
    ctl.apply_settings(true, port_b);
    tokio::time::sleep(Duration::from_millis(250)).await;
    let status = ctl.status();
    assert!(status.listening, "old listener must stay bound: {status:?}");
    assert_eq!(status.port, port_a);
    assert!(status.error.is_some(), "bind failure must be reported");
    assert!(!port_closed(port_a).await, "old port must still accept connections");

    // Releasing the port allows a successful rebind; the old listener is retired.
    drop(blocker);
    ctl.apply_settings(true, port_b);
    wait_port(port_b).await;
    assert!(port_closed(port_a).await, "old listener must be stopped");
    let status = ctl.status();
    assert!(status.listening);
    assert_eq!(status.port, port_b);
    assert!(status.error.is_none());

    // Disabling stops the listener.
    ctl.apply_settings(false, port_b);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(port_closed(port_b).await);
    assert!(!ctl.status().listening);

    let _ = shutdown_tx.send(true);
    let _ = server_task.await;
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn aria2_empty_token_keeps_secret_and_clear_is_explicit() {
    let dir = temp_dir("token-save");
    let manager = DownloadManager::new(dir.join("test.db"), None).await.unwrap();

    aria2_rpc::save_token(&manager, "abc").await.unwrap();
    // Empty input is a no-op, never a silent delete.
    aria2_rpc::save_token(&manager, "").await.unwrap();
    assert_eq!(aria2_rpc::load_token(&manager).await.as_deref(), Some("abc"));
    aria2_rpc::save_token(&manager, "   ").await.unwrap();
    assert_eq!(aria2_rpc::load_token(&manager).await.as_deref(), Some("abc"));

    aria2_rpc::clear_token(&manager).await.unwrap();
    assert!(aria2_rpc::load_token(&manager).await.is_none());

    // load_token -> spawn wiring: a stored token protects the endpoint from the first request.
    aria2_rpc::save_token(&manager, "wired").await.unwrap();
    let token = aria2_rpc::load_token(&manager).await;
    let port = free_port().await;
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (_ctl, server_task) =
        aria2_rpc::spawn(Arc::clone(&manager), true, port, token, shutdown_rx);
    wait_port(port).await;
    let url = format!("http://127.0.0.1:{port}/jsonrpc");
    let client = reqwest::Client::new();
    let (status, _) = rpc(&client, &url, "aria2.getVersion", json!([])).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, body) = rpc(
        &client,
        &url,
        "aria2.getVersion",
        json!(["token:wired"]),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["result"]["version"], "1.37.0");

    let _ = shutdown_tx.send(true);
    let _ = server_task.await;
    manager.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

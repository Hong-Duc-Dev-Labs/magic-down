//! Phase 3: fingerprint-profile header parity and one-shot 403 retry.

use magicdown_core::DownloadManager;
use magicdown_protocol::{AddDownloadRequest, AppSettings, DownloadStatus, DownloadTaskKind};
use magicdown_testserver::{TestServerConfig, start_http_test_server};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("magicdown-tls-{label}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn manager(dir: &Path, profile: &str) -> Arc<DownloadManager> {
    let mgr = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
    let mut s = AppSettings::default();
    s.default_download_dir = dir.join("downloads");
    s.allow_local_network_downloads = true;
    s.default_connections = 4;
    s.default_client_profile = profile.to_string();
    mgr.update_settings(s).await.unwrap();
    mgr
}

fn req(url: String, filename: &str) -> AddDownloadRequest {
    AddDownloadRequest {
        url,
        filename_hint: Some(filename.into()),
        save_dir: None,
        capture: None,
        note: None,
        headers: Default::default(),
        cookies: None,
        referrer: None,
        user_agent: None,
        connections: Some(4),
        category: None,
        start_immediately: true,
        confirm_in_ui: false,
        bulk_confirmed: false,
        task_kind: DownloadTaskKind::Http,
        expected_sha256: None,
        queue_id: None,
        client_profile: None,
    }
}

async fn wait_done(mgr: &DownloadManager, id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let snap = mgr.snapshot_of(id).await.unwrap();
        if snap.status == DownloadStatus::Completed {
            return;
        }
        if snap.status == DownloadStatus::Failed {
            panic!("download failed: {:?}", snap.error);
        }
        assert!(tokio::time::Instant::now() < deadline, "download timed out");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
}

fn headers_snapshot(stats: &magicdown_testserver::TestServerStats) -> Vec<(String, String)> {
    stats
        .captured_headers
        .try_lock()
        .map(|g| g.clone())
        .unwrap_or_default()
}

#[tokio::test]
async fn chrome_profile_sends_browser_consistent_headers_and_persists() {
    let dir = temp_dir("headers");
    let mgr = manager(&dir, "chrome-131-windows").await;
    let payload = Arc::new(vec![5u8; 512 * 1024]);
    let (addr, stats, server) = start_http_test_server(TestServerConfig {
        payload,
        supports_range: true,
        required_user_agent_contains: Some("Chrome/131".into()),
        ..Default::default()
    })
    .await;

    let mut add = req(format!("http://{addr}/file.bin"), "hdr.bin");
    add.client_profile = Some("chrome-131-windows".into());
    let id = mgr.add_download(add, false).await.unwrap();
    wait_done(&mgr, &id).await;

    let captured = headers_snapshot(&stats);
    let ua = captured
        .iter()
        .find(|(k, _)| k == "user-agent")
        .map(|(_, v)| v.clone())
        .expect("user-agent header");
    assert!(ua.contains("Chrome/131.0.0.0"), "UA: {ua}");
    let sec_ch_ua = captured
        .iter()
        .find(|(k, _)| k == "sec-ch-ua")
        .map(|(_, v)| v.clone())
        .expect("sec-ch-ua header");
    assert!(sec_ch_ua.contains("Google Chrome"), "sec-ch-ua: {sec_ch_ua}");
    let platform = captured
        .iter()
        .find(|(k, _)| k == "sec-ch-ua-platform")
        .map(|(_, v)| v.clone())
        .expect("sec-ch-ua-platform header");
    assert_eq!(platform, "\"Windows\"");
    let lang = captured
        .iter()
        .find(|(k, _)| k == "accept-language")
        .map(|(_, v)| v.clone())
        .expect("accept-language header");
    assert!(lang.starts_with("en-US"));

    // Profile round-trips DB -> snapshot (fresh manager reads the same DB).
    let snap = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(snap.client_profile.as_deref(), Some("chrome-131-windows"));
    drop(mgr);
    let reopened = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
    let snap = reopened.snapshot_of(&id).await.unwrap();
    assert_eq!(snap.client_profile.as_deref(), Some("chrome-131-windows"));

    reopened.shutdown().await;
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn default_profile_403_retries_once_with_next_browser_and_learns_host() {
    let dir = temp_dir("retry");
    let mgr = manager(&dir, "chrome-131-windows").await;
    let payload = Arc::new(vec![11u8; 512 * 1024]);
    // Chrome UAs are blocked; Firefox succeeds.
    let (addr, stats, server) = start_http_test_server(TestServerConfig {
        payload,
        supports_range: true,
        required_user_agent_contains: Some("Firefox/".into()),
        ..Default::default()
    })
    .await;

    // Seed an adaptively learned cap that profile learning must not clobber.
    mgr.db()
        .upsert_host_capability("127.0.0.1".into(), 2, Some(true), None, 1)
        .await
        .unwrap();

    let id = mgr
        .add_download(req(format!("http://{addr}/file.bin"), "retry.bin"), false)
        .await
        .unwrap();
    wait_done(&mgr, &id).await;

    let captured = headers_snapshot(&stats);
    assert!(
        captured
            .iter()
            .any(|(k, v)| k == "user-agent" && v.contains("Chrome/131")),
        "first attempt must use the default Chrome profile"
    );
    assert!(
        captured
            .iter()
            .any(|(k, v)| k == "user-agent" && v.contains("Firefox/133")),
        "retry must switch to Firefox"
    );
    // The winning profile is remembered per host.
    let cap = mgr
        .db()
        .load_host_capability("127.0.0.1".into())
        .await
        .unwrap()
        .expect("host capability row");
    assert_eq!(
        cap.client_profile.as_deref(),
        Some("firefox-133-windows"),
        "winning profile must be remembered per host"
    );
    assert_eq!(
        cap.max_connections, 2,
        "profile learning must preserve the learned connection cap"
    );
    let won = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(
        won.client_profile.as_deref(),
        Some("firefox-133-windows"),
        "snapshot must surface the profile actually used"
    );

    // A second download to the same host resolves Firefox first (no Chrome UA on new requests).
    let before = captured.len();
    let id2 = mgr
        .add_download(req(format!("http://{addr}/file.bin"), "retry2.bin"), false)
        .await
        .unwrap();
    wait_done(&mgr, &id2).await;
    let captured2 = headers_snapshot(&stats);
    let new_headers = &captured2[before.min(captured2.len())..];
    assert!(
        new_headers
            .iter()
            .any(|(k, v)| k == "user-agent" && v.contains("Firefox/133")),
        "remembered host profile must be used first"
    );
    assert!(
        !new_headers
            .iter()
            .any(|(k, v)| k == "user-agent" && v.contains("Chrome/131")),
        "remembered host profile must avoid the blocked Chrome UA"
    );

    mgr.shutdown().await;
    server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

async fn wait_failed(mgr: &DownloadManager, id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snap = mgr.snapshot_of(id).await.unwrap();
        if snap.status == DownloadStatus::Failed {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "download did not fail terminally: {:?}",
            snap.status
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn wait_partial_for(mgr: &DownloadManager, id: &str, min: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let snap = mgr.snapshot_of(id).await.unwrap();
        if snap.downloaded_bytes >= min {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "no partial progress");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn hanging_server() -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let Ok((socket, _)) = listener.accept().await else {
            return;
        };
        // Hold the connection open without answering until the test aborts this task.
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(socket);
    });
    (addr, handle)
}

#[tokio::test]
async fn all_profiles_403_fails_terminally_on_probe_spawn_and_edit() {
    let dir = temp_dir("all-403");
    let mgr = manager(&dir, "chrome-131-windows").await;
    // One slot makes permit release observable: the next download would hang otherwise.
    let mut settings = mgr.settings().await;
    settings.max_concurrent_downloads = 1;
    mgr.update_settings(settings).await.unwrap();
    let good_payload = Arc::new(vec![2u8; 256 * 1024]);
    let (good_addr, _, good_server) = start_http_test_server(TestServerConfig {
        payload: Arc::clone(&good_payload),
        supports_range: true,
        ..Default::default()
    })
    .await;
    // Every browser profile is blocked.
    let (blocked_addr, _, blocked_server) = start_http_test_server(TestServerConfig {
        payload: Arc::new(vec![1u8; 256 * 1024]),
        supports_range: true,
        required_user_agent_contains: Some("NoSuchBrowser/9".into()),
        ..Default::default()
    })
    .await;
    let blocked_url = format!("http://{blocked_addr}/file.bin");

    // Preview path: bounded retry, terminal error quickly.
    let started = std::time::Instant::now();
    let preview = mgr
        .probe_url_with_policy(
            &blocked_url,
            &magicdown_core::AuthContext::default(),
            None,
            Some(true),
        )
        .await;
    assert!(preview.is_err(), "all-403 preview must fail");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "retry loop must be bounded"
    );

    // Spawn path: terminal Failed and the semaphore permit is released.
    let spawn_started = std::time::Instant::now();
    let blocked_id = mgr
        .add_download(req(blocked_url.clone(), "blocked.bin"), false)
        .await
        .unwrap();
    wait_failed(&mgr, &blocked_id).await;
    assert!(spawn_started.elapsed() < Duration::from_secs(15));
    assert_eq!(
        mgr.get_snapshot().await.active_count,
        0,
        "terminal all-403 failure must release the active slot"
    );
    let error = mgr
        .snapshot_of(&blocked_id)
        .await
        .unwrap()
        .error
        .unwrap_or_default();
    assert!(error.contains("HTTP 403"), "friendly 403 error: {error}");
    assert!(
        !error.contains("http status error"),
        "raw probe error must not leak: {error}"
    );
    let good_payload_for_check = Arc::clone(&good_payload);
    let good_id = mgr
        .add_download(
            req(format!("http://{good_addr}/file.bin"), "after.bin"),
            false,
        )
        .await
        .unwrap();
    wait_done(&mgr, &good_id).await;
    assert_eq!(
        std::fs::read(dir.join("downloads").join("after.bin")).unwrap(),
        *good_payload_for_check
    );

    // Edit path: a partial download refuses the all-403 URL quickly and keeps running.
    let slow_payload = Arc::new(vec![3u8; 8 * 1024 * 1024]);
    let (slow_addr, _, slow_server) = start_http_test_server(TestServerConfig {
        payload: slow_payload,
        supports_range: true,
        body_chunk_delay_ms: 20,
        ..Default::default()
    })
    .await;
    let slow_id = mgr
        .add_download(
            req(format!("http://{slow_addr}/file.bin"), "slow.bin"),
            false,
        )
        .await
        .unwrap();
    wait_partial_for(&mgr, &slow_id, 64 * 1024).await;
    let before = mgr.snapshot_of(&slow_id).await.unwrap();
    let edit_started = std::time::Instant::now();
    let refused = mgr
        .update_download(magicdown_protocol::UpdateDownloadRequest {
            id: slow_id.clone(),
            url: Some(blocked_url),
            headers: None,
            clear_headers: false,
            user_agent: None,
            referrer: None,
            cookies: None,
            proxy: None,
            reset_progress: false,
            client_profile: None,
        })
        .await;
    assert!(refused.is_err(), "all-403 edit must fail");
    assert!(edit_started.elapsed() < Duration::from_secs(10));
    let after = mgr.snapshot_of(&slow_id).await.unwrap();
    assert_eq!(after.url, before.url);
    assert!(
        after.downloaded_bytes >= before.downloaded_bytes && after.downloaded_bytes > 0
    );

    let _ = mgr.cancel(&slow_id).await;
    mgr.shutdown().await;
    good_server.abort();
    blocked_server.abort();
    slow_server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

async fn seed_auth(mgr: &DownloadManager, id: &str) {
    assert!(mgr.db().load_auth(id.to_string()).await.unwrap().is_some());
}

#[tokio::test]
async fn cancel_during_edit_probe_stays_cancelled_and_keeps_auth_purged() {
    let dir = temp_dir("cancel-probe");
    let mgr = manager(&dir, "chrome-131-windows").await;
    let (slow_addr, _, slow_server) = start_http_test_server(TestServerConfig {
        payload: Arc::new(vec![9u8; 8 * 1024 * 1024]),
        supports_range: true,
        body_chunk_delay_ms: 20,
        ..Default::default()
    })
    .await;
    let mut add = req(format!("http://{slow_addr}/file.bin"), "cancel.bin");
    add.cookies = Some("sid=abc".into());
    add.user_agent = Some("UA/1".into());
    let id = mgr.add_download(add, false).await.unwrap();
    wait_partial_for(&mgr, &id, 64 * 1024).await;
    seed_auth(&mgr, &id).await;

    let (hang_addr, hang_task) = hanging_server().await;
    let mgr_edit = Arc::clone(&mgr);
    let edit_id = id.clone();
    let edit = tokio::spawn(async move {
        mgr_edit
            .update_download(magicdown_protocol::UpdateDownloadRequest {
                id: edit_id,
                url: Some(format!("http://{hang_addr}/file.bin")),
                headers: None,
                clear_headers: false,
                user_agent: None,
                referrer: None,
                cookies: None,
                proxy: None,
                reset_progress: false,
                client_profile: None,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    mgr.cancel(&id).await.unwrap();
    hang_task.abort();
    let result = edit.await.unwrap();
    assert!(result.is_ok(), "cancel during probe must not surface an edit error");
    let snap = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(snap.status, DownloadStatus::Cancelled);
    assert_eq!(snap.url, format!("http://{slow_addr}/file.bin"));
    assert!(
        mgr.db().load_auth(id.clone()).await.unwrap().is_none(),
        "cancel's DPAPI auth purge must not be reverted by the edit"
    );

    mgr.shutdown().await;
    slow_server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn pause_during_edit_probe_stays_paused_without_restart_or_persist() {
    let dir = temp_dir("pause-probe");
    let mgr = manager(&dir, "chrome-131-windows").await;
    let (slow_addr, _, slow_server) = start_http_test_server(TestServerConfig {
        payload: Arc::new(vec![7u8; 8 * 1024 * 1024]),
        supports_range: true,
        body_chunk_delay_ms: 20,
        ..Default::default()
    })
    .await;
    let id = mgr
        .add_download(req(format!("http://{slow_addr}/file.bin"), "pause.bin"), false)
        .await
        .unwrap();
    wait_partial_for(&mgr, &id, 64 * 1024).await;

    let (hang_addr, hang_task) = hanging_server().await;
    let mgr_edit = Arc::clone(&mgr);
    let edit_id = id.clone();
    let edit = tokio::spawn(async move {
        mgr_edit
            .update_download(magicdown_protocol::UpdateDownloadRequest {
                id: edit_id,
                url: Some(format!("http://{hang_addr}/file.bin")),
                headers: None,
                clear_headers: false,
                user_agent: None,
                referrer: None,
                cookies: None,
                proxy: None,
                reset_progress: false,
                client_profile: None,
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    mgr.pause(&id).await.unwrap();
    hang_task.abort();
    let result = edit.await.unwrap();
    assert!(result.is_ok());
    let snap = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(snap.status, DownloadStatus::Paused);
    assert_eq!(snap.url, format!("http://{slow_addr}/file.bin"));
    assert!(snap.downloaded_bytes > 0);

    mgr.shutdown().await;
    slow_server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn completion_during_edit_probe_is_not_downgraded() {
    let dir = temp_dir("complete-probe");
    let mgr = manager(&dir, "chrome-131-windows").await;
    let payload = Arc::new(vec![5u8; 4 * 1024 * 1024]);
    let (slow_addr, _, slow_server) = start_http_test_server(TestServerConfig {
        payload: Arc::clone(&payload),
        supports_range: true,
        body_chunk_delay_ms: 10,
        ..Default::default()
    })
    .await;
    let (edit_addr, _, edit_server) = start_http_test_server(TestServerConfig {
        payload: Arc::new(vec![6u8; 1024]),
        supports_range: true,
        head_delay_ms: 600,
        ..Default::default()
    })
    .await;
    let id = mgr
        .add_download(req(format!("http://{slow_addr}/file.bin"), "complete.bin"), false)
        .await
        .unwrap();
    wait_partial_for(&mgr, &id, 32 * 1024).await;
    let result = mgr
        .update_download(magicdown_protocol::UpdateDownloadRequest {
            id: id.clone(),
            url: Some(format!("http://{edit_addr}/file.bin")),
            headers: None,
            clear_headers: false,
            user_agent: None,
            referrer: None,
            cookies: None,
            proxy: None,
            reset_progress: true,
            client_profile: None,
        })
        .await;
    assert!(result.is_ok());
    wait_done(&mgr, &id).await;
    assert_eq!(
        std::fs::read(dir.join("downloads").join("complete.bin")).unwrap(),
        *payload,
        "a download that completed during the probe must not be re-downloaded"
    );

    mgr.shutdown().await;
    slow_server.abort();
    edit_server.abort();
    let _ = std::fs::remove_dir_all(&dir);
}

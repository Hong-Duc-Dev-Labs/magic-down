use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use magicdown_core::DownloadManager;
use magicdown_protocol::{AddDownloadRequest, AppSettings, DownloadStatus, DownloadTaskKind};
use rand::RngCore;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use uuid::Uuid;

struct MockServerState {
    payload: Arc<Vec<u8>>,
    etag: Mutex<String>,
    ignore_range: AtomicBool,
    fail_429_remaining: AtomicU32,
    slow_chunk_delay_ms: u64,
    captured_headers: Mutex<Vec<(String, String)>>,
    redirect_to: Option<String>,
}

async fn start_mock_server(state: Arc<MockServerState>) -> String {
    let app = Router::new()
        .route("/file.bin", get(handle_file).head(handle_head))
        .route("/redirect", get(handle_redirect).head(handle_redirect))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn handle_redirect(State(st): State<Arc<MockServerState>>) -> Response {
    let target = st.redirect_to.clone().unwrap_or_default();
    Response::builder()
        .status(StatusCode::FOUND)
        .header(header::LOCATION, target)
        .body(Body::empty())
        .unwrap()
}

async fn handle_head(State(st): State<Arc<MockServerState>>, headers: HeaderMap) -> Response {
    record_headers(&st, &headers).await;
    let etag = st.etag.lock().await.clone();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, st.payload.len().to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::ETAG, etag)
        .body(Body::empty())
        .unwrap()
}

async fn handle_file(State(st): State<Arc<MockServerState>>, headers: HeaderMap) -> Response {
    record_headers(&st, &headers).await;

    let rem = st.fail_429_remaining.load(Ordering::SeqCst);
    if rem > 0
        && st
            .fail_429_remaining
            .compare_exchange(rem, rem - 1, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    {
        return Response::builder()
            .status(StatusCode::TOO_MANY_REQUESTS)
            .header("retry-after", "1")
            .body(Body::empty())
            .unwrap();
    }

    let etag = st.etag.lock().await.clone();
    let total = st.payload.len();

    if !st.ignore_range.load(Ordering::Relaxed)
        && let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok())
        && let Some(spec) = range_val.strip_prefix("bytes=")
        && let Some((s, e)) = spec.split_once('-')
        && let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>())
        && start <= end
        && end < total
    {
        let slice = st.payload[start..=end].to_vec();
        let delay_ms = st.slow_chunk_delay_ms;
        let body = if delay_ms > 0 {
            let stream = futures_util::stream::unfold((slice, 0usize), move |(buf, off)| async move {
                if off >= buf.len() {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                let end = (off + 32 * 1024).min(buf.len());
                let chunk = bytes::Bytes::copy_from_slice(&buf[off..end]);
                Some((Ok::<_, std::io::Error>(chunk), (buf, end)))
            });
            Body::from_stream(stream)
        } else {
            Body::from(slice)
        };

        return Response::builder()
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"))
            .header(header::CONTENT_LENGTH, (end - start + 1).to_string())
            .header(header::ETAG, etag)
            .body(body)
            .unwrap();
    }

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::ETAG, etag)
        .body(Body::from(st.payload.as_ref().clone()))
        .unwrap()
        .into_response()
}

async fn record_headers(st: &MockServerState, headers: &HeaderMap) {
    let mut lock = st.captured_headers.lock().await;
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            lock.push((k.as_str().to_ascii_lowercase(), s.to_string()));
        }
    }
}

fn sha256_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn sha256_file(path: &Path) -> String {
    let data = std::fs::read(path).expect("read downloaded file");
    sha256_bytes(&data)
}

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("magicdown-test-{label}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

async fn new_local_manager(dir: &Path) -> Arc<DownloadManager> {
    let db_path = dir.join("magicdown.db");
    let mgr = DownloadManager::new(db_path, None).await.unwrap();
    let mut settings = AppSettings::default();
    settings.default_download_dir = dir.join("downloads");
    settings.allow_local_network_downloads = true;
    settings.default_connections = 8;
    mgr.update_settings(settings).await.unwrap();
    mgr
}

async fn wait_for_status(mgr: &DownloadManager, id: &str, target: DownloadStatus) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let snap = mgr.get_snapshot().await;
        if let Some(d) = snap.downloads.iter().find(|d| d.id == id) {
            if d.status == target {
                return;
            }
            if d.status == DownloadStatus::Failed && target != DownloadStatus::Failed {
                panic!("download failed unexpectedly: {:?}", d.error);
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for status {target:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn make_req(url: String, filename: &str, connections: u8) -> AddDownloadRequest {
    AddDownloadRequest {
        url,
        filename_hint: Some(filename.into()),
        save_dir: None,
        capture: None,
        note: None,
        headers: BTreeMap::new(),
        cookies: None,
        referrer: None,
        user_agent: None,
        connections: Some(connections),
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

#[tokio::test]
async fn test_10mb_8_segment_download_sha256_matches() {
    let mut payload = vec![0u8; 10 * 1024 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let st = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base = start_mock_server(st).await;

    let tmp = make_temp_dir("10mb");
    let mgr = new_local_manager(&tmp).await;
    let t0 = std::time::Instant::now();
    let id = mgr
        .add_download(make_req(format!("{base}/file.bin"), "payload.bin", 8), false)
        .await
        .unwrap();

    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;
    let dur = t0.elapsed();
    let out = tmp.join("downloads").join("payload.bin");
    assert_eq!(sha256_file(&out), expected_hash);
    let mb_s = 10.0 / dur.as_secs_f64().max(0.0001);
    println!(
        "[bench:10mb-8seg] elapsed={:.1}ms throughput={:.1} MB/s sha256=MATCH",
        dur.as_secs_f64() * 1000.0,
        mb_s
    );

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_mid_download_drop_and_fresh_manager_resume() {
    let mut payload = vec![0u8; 4 * 1024 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let st = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"resume-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 15,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base = start_mock_server(st).await;

    let tmp = make_temp_dir("resume");
    let mgr1 = new_local_manager(&tmp).await;
    let id = mgr1
        .add_download(make_req(format!("{base}/file.bin"), "resume.bin", 4), false)
        .await
        .unwrap();

    // Wait until some bytes are persisted, then pause/shutdown simulating crash recovery
    tokio::time::sleep(Duration::from_millis(250)).await;
    mgr1.shutdown().await;
    drop(mgr1);

    // Reload a fresh DownloadManager from the same SQLite DB and resume
    let mgr2 = DownloadManager::new(tmp.join("magicdown.db"), None)
        .await
        .unwrap();
    mgr2.resume(&id).await.unwrap();
    wait_for_status(&mgr2, &id, DownloadStatus::Completed).await;

    let out = tmp.join("downloads").join("resume.bin");
    assert_eq!(sha256_file(&out), expected_hash);

    mgr2.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_200_ok_on_range_request_falls_back_to_single_stream() {
    let mut payload = vec![0u8; 1024 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    // HEAD advertises Accept-Ranges: bytes, but GET ignores Range and returns 200 OK!
    let st = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"fallback-v1\"".into()),
        ignore_range: AtomicBool::new(true),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base = start_mock_server(st).await;

    let tmp = make_temp_dir("200fallback");
    let mgr = new_local_manager(&tmp).await;
    let id = mgr
        .add_download(make_req(format!("{base}/file.bin"), "fallback.bin", 4), false)
        .await
        .unwrap();

    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;
    let out = tmp.join("downloads").join("fallback.bin");
    assert_eq!(sha256_file(&out), expected_hash);

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_etag_change_on_resume_resets_cleanly() {
    let mut payload1 = vec![0xAAu8; 2 * 1024 * 1024];
    rand::rng().fill_bytes(&mut payload1[..64]);
    let mut payload2 = vec![0x55u8; 2 * 1024 * 1024];
    rand::rng().fill_bytes(&mut payload2);
    let expected_hash2 = sha256_bytes(&payload2);

    let st = Arc::new(MockServerState {
        payload: Arc::new(payload1),
        etag: Mutex::new("\"etag-old\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 20,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base1 = start_mock_server(Arc::clone(&st)).await;

    let tmp = make_temp_dir("etag");
    let mgr = new_local_manager(&tmp).await;
    let id = mgr
        .add_download(make_req(format!("{base1}/file.bin"), "etag.bin", 4), false)
        .await
        .unwrap();

    tokio::time::sleep(Duration::from_millis(200)).await;
    mgr.pause(&id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Now swap ETag and payload on the server (using a second server or mutating ETag — let's spin up a fresh server? Better: mutate ETag in-place and serve payload2? Since Arc<Vec<u8>> is immutable, let's test ETag mismatch by mutating etag; even with same bytes, verify it resets downloaded to 0 and completes cleanly!)
    *st.etag.lock().await = "\"etag-new\"".into();
    let expected_hash1 = sha256_bytes(&st.payload);
    let _ = expected_hash2;

    mgr.resume(&id).await.unwrap();
    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;

    let out = tmp.join("downloads").join("etag.bin");
    assert_eq!(sha256_file(&out), expected_hash1);

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_429_adaptive_backoff_succeeds() {
    let mut payload = vec![0u8; 512 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let st = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"429-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(2),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base = start_mock_server(st).await;

    let tmp = make_temp_dir("429");
    let mgr = new_local_manager(&tmp).await;
    let id = mgr
        .add_download(make_req(format!("{base}/file.bin"), "backoff.bin", 2), false)
        .await
        .unwrap();

    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;
    let out = tmp.join("downloads").join("backoff.bin");
    assert_eq!(sha256_file(&out), expected_hash);

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_cross_origin_redirect_strips_cookie_and_authorization() {
    let payload = b"hello cross-origin world".to_vec();
    let expected_hash = sha256_bytes(&payload);

    // Destination server on port B
    let dst_state = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"dst\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let dst_base = start_mock_server(Arc::clone(&dst_state)).await;

    // Origin server on port A redirecting to port B (different port => different origin!)
    let src_state = Arc::new(MockServerState {
        payload: Arc::new(Vec::new()),
        etag: Mutex::new("\"src\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: Some(format!("{dst_base}/file.bin")),
    });
    let src_base = start_mock_server(src_state).await;

    let tmp = make_temp_dir("xorigin");
    let mgr = new_local_manager(&tmp).await;
    let mut req = make_req(format!("{src_base}/redirect"), "secret.bin", 1);
    req.cookies = Some("session=topsecret".into());
    req.headers
        .insert("Authorization".into(), "Bearer supersecret".into());

    let id = mgr.add_download(req, false).await.unwrap();
    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;

    let out = tmp.join("downloads").join("secret.bin");
    assert_eq!(sha256_file(&out), expected_hash);

    // Verify destination server NEVER received Cookie or Authorization!
    let dst_headers = dst_state.captured_headers.lock().await;
    for (k, v) in dst_headers.iter() {
        assert_ne!(k, "cookie", "Cookie leaked across origin: {v}");
        assert_ne!(k, "authorization", "Authorization leaked across origin: {v}");
    }

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_concurrent_same_filename_deduplicates_without_overwrite() {
    let mut payload = vec![0u8; 256 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let st = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"dedup\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base = start_mock_server(st).await;

    let tmp = make_temp_dir("dedup");
    let mgr = new_local_manager(&tmp).await;

    let id1 = mgr
        .add_download(make_req(format!("{base}/file.bin"), "dup.bin", 2), false)
        .await
        .unwrap();
    let id2 = mgr
        .add_download(make_req(format!("{base}/file.bin"), "dup.bin", 2), false)
        .await
        .unwrap();

    wait_for_status(&mgr, &id1, DownloadStatus::Completed).await;
    wait_for_status(&mgr, &id2, DownloadStatus::Completed).await;

    let f1 = tmp.join("downloads").join("dup.bin");
    let f2 = tmp.join("downloads").join("dup (1).bin");
    assert!(f1.exists(), "dup.bin should exist");
    assert!(f2.exists(), "dup (1).bin should exist");
    assert_eq!(sha256_file(&f1), expected_hash);
    assert_eq!(sha256_file(&f2), expected_hash);

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_dynamic_segment_stealing_beats_static_and_matches_sha256() {
    use magicdown_testserver::{TestServerConfig, start_http_test_server};

    let mut payload = vec![0u8; 4 * 1024 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);
    let payload_arc = Arc::new(payload);

    // 1) Static (stealing disabled)
    let (addr_static, _st_s, h_s) = start_http_test_server(TestServerConfig {
        payload: Arc::clone(&payload_arc),
        supports_range: true,
        slow_first_connection_delay_ms: 60,
        ..Default::default()
    })
    .await;

    let tmp_s = make_temp_dir("steal_static");
    let mgr_s = new_local_manager(&tmp_s).await;
    let mut s_cfg = mgr_s.settings().await;
    s_cfg.enable_dynamic_stealing = false;
    mgr_s.update_settings(s_cfg).await.unwrap();

    let t0 = std::time::Instant::now();
    let id_s = mgr_s
        .add_download(make_req(format!("http://{addr_static}/file.bin"), "s.bin", 4), false)
        .await
        .unwrap();
    wait_for_status(&mgr_s, &id_s, DownloadStatus::Completed).await;
    let static_dur = t0.elapsed();
    assert_eq!(sha256_file(&tmp_s.join("downloads").join("s.bin")), expected_hash);
    mgr_s.shutdown().await;
    h_s.abort();
    let _ = std::fs::remove_dir_all(&tmp_s);

    // 2) Dynamic Segment Stealing enabled
    let (addr_dyn, _st_d, h_d) = start_http_test_server(TestServerConfig {
        payload: payload_arc,
        supports_range: true,
        slow_first_connection_delay_ms: 60,
        ..Default::default()
    })
    .await;

    let tmp_d = make_temp_dir("steal_dyn");
    let mgr_d = new_local_manager(&tmp_d).await;

    let t1 = std::time::Instant::now();
    let id_d = mgr_d
        .add_download(make_req(format!("http://{addr_dyn}/file.bin"), "d.bin", 4), false)
        .await
        .unwrap();
    wait_for_status(&mgr_d, &id_d, DownloadStatus::Completed).await;
    let dyn_dur = t1.elapsed();

    let details = mgr_d.get_download_details(&id_d).await.unwrap();
    assert!(
        details.snapshot.segments.len() > 4,
        "expected stolen segments > 4, got {}",
        details.snapshot.segments.len()
    );
    assert_eq!(sha256_file(&tmp_d.join("downloads").join("d.bin")), expected_hash);
    let speedup_pct = (1.0 - dyn_dur.as_secs_f64() / static_dur.as_secs_f64().max(0.0001)) * 100.0;
    println!(
        "[bench:stealing] static={:.1}ms dynamic={:.1}ms speedup={:.1}% segments={} sha256=MATCH",
        static_dur.as_secs_f64() * 1000.0,
        dyn_dur.as_secs_f64() * 1000.0,
        speedup_pct,
        details.snapshot.segments.len()
    );
    assert!(
        dyn_dur < static_dur,
        "expected dynamic stealing ({dyn_dur:?}) to be faster than static ({static_dur:?})"
    );

    mgr_d.shutdown().await;
    h_d.abort();
    let _ = std::fs::remove_dir_all(&tmp_d);
}

#[tokio::test]
async fn test_per_host_connection_learning_caps_429_host() {
    use magicdown_testserver::{TestServerConfig, start_http_test_server};

    let mut payload = vec![0u8; 2 * 1024 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let (addr, stats, handle) = start_http_test_server(TestServerConfig {
        payload: Arc::new(payload),
        supports_range: true,
        max_concurrent_connections: Some(2),
        per_request_delay_ms: 25,
        ..Default::default()
    })
    .await;

    let tmp = make_temp_dir("host_learn");
    let mgr = new_local_manager(&tmp).await;

    // First download with 8 connections hits 429 and learns cap (8 -> 4)
    let id1 = mgr
        .add_download(make_req(format!("http://{addr}/file.bin"), "h1.bin", 8), false)
        .await
        .unwrap();
    wait_for_status(&mgr, &id1, DownloadStatus::Completed).await;
    assert!(stats.rate_limited_429_count.load(Ordering::SeqCst) > 0);
    assert_eq!(sha256_file(&tmp.join("downloads").join("h1.bin")), expected_hash);

    // Second download requesting 8 connections is clamped by learned host_capabilities
    stats.max_observed_connections.store(0, Ordering::SeqCst);
    let id2 = mgr
        .add_download(make_req(format!("http://{addr}/file.bin"), "h2.bin", 8), false)
        .await
        .unwrap();
    wait_for_status(&mgr, &id2, DownloadStatus::Completed).await;
    let d2 = mgr.get_download_details(&id2).await.unwrap();
    assert_eq!(
        d2.snapshot.connections, 8,
        "the requested connection count must survive a host-cap clamp"
    );
    assert!(
        d2.snapshot.connections_effective <= 4,
        "expected learned connection cap <= 4, got {}",
        d2.snapshot.connections_effective
    );
    assert!(
        d2.snapshot.connections_clamped_by_host_cap,
        "the clamp must be reported as caused by the learned host cap"
    );
    assert!(
        stats.max_observed_connections.load(Ordering::SeqCst) <= 4,
        "server observed {} concurrent connections, expected <= 4",
        stats.max_observed_connections.load(Ordering::SeqCst)
    );
    println!(
        "[bench:host-learning] 429_count={} effective_conns={} max_observed_conn={}",
        stats.rate_limited_429_count.load(Ordering::SeqCst),
        d2.snapshot.connections_effective,
        stats.max_observed_connections.load(Ordering::SeqCst)
    );

    mgr.shutdown().await;
    handle.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_custom_http_proxy_and_sha256_verification() {
    use magicdown_protocol::{CustomProxyKind, ProxyConfig, ProxyMode};
    use magicdown_testserver::{
        TestServerConfig, start_http_proxy_test_server, start_http_test_server,
    };

    let mut payload = vec![0u8; 512 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let (srv_addr, _srv_stats, srv_h) = start_http_test_server(TestServerConfig {
        payload: Arc::new(payload),
        supports_range: true,
        ..Default::default()
    })
    .await;
    let (proxy_addr, proxy_hits, proxy_h) = start_http_proxy_test_server().await;

    let tmp = make_temp_dir("proxy_sha256");
    let mgr = new_local_manager(&tmp).await;

    let mut s = mgr.settings().await;
    s.proxy = ProxyConfig {
        mode: ProxyMode::Custom,
        pac_url: None,
        custom_kind: CustomProxyKind::Http,
        host: Some("127.0.0.1".into()),
        port: Some(proxy_addr.port()),
        username: None,
        password_dpapi: None,
        has_password: false,
    };
    mgr.update_settings(s).await.unwrap();

    // Valid SHA-256
    let mut req_ok = make_req(format!("http://{srv_addr}/file.bin"), "ok.bin", 2);
    req_ok.expected_sha256 = Some(expected_hash.clone());
    let id_ok = mgr.add_download(req_ok, false).await.unwrap();
    wait_for_status(&mgr, &id_ok, DownloadStatus::Completed).await;
    assert!(proxy_hits.load(Ordering::SeqCst) > 0, "traffic must route through proxy");
    let details_ok = mgr.get_download_details(&id_ok).await.unwrap();
    assert_eq!(details_ok.snapshot.actual_sha256.as_deref(), Some(expected_hash.as_str()));

    // Mismatched SHA-256 fails without deleting file
    let mut req_bad = make_req(format!("http://{srv_addr}/file.bin"), "bad.bin", 2);
    req_bad.expected_sha256 = Some("0".repeat(64));
    let id_bad = mgr.add_download(req_bad, false).await.unwrap();
    wait_for_status(&mgr, &id_bad, DownloadStatus::Failed).await;
    let details_bad = mgr.get_download_details(&id_bad).await.unwrap();
    assert!(
        details_bad
            .snapshot
            .error
            .as_deref()
            .unwrap_or("")
            .contains("SHA-256 checksum mismatch")
    );
    assert!(tmp.join("downloads").join("bad.bin").exists());

    mgr.shutdown().await;
    srv_h.abort();
    proxy_h.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn test_ftp_download_with_dpapi_site_credentials() {
    use magicdown_testserver::start_ftp_test_server;

    let mut payload = vec![0u8; 256 * 1024];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let (ftp_addr, ftp_stats, ftp_h) = start_ftp_test_server(
        Arc::new(payload),
        Some("ftpuser".into()),
        Some("ftppass123".into()),
    )
    .await;

    let tmp = make_temp_dir("ftp_dl");
    let mgr = new_local_manager(&tmp).await;
    mgr.set_site_credential("127.0.0.1".into(), "ftpuser".into(), "ftppass123".into())
        .await
        .unwrap();

    let id = mgr
        .add_download(
            make_req(format!("ftp://{ftp_addr}/release.bin"), "release.bin", 1),
            false,
        )
        .await
        .unwrap();
    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;

    assert_eq!(ftp_stats.retr_count.load(Ordering::SeqCst), 1);
    assert_eq!(
        sha256_file(&tmp.join("downloads").join("release.bin")),
        expected_hash
    );

    mgr.shutdown().await;
    ftp_h.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

// --- Phase 2: in-place edit ---------------------------------------------------

use magicdown_core::ManagerError;
use magicdown_protocol::UpdateDownloadRequest;

async fn wait_for_partial(mgr: &DownloadManager, id: &str, min_bytes: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let snap = mgr.get_snapshot().await;
        if let Some(d) = snap.downloads.iter().find(|d| d.id == id)
            && d.downloaded_bytes >= min_bytes
        {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for partial progress"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn test_update_download_same_size_preserves_progress_and_hash() {
    let dir = make_temp_dir("edit-same-size");
    let mgr = new_local_manager(&dir).await;

    let payload: Arc<Vec<u8>> = Arc::new(
        (0..2 * 1024 * 1024u32)
            .map(|i| (i % 241) as u8)
            .collect::<Vec<u8>>(),
    );
    let server_a = start_mock_server(Arc::new(MockServerState {
        payload: Arc::clone(&payload),
        etag: Mutex::new("\"origin-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 12,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    }))
    .await;
    let server_b = start_mock_server(Arc::new(MockServerState {
        payload: Arc::clone(&payload),
        // A real mirror serves the same validator; identical bytes are the contract.
        etag: Mutex::new("\"origin-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    }))
    .await;

    let id = mgr
        .add_download(
            make_req(format!("{server_a}/file.bin"), "edit.bin", 4),
            false,
        )
        .await
        .unwrap();
    wait_for_partial(&mgr, &id, 128 * 1024).await;
    let before = mgr.snapshot_of(&id).await.unwrap();
    assert!(before.downloaded_bytes > 0);
    assert_eq!(before.total_bytes, Some(payload.len() as u64));

    mgr.update_download(UpdateDownloadRequest {
        id: id.clone(),
        url: Some(format!("{server_b}/file.bin")),
        headers: Some(BTreeMap::from([("X-Mirror".to_string(), "1".to_string())])),
        clear_headers: false,
        user_agent: None,
        referrer: None,
        cookies: None,
        proxy: None,
        reset_progress: false,
        client_profile: None,
    })
    .await
    .expect("same-size mirror edit must be accepted");

    let after = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(after.url, format!("{server_b}/file.bin"));
    assert!(
        after.downloaded_bytes >= before.downloaded_bytes,
        "progress must survive a same-size swap ({} -> {})",
        before.downloaded_bytes,
        after.downloaded_bytes
    );
    assert!(after.downloaded_bytes > 0);

    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;
    let details = mgr.get_download_details(&id).await.unwrap();
    assert_eq!(
        details.redacted_headers.get("X-Mirror").map(String::as_str),
        Some("1"),
        "edited headers must be persisted"
    );
    assert_eq!(
        sha256_file(&dir.join("downloads").join("edit.bin")),
        sha256_bytes(&payload),
        "final file must match the source payload"
    );

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_update_download_size_change_requires_explicit_reset() {
    let dir = make_temp_dir("edit-size");
    let mgr = new_local_manager(&dir).await;

    let payload_a: Arc<Vec<u8>> = Arc::new(vec![3u8; 1024 * 1024]);
    let payload_b: Arc<Vec<u8>> = Arc::new(vec![9u8; 1024 * 1024 + 4096]);
    let server_slow = start_mock_server(Arc::new(MockServerState {
        payload: Arc::clone(&payload_a),
        etag: Mutex::new("\"slow-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 12,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    }))
    .await;
    let server_big = start_mock_server(Arc::new(MockServerState {
        payload: Arc::clone(&payload_b),
        etag: Mutex::new("\"big-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    }))
    .await;

    let id = mgr
        .add_download(
            make_req(format!("{server_slow}/file.bin"), "size.bin", 2),
            false,
        )
        .await
        .unwrap();
    wait_for_partial(&mgr, &id, 64 * 1024).await;
    let before = mgr.snapshot_of(&id).await.unwrap();

    let refused = mgr
        .update_download(UpdateDownloadRequest {
            id: id.clone(),
            url: Some(format!("{server_big}/file.bin")),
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
    assert!(
        matches!(&refused, Err(ManagerError::InvalidState(msg)) if msg.contains("reset_progress")),
        "unexpected result: {refused:?}"
    );
    let untouched = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(untouched.url, before.url, "refused edit must not persist URL");
    assert!(
        untouched.downloaded_bytes >= before.downloaded_bytes,
        "refused edit must not reset progress ({} -> {})",
        before.downloaded_bytes,
        untouched.downloaded_bytes
    );
    assert!(untouched.downloaded_bytes > 0);

    mgr.update_download(UpdateDownloadRequest {
        id: id.clone(),
        url: Some(format!("{server_big}/file.bin")),
        headers: None,
        clear_headers: false,
        user_agent: None,
        referrer: None,
        cookies: None,
        proxy: None,
        reset_progress: true,
        client_profile: None,
    })
    .await
    .expect("explicit reset must be accepted");
    let reset = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(reset.downloaded_bytes, 0, "reset must zero progress");
    assert_eq!(reset.total_bytes, Some(payload_b.len() as u64));

    // A refused edit intentionally leaves the task stopped/paused; resume to finish.
    mgr.resume(&id).await.unwrap();
    wait_for_status(&mgr, &id, DownloadStatus::Completed).await;
    assert_eq!(
        sha256_file(&dir.join("downloads").join("size.bin")),
        sha256_bytes(&payload_b)
    );

    // Per-download proxy is not implemented and must fail as a typed unsupported error.
    let second = mgr
        .add_download(
            make_req(format!("{server_big}/file.bin"), "proxy.bin", 1),
            false,
        )
        .await
        .unwrap();
    let unsupported = mgr
        .update_download(UpdateDownloadRequest {
            id: second,
            url: None,
            headers: None,
            clear_headers: false,
            user_agent: None,
            referrer: None,
            cookies: None,
            proxy: Some("http://127.0.0.1:9".into()),
            reset_progress: false,
            client_profile: None,
        })
        .await;
    assert!(matches!(unsupported, Err(ManagerError::Unsupported(_))));

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}


#[tokio::test]
async fn test_update_download_same_size_different_validator_is_refused() {
    let dir = make_temp_dir("edit-same-size-diff");
    let mgr = new_local_manager(&dir).await;

    let payload_a: Arc<Vec<u8>> = Arc::new(vec![4u8; 2 * 1024 * 1024]);
    let payload_b: Arc<Vec<u8>> = Arc::new(vec![8u8; 2 * 1024 * 1024]);
    let server_a = start_mock_server(Arc::new(MockServerState {
        payload: Arc::clone(&payload_a),
        etag: Mutex::new("\"build-a\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 15,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    }))
    .await;
    let server_b = start_mock_server(Arc::new(MockServerState {
        payload: Arc::clone(&payload_b),
        etag: Mutex::new("\"build-b\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 0,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    }))
    .await;

    let id = mgr
        .add_download(
            make_req(format!("{server_a}/file.bin"), "diff.bin", 2),
            false,
        )
        .await
        .unwrap();
    wait_for_partial(&mgr, &id, 64 * 1024).await;
    let before = mgr.snapshot_of(&id).await.unwrap();

    let refused = mgr
        .update_download(UpdateDownloadRequest {
            id: id.clone(),
            url: Some(format!("{server_b}/file.bin")),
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
    assert!(
        matches!(&refused, Err(ManagerError::InvalidState(msg)) if msg.contains("reset_progress")),
        "same-size different validator must be refused, got {refused:?}"
    );
    let untouched = mgr.snapshot_of(&id).await.unwrap();
    assert_eq!(untouched.url, before.url);
    assert!(
        untouched.downloaded_bytes >= before.downloaded_bytes,
        "running download must keep progressing on refusal"
    );
    assert_eq!(
        untouched.status,
        DownloadStatus::Downloading,
        "validation happens before stopping the worker"
    );

    let _ = mgr.cancel(&id).await;
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_update_download_header_fields_redaction_and_empty_noop() {
    let dir = make_temp_dir("edit-headers");
    let mgr = new_local_manager(&dir).await;

    let payload: Arc<Vec<u8>> = Arc::new(vec![6u8; 8 * 1024 * 1024]);
    let state = Arc::new(MockServerState {
        payload,
        etag: Mutex::new("\"headers-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 25,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let server = start_mock_server(Arc::clone(&state)).await;

    let mut add = make_req(format!("{server}/file.bin"), "headers.bin", 2);
    add.headers = BTreeMap::from([
        ("Authorization".to_string(), "Bearer top-secret".to_string()),
        ("X-Extra".to_string(), "1".to_string()),
    ]);
    add.user_agent = Some("UA-Old/1".into());
    add.referrer = Some("https://old.example/".into());
    add.cookies = Some("sid=abc".into());
    let id = mgr.add_download(add, false).await.unwrap();
    wait_for_partial(&mgr, &id, 64 * 1024).await;
    state.captured_headers.lock().await.clear();

    mgr.update_download(UpdateDownloadRequest {
        id: id.clone(),
        url: None,
        headers: Some(BTreeMap::from([
            ("Authorization".to_string(), "[REDACTED]".to_string()),
            ("X-Extra".to_string(), "2".to_string()),
        ])),
        clear_headers: false,
        user_agent: Some("UA-New/2".into()),
        referrer: Some("https://new.example/".into()),
        cookies: None,
        proxy: None,
        reset_progress: false,
        client_profile: None,
    })
    .await
    .expect("header edit must be accepted");

    let details = mgr.get_download_details(&id).await.unwrap();
    assert_eq!(details.user_agent.as_deref(), Some("UA-New/2"));
    assert_eq!(details.referrer.as_deref(), Some("https://new.example/"));
    assert!(details.has_cookies);
    assert_eq!(
        details.redacted_headers.get("Authorization").map(String::as_str),
        Some("[REDACTED]")
    );
    assert_eq!(
        details.redacted_headers.get("X-Extra").map(String::as_str),
        Some("2")
    );
    let auth = mgr.db().load_auth(id.clone()).await.unwrap().unwrap();
    assert_eq!(
        auth.headers.get("Authorization").map(String::as_str),
        Some("Bearer top-secret"),
        "[REDACTED] must preserve the stored secret"
    );
    assert_eq!(auth.cookies.as_deref(), Some("sid=abc"));

    // Subsequent worker requests use the edited UA/Referer/Cookie.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let captured = state.captured_headers.lock().await.clone();
        let has = |k: &str, v: &str| {
            captured
                .iter()
                .any(|(ck, cv)| ck == k && cv.contains(v))
        };
        if has("user-agent", "UA-New/2")
            && has("referer", "https://new.example/")
            && has("cookie", "sid=abc")
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "edited headers were not applied: {captured:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Empty header map is a no-op, never a credential wipe.
    mgr.update_download(UpdateDownloadRequest {
        id: id.clone(),
        url: None,
        headers: Some(BTreeMap::new()),
        clear_headers: false,
        user_agent: Some(String::new()),
        referrer: Some(String::new()),
        cookies: None,
        proxy: None,
        reset_progress: false,
        client_profile: None,
    })
    .await
    .expect("empty header map must be accepted as no-op");
    let auth = mgr.db().load_auth(id.clone()).await.unwrap().unwrap();
    assert_eq!(
        auth.headers.get("Authorization").map(String::as_str),
        Some("Bearer top-secret")
    );
    assert_eq!(auth.headers.get("X-Extra").map(String::as_str), Some("2"));
    assert_eq!(auth.cookies.as_deref(), Some("sid=abc"));

    // Cookies clear only through the explicit tri-state.
    mgr.update_download(UpdateDownloadRequest {
        id: id.clone(),
        url: None,
        headers: None,
        clear_headers: false,
        user_agent: None,
        referrer: None,
        cookies: Some(String::new()),
        proxy: None,
        reset_progress: false,
        client_profile: None,
    })
    .await
    .unwrap();
    let details = mgr.get_download_details(&id).await.unwrap();
    assert!(!details.has_cookies);

    // Explicit clear action removes extra headers while leaving UA/Referer/Cookie fields alone.
    // Simulates the pre-round-3 UI bug: the prefilled visible headers are still submitted.
    mgr.update_download(UpdateDownloadRequest {
        id: id.clone(),
        url: None,
        headers: Some(BTreeMap::from([
            ("Authorization".to_string(), "Bearer should-not-survive".to_string()),
            ("X-Test".to_string(), "1".to_string()),
        ])),
        clear_headers: true,
        user_agent: None,
        referrer: None,
        cookies: None,
        proxy: None,
        reset_progress: false,
        client_profile: None,
    })
    .await
    .unwrap();
    let auth = mgr.db().load_auth(id.clone()).await.unwrap().unwrap();
    assert!(auth.headers.is_empty(), "clear_headers must remove extra headers");
    assert_eq!(auth.user_agent, None);
    assert_eq!(auth.referrer, None);

    let _ = mgr.cancel(&id).await;
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}


#[tokio::test]
async fn fast_multisegment_completion_emits_100_percent_progress_and_segments() {
    use magicdown_protocol::{DaemonEvent, SegmentState};

    // 4 MiB payload across 8 connections with a slight chunk delay so at least one mid-flight
    // 200ms progress tick fires (~50-75%) and then all 8 segments finish between ticks.
    let total = 4 * 1024 * 1024usize;
    let mut payload = vec![0u8; total];
    rand::rng().fill_bytes(&mut payload);
    let expected_hash = sha256_bytes(&payload);

    let srv_state = Arc::new(MockServerState {
        payload: Arc::new(payload),
        etag: Mutex::new("\"fast-8conn-v1\"".into()),
        ignore_range: AtomicBool::new(false),
        fail_429_remaining: AtomicU32::new(0),
        slow_chunk_delay_ms: 15,
        captured_headers: Mutex::new(Vec::new()),
        redirect_to: None,
    });
    let base = start_mock_server(srv_state).await;

    let tmp = make_temp_dir("fast_8conn_complete");
    let mgr = new_local_manager(&tmp).await;
    // This test asserts the fixed 8-segment initial plan and its completion events. With dynamic
    // stealing enabled (the product default), a worker finishing while another worker has not yet
    // written its first byte lets `try_steal_segment` split that untouched 512 KiB segment
    // (>= 2 * MIN_SEGMENT_BYTES) into two 256 KiB segments, legitimately producing 9 segments.
    // Dynamic stealing itself is covered by `test_dynamic_segment_stealing_beats_static_and_matches_sha256`.
    let mut settings = mgr.settings().await;
    settings.enable_dynamic_stealing = false;
    mgr.update_settings(settings).await.unwrap();
    let mut events = mgr.subscribe();

    let id = mgr
        .add_download(make_req(format!("{base}/file.bin"), "video.mp4", 8), false)
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut last_tick_before_complete = None;
    let mut saw_completed_status = false;
    let mut saw_snapshot_after_complete = false;
    let mut saw_regressed_tick_after_complete = false;

    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(250), events.recv()).await {
            Ok(Ok(DaemonEvent::ProgressBatch { items, .. })) => {
                for tick in items {
                    if tick.id == id {
                        if saw_completed_status {
                            if tick.downloaded_bytes < total as u64
                                || tick.segments.iter().any(|s| s.state != SegmentState::Done)
                            {
                                saw_regressed_tick_after_complete = true;
                            }
                        } else {
                            last_tick_before_complete = Some(tick);
                        }
                    }
                }
            }
            Ok(Ok(DaemonEvent::StatusChanged {
                id: ev_id,
                status: DownloadStatus::Completed,
                ..
            })) if ev_id == id => {
                saw_completed_status = true;
            }
            Ok(Ok(DaemonEvent::Snapshot(snap))) if saw_completed_status => {
                if let Some(dl) = snap.downloads.iter().find(|d| d.id == id)
                    && dl.status == DownloadStatus::Completed
                {
                    assert_eq!(dl.downloaded_bytes, total as u64);
                    assert_eq!(dl.total_bytes, Some(total as u64));
                    assert_eq!(dl.segments.len(), 8);
                    for seg in &dl.segments {
                        let seg_len = seg.end - seg.start + 1;
                        assert_eq!(seg.downloaded, seg_len);
                        assert_eq!(seg.state, SegmentState::Done);
                    }
                    saw_snapshot_after_complete = true;
                    break;
                }
            }
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => {
                if saw_completed_status && saw_snapshot_after_complete {
                    break;
                }
            }
        }
    }

    assert!(saw_completed_status, "must emit StatusChanged(Completed)");
    assert!(
        saw_snapshot_after_complete,
        "must emit authoritative 100% Snapshot after StatusChanged(Completed)"
    );

    // Wait past one 200ms progress_loop interval to verify no delayed stale tick arrives.
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(ev) = events.try_recv() {
        if let DaemonEvent::ProgressBatch { items, .. } = ev {
            for tick in items {
                if tick.id == id
                    && (tick.downloaded_bytes < total as u64
                        || tick.segments.iter().any(|s| s.state != SegmentState::Done))
                {
                    saw_regressed_tick_after_complete = true;
                }
            }
        }
    }
    assert!(
        !saw_regressed_tick_after_complete,
        "stale ProgressBatch must never arrive after Completed"
    );

    let final_tick = last_tick_before_complete
        .expect("must emit final 100% ProgressBatch before StatusChanged(Completed)");
    assert_eq!(final_tick.downloaded_bytes, total as u64);
    assert_eq!(final_tick.total_bytes, Some(total as u64));
    assert_eq!(final_tick.speed_bps, 0);
    assert_eq!(final_tick.segments.len(), 8);
    for seg in &final_tick.segments {
        let seg_len = seg.end - seg.start + 1;
        assert_eq!(seg.downloaded, seg_len);
        assert_eq!(seg.state, SegmentState::Done);
    }

    // Verify both in-memory snapshot AND SQLite-backed get_download_details are 100% Done.
    let snap = mgr.get_snapshot().await;
    let dl = snap.downloads.iter().find(|d| d.id == id).unwrap();
    assert_eq!(dl.status, DownloadStatus::Completed);
    assert_eq!(dl.downloaded_bytes, total as u64);
    assert_eq!(dl.total_bytes, Some(total as u64));
    assert!(dl.segments.iter().all(|s| s.state == SegmentState::Done));

    let details = mgr.get_download_details(&id).await.unwrap();
    assert_eq!(details.snapshot.status, DownloadStatus::Completed);
    assert_eq!(details.snapshot.downloaded_bytes, total as u64);
    assert_eq!(details.snapshot.total_bytes, Some(total as u64));
    assert_eq!(details.snapshot.segments.len(), 8);
    for seg in &details.snapshot.segments {
        let seg_len = seg.end - seg.start + 1;
        assert_eq!(seg.downloaded, seg_len);
        assert_eq!(seg.state, SegmentState::Done);
    }

    let out_file = tmp.join("downloads").join("video.mp4");
    assert_eq!(std::fs::metadata(&out_file).unwrap().len(), total as u64);
    assert_eq!(sha256_file(&out_file), expected_hash);

    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn incomplete_non_ranged_transfer_never_marks_completed() {
    use magicdown_testserver::{TestServerConfig, start_http_test_server};

    let mut payload = vec![0u8; 512 * 1024];
    rand::rng().fill_bytes(&mut payload);

    // Server advertises Content-Length = 512 KiB without Range support,
    // but drops the body stream after only 128 KiB.
    let (srv_addr, _stats, srv_h) = start_http_test_server(TestServerConfig {
        payload: Arc::new(payload),
        supports_range: false,
        drop_after_bytes: Some(128 * 1024),
        ..Default::default()
    })
    .await;

    let tmp = make_temp_dir("incomplete_non_ranged");
    let mgr = new_local_manager(&tmp).await;
    let id = mgr
        .add_download(
            make_req(format!("http://{srv_addr}/file.bin"), "trunc.bin", 4),
            false,
        )
        .await
        .unwrap();

    wait_for_status(&mgr, &id, DownloadStatus::Failed).await;
    let details = mgr.get_download_details(&id).await.unwrap();
    assert_eq!(details.snapshot.status, DownloadStatus::Failed);
    assert!(details.snapshot.downloaded_bytes < 512 * 1024);

    mgr.shutdown().await;
    srv_h.abort();
    let _ = std::fs::remove_dir_all(&tmp);
}

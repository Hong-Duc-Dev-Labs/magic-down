use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use magicdown_core::DownloadManager;
use magicdown_core::scheduler::PowerActionExecutor;
use magicdown_protocol::{
    AddDownloadRequest, AppSettings, DaemonEvent, DownloadListFormat, DownloadQueue,
    DownloadStatus, DownloadTaskKind, PostQueueAction, SiteGrabRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use uuid::Uuid;

struct MockPowerExecutor {
    actions: Mutex<Vec<PostQueueAction>>,
}

impl PowerActionExecutor for MockPowerExecutor {
    fn execute(&self, action: PostQueueAction) -> Result<(), String> {
        if let Ok(mut guard) = self.actions.try_lock() {
            guard.push(action);
        }
        Ok(())
    }
}

#[derive(Clone)]
struct ConcurrencyState {
    active_custom: Arc<AtomicUsize>,
    max_observed_custom: Arc<AtomicUsize>,
}

async fn handle_slow_file(State(st): State<ConcurrencyState>, _headers: HeaderMap) -> Response {
    let cur = st.active_custom.fetch_add(1, Ordering::SeqCst) + 1;
    st.max_observed_custom.fetch_max(cur, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(120)).await;
    st.active_custom.fetch_sub(1, Ordering::SeqCst);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, "16")
        .body(Body::from(vec![b'x'; 16]))
        .unwrap()
}

async fn handle_fast_file() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_LENGTH, "16")],
        vec![b'y'; 16],
    )
}

#[tokio::test]
async fn custom_queue_serializes_while_main_runs_concurrently_and_post_action_is_cancellable() {
    let dir = std::env::temp_dir().join(format!("magicdown_p3_{}", Uuid::now_v7()));
    let save_dir = dir.join("downloads");
    std::fs::create_dir_all(&save_dir).unwrap();
    let db_path = dir.join("magicdown.db");

    let power = Arc::new(MockPowerExecutor {
        actions: Mutex::new(Vec::new()),
    });
    let idle_called = Arc::new(AtomicBool::new(false));
    let idle_flag = Arc::clone(&idle_called);
    let idle_hook = Arc::new(move || {
        idle_flag.store(true, Ordering::SeqCst);
    });

    let mgr = DownloadManager::new_with_power_executor(
        db_path,
        Some(idle_hook),
        Arc::clone(&power) as Arc<dyn PowerActionExecutor>,
    )
    .await
    .unwrap();

    mgr.update_settings(AppSettings {
        default_download_dir: save_dir.clone(),
        allow_local_network_downloads: true,
        max_concurrent_downloads: 4,
        default_connections: 1,
        ..AppSettings::default()
    })
    .await
    .unwrap();

    // Create custom queue with max_concurrent = 1 and PostQueueAction::Sleep
    let queues = mgr
        .upsert_queue(DownloadQueue {
            id: "serial".into(),
            name: "Serial".into(),
            max_concurrent: 1,
            post_action: PostQueueAction::Sleep,
        })
        .await
        .unwrap();
    assert!(queues.iter().any(|q| q.id == "serial" && q.max_concurrent == 1));

    let state = ConcurrencyState {
        active_custom: Arc::new(AtomicUsize::new(0)),
        max_observed_custom: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/slow.bin", get(handle_slow_file).head(handle_fast_file))
        .route("/fast.bin", get(handle_fast_file).head(handle_fast_file))
        .route(
            "/index.html",
            get(|| async { Html(r#"<html><body><a href="/fast.bin">Fast</a></body></html>"#) }),
        )
        .with_state(state.clone());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let mut events_rx = mgr.subscribe();

    // Enqueue 2 items into "serial" queue and 1 item into "main" queue
    for i in 0..2 {
        mgr.add_download(
            AddDownloadRequest {
                url: format!("http://{addr}/slow.bin?i={i}"),
                filename_hint: Some(format!("slow_{i}.bin")),
                save_dir: Some(save_dir.clone()),
                capture: None,
                note: None,
                headers: BTreeMap::new(),
                cookies: None,
                referrer: None,
                user_agent: None,
                connections: Some(1),
                category: None,
                start_immediately: true,
                confirm_in_ui: false,
                bulk_confirmed: false,
                task_kind: DownloadTaskKind::Http,
                expected_sha256: None,
                queue_id: Some("serial".into()),
                client_profile: None,
            },
            false,
        )
        .await
        .unwrap();
    }

    mgr.add_download(
        AddDownloadRequest {
            url: format!("http://{addr}/fast.bin"),
            filename_hint: Some("fast.bin".into()),
            save_dir: Some(save_dir.clone()),
            capture: None,
            note: None,
            headers: BTreeMap::new(),
            cookies: None,
            referrer: None,
            user_agent: None,
            connections: Some(1),
            category: None,
            start_immediately: true,
            confirm_in_ui: false,
            bulk_confirmed: false,
            task_kind: DownloadTaskKind::Http,
            expected_sha256: None,
            queue_id: Some("main".into()),
            client_profile: None,
        },
        false,
    )
    .await
    .unwrap();

    // Wait for all 3 downloads to complete
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let snap = mgr.get_snapshot().await;
        if snap.downloads.len() == 3
            && snap
                .downloads
                .iter()
                .all(|d| d.status == DownloadStatus::Completed)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for downloads"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(state.max_observed_custom.load(Ordering::SeqCst), 1);

    // The countdown is started from a spawned task the moment the queue drains, so its first
    // event can land just after the completion poll above. Wait for it under a bound instead
    // of draining the receiver once; cancel it before it fires Sleep.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match events_rx.recv().await {
                Ok(DaemonEvent::PostQueueCountdown {
                    action: PostQueueAction::Sleep,
                    ..
                }) => break,
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(err) => panic!("event stream closed before the countdown: {err}"),
            }
        }
    })
    .await
    .expect("post-queue countdown event must be emitted");

    mgr.cancel_post_queue_action().await;
    assert!(power.actions.lock().await.is_empty());

    // Confirming explicitly invokes MockPowerExecutor
    mgr.confirm_post_queue_action(PostQueueAction::Sleep)
        .await
        .unwrap();
    assert_eq!(*power.actions.lock().await, vec![PostQueueAction::Sleep]);

    // Export & import JSON round-trip
    let (exported, count) = mgr
        .export_downloads(DownloadListFormat::Json, None)
        .await
        .unwrap();
    assert_eq!(count, 3);
    let (imported_ids, failed) = mgr
        .import_downloads(
            DownloadListFormat::Json,
            &exported,
            Some(save_dir.clone()),
            None,
            false,
            false,
        )
        .await
        .unwrap();
    assert_eq!(imported_ids.len(), 3);
    assert!(failed.is_empty());

    // Site grabber scan works on local server when allow_local_network_downloads=true and calls idle_hook
    idle_called.store(false, Ordering::SeqCst);
    let grab = mgr
        .scan_site(&SiteGrabRequest {
            url: format!("http://{addr}/index.html"),
            max_depth: 1,
            max_pages: 10,
            same_domain_only: true,
            extensions: vec!["bin".into()],
        })
        .await
        .unwrap();
    assert!(idle_called.load(Ordering::SeqCst));
    assert_eq!(grab.items.len(), 1);
    assert!(grab.items[0].url.ends_with("/fast.bin"));

    // Clipboard text filter works without network probing
    assert!(
        mgr.check_clipboard_text("https://example.com/archive.zip")
            .await
            .is_some()
    );
    assert!(
        mgr.check_clipboard_text("http://127.0.0.1/archive.zip")
            .await
            .is_none()
    );

    server.abort();
    mgr.shutdown().await;
    let _ = std::fs::remove_dir_all(&dir);
}

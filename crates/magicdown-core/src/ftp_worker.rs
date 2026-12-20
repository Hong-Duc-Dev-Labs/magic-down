use crate::db::SiteCredential;
use crate::fs_win::{PartSyncer, open_segment_handle, write_all_at};
use crate::probe::{sanitize_windows_filename, validate_url_target};
use crate::throttle::BandwidthLimiter;
use crate::worker::{
    FileFlushCoordinator, SYNC_BYTES_THRESHOLD, SYNC_INTERVAL, SegmentCounters, WorkerOutcome,
    sync_part_watermark,
};
use magicdown_protocol::{RetryLogEntry, SegmentState};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::tokio_rustls::rustls;
use suppaftp::types::FileType;
use tokio::io::AsyncReadExt;
use tokio::sync::watch;
use url::Url;

const MAX_CHUNK_WRITE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone)]
pub struct FtpProbeInfo {
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub last_modified: Option<String>,
    pub supports_resume: bool,
}

pub struct FtpWorkSpec {
    pub url: String,
    pub site_cred: Option<SiteCredential>,
    pub part_path: PathBuf,
    pub allow_local_network: bool,
    pub resume_offset: u64,
    pub expected_total_bytes: Option<u64>,
    pub counters: Arc<SegmentCounters>,
    pub limiter: BandwidthLimiter,
    pub cancel_rx: watch::Receiver<bool>,
    pub retry_tx: tokio::sync::mpsc::UnboundedSender<RetryLogEntry>,
    pub syncer: Arc<dyn PartSyncer>,
}

fn parse_ftp_target(
    raw_url: &str,
    site_cred: Option<&SiteCredential>,
) -> Result<(bool, String, u16, String, String, String, String), String> {
    let parsed = Url::parse(raw_url).map_err(|e| format!("invalid ftp url: {e}"))?;
    let is_ftps = match parsed.scheme() {
        "ftp" => false,
        "ftps" => true,
        other => return Err(format!("unsupported scheme '{other}'")),
    };
    let host = parsed
        .host_str()
        .ok_or_else(|| "missing ftp host".to_string())?
        .to_string();
    let port = parsed.port().unwrap_or(21);

    let url_user = parsed.username();
    let url_pass = parsed.password();
    let (user, pass) = if !url_user.is_empty() {
        (
            url_user.to_string(),
            url_pass.unwrap_or("magicdown@local").to_string(),
        )
    } else if let Some(sc) = site_cred {
        (sc.username.clone(), sc.password.clone())
    } else {
        ("anonymous".to_string(), "magicdown@local".to_string())
    };

    let raw_path = parsed.path();
    let remote_path = if raw_path.is_empty() || raw_path == "/" {
        return Err("ftp url has no file path".to_string());
    } else {
        raw_path.to_string()
    };

    let filename = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .map(sanitize_windows_filename)
        .unwrap_or_else(|| "download.bin".to_string());

    Ok((is_ftps, host, port, user, pass, remote_path, filename))
}

async fn connect_ftp(
    is_ftps: bool,
    host: &str,
    port: u16,
    user: &str,
    pass: &str,
) -> Result<AsyncRustlsFtpStream, String> {
    let addr = format!("{host}:{port}");
    let mut stream = AsyncRustlsFtpStream::connect(&addr)
        .await
        .map_err(|e| format!("ftp connect failed: {e}"))?;

    if is_ftps {
        let root_store = rustls_native_certs_store();
        let tls_cfg = rustls::ClientConfig::builder()
            .with_root_certificates(root_store)
            .with_no_client_auth();
        let tls_conn = suppaftp::tokio_rustls::TlsConnector::from(Arc::new(tls_cfg));
        let ctx = AsyncRustlsConnector::from(tls_conn);
        stream = stream
            .into_secure(ctx, host)
            .await
            .map_err(|e| format!("ftps tls handshake failed: {e}"))?;
    }

    stream
        .login(user, pass)
        .await
        .map_err(|e| format!("ftp login failed: {e}"))?;
    stream
        .transfer_type(FileType::Binary)
        .await
        .map_err(|e| format!("ftp TYPE I failed: {e}"))?;

    Ok(stream)
}

pub fn rustls_native_certs_store() -> rustls::RootCertStore {
    let mut store = rustls::RootCertStore::empty();
    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    store
}

/// Probes an `ftp://` or `ftps://` resource for `SIZE` and `MDTM`.
pub async fn probe_ftp(
    raw_url: &str,
    site_cred: Option<&SiteCredential>,
    allow_local_network: bool,
) -> Result<FtpProbeInfo, String> {
    validate_url_target(raw_url, allow_local_network)
        .await
        .map_err(|e| e.to_string())?;
    let (is_ftps, host, port, user, pass, remote_path, filename) =
        parse_ftp_target(raw_url, site_cred)?;

    let mut ftp = connect_ftp(is_ftps, &host, port, &user, &pass).await?;
    let total_bytes = ftp.size(&remote_path).await.ok().map(|v| v as u64);
    let last_modified = ftp.mdtm(&remote_path).await.ok().map(|dt| dt.to_string());
    let _ = ftp.quit().await;

    Ok(FtpProbeInfo {
        filename,
        total_bytes,
        last_modified,
        supports_resume: total_bytes.is_some(),
    })
}

/// Downloads an `ftp://` or `ftps://` file into `.magicpart`, supporting `REST` resume,
/// `BandwidthLimiter`, and cancellation.
pub async fn run_ftp_worker(spec: FtpWorkSpec) -> WorkerOutcome {
    if *spec.cancel_rx.borrow() {
        spec.counters.set_state(SegmentState::Pending);
        return WorkerOutcome::Paused;
    }

    if let Err(e) = validate_url_target(&spec.url, spec.allow_local_network).await {
        spec.counters.set_state(SegmentState::Failed);
        return WorkerOutcome::Failed(e.to_string());
    }

    let (is_ftps, host, port, user, pass, remote_path, _) =
        match parse_ftp_target(&spec.url, spec.site_cred.as_ref()) {
            Ok(v) => v,
            Err(e) => {
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(e);
            }
        };

    let mut ftp = match connect_ftp(is_ftps, &host, port, &user, &pass).await {
        Ok(f) => f,
        Err(e) => {
            spec.counters.set_state(SegmentState::Failed);
            return WorkerOutcome::Failed(e);
        }
    };

    let mut write_offset = spec.resume_offset;
    if write_offset > 0 {
        if let Err(e) = ftp.resume_transfer(write_offset as usize).await {
            let _ = spec.retry_tx.send(RetryLogEntry {
                timestamp_ms: 0,
                segment_index: Some(0),
                message: format!("FTP REST {write_offset} failed ({e}); restarting from 0"),
            });
            write_offset = 0;
            spec.counters.reset_progress();
        }
    }

    spec.counters.set_state(SegmentState::Active);

    let part_path = spec.part_path.clone();
    let file = match tokio::task::spawn_blocking(move || open_segment_handle(&part_path)).await {
        Ok(Ok(f)) => Arc::new(f),
        Ok(Err(e)) => {
            let _ = ftp.quit().await;
            spec.counters.set_state(SegmentState::Failed);
            return WorkerOutcome::Failed(format!("open part file failed: {e}"));
        }
        Err(e) => {
            let _ = ftp.quit().await;
            spec.counters.set_state(SegmentState::Failed);
            return WorkerOutcome::Failed(format!("join error: {e}"));
        }
    };

    let mut data_stream = match ftp.retr_as_stream(&remote_path).await {
        Ok(s) => s,
        Err(e) => {
            drop(file);
            let _ = ftp.quit().await;
            spec.counters.set_state(SegmentState::Failed);
            return WorkerOutcome::Failed(format!("ftp RETR failed: {e}"));
        }
    };

    let mut buf = vec![0u8; MAX_CHUNK_WRITE_BYTES];
    let mut cancel_rx = spec.cancel_rx.clone();
    let mut bytes_since_sync: u64 = 0;
    let mut last_sync = Instant::now();
    let mut last_write_done = Instant::now();
    // FTP uses a single connection; no cross-worker flush storm to coalesce, so never delay.
    let flush = Arc::new(FileFlushCoordinator::with_interval(Duration::ZERO));

    loop {
        let read_res = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    best_effort_ftp_sync(&file, &spec, &flush, write_offset, last_write_done).await;
                    drop(file);
                    drop(data_stream);
                    let _ = ftp.quit().await;
                    spec.counters.set_state(SegmentState::Pending);
                    return WorkerOutcome::Paused;
                }
                continue;
            }
            r = data_stream.read(&mut buf) => r,
        };

        let n = match read_res {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                best_effort_ftp_sync(&file, &spec, &flush, write_offset, last_write_done).await;
                drop(file);
                drop(data_stream);
                let _ = ftp.quit().await;
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(format!("ftp stream read error: {e}"));
            }
        };

        spec.limiter.acquire(n as u64).await;
        if *cancel_rx.borrow() {
            best_effort_ftp_sync(&file, &spec, &flush, write_offset, last_write_done).await;
            drop(file);
            drop(data_stream);
            let _ = ftp.quit().await;
            spec.counters.set_state(SegmentState::Pending);
            return WorkerOutcome::Paused;
        }

        let f_clone = Arc::clone(&file);
        let c_clone = Arc::clone(&spec.counters);
        let chunk = buf[..n].to_vec();
        let chunk_len = n as u64;
        let off = write_offset;
        let write_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            let _gate = c_clone
                .write_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            write_all_at(&f_clone, off, &chunk)?;
            c_clone
                .downloaded
                .store(off + chunk_len, Ordering::Release);
            Ok(())
        })
        .await;

        match write_res {
            Ok(Ok(())) => {
                write_offset += chunk_len;
                last_write_done = Instant::now();
                bytes_since_sync = bytes_since_sync.saturating_add(chunk_len);
                if bytes_since_sync >= SYNC_BYTES_THRESHOLD || last_sync.elapsed() >= SYNC_INTERVAL
                {
                    if let Err(e) = sync_part_watermark(
                        &file,
                        &spec.counters,
                        &spec.syncer,
                        &flush,
                        write_offset,
                        last_write_done,
                        true,
                    )
                    .await
                    {
                        tracing::warn!("ftp periodic part-file sync failed: {e}");
                    }
                    bytes_since_sync = 0;
                    last_sync = Instant::now();
                }
            }
            Ok(Err(e)) => {
                drop(file);
                drop(data_stream);
                let _ = ftp.quit().await;
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(format!("disk write error: {e}"));
            }
            Err(e) => {
                drop(file);
                drop(data_stream);
                let _ = ftp.quit().await;
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(format!("blocking write join error: {e}"));
            }
        }
    }

    let final_sync = sync_part_watermark(
        &file,
        &spec.counters,
        &spec.syncer,
        &flush,
        write_offset,
        last_write_done,
        false,
    )
    .await;
    drop(file);
    if let Err(e) = final_sync {
        drop(data_stream);
        let _ = ftp.quit().await;
        spec.counters.set_state(SegmentState::Failed);
        return WorkerOutcome::Failed(format!("ftp part file sync failed: {e}"));
    }
    if let Err(e) = data_stream.finish().await {
        let _ = ftp.quit().await;
        spec.counters.set_state(SegmentState::Failed);
        return WorkerOutcome::Failed(format!("ftp finalize transfer failed: {e}"));
    }
    let _ = ftp.quit().await;

    let final_downloaded = spec.counters.downloaded.load(Ordering::Acquire);
    if let Some(total) = spec.expected_total_bytes
        && final_downloaded < total
    {
        spec.counters.set_state(SegmentState::Failed);
        return WorkerOutcome::Failed(format!(
            "ftp transfer truncated: received {final_downloaded} of {total} bytes"
        ));
    }

    spec.counters.set_state(SegmentState::Done);
    WorkerOutcome::Completed
}

async fn best_effort_ftp_sync(
    file: &Arc<std::fs::File>,
    spec: &FtpWorkSpec,
    flush: &Arc<FileFlushCoordinator>,
    write_offset: u64,
    write_done: Instant,
) {
    if let Err(e) = sync_part_watermark(
        file,
        &spec.counters,
        &spec.syncer,
        flush,
        write_offset,
        write_done,
        false,
    )
    .await
    {
        tracing::warn!("ftp pause/cancel part-file sync failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_win::{OsPartSyncer, open_or_create_magicpart};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[test]
    fn ftps_root_cert_store_is_populated_with_ca_roots() {
        let store = rustls_native_certs_store();
        assert!(
            !store.is_empty(),
            "FTPS RootCertStore must contain trusted CA roots"
        );
    }

    async fn spawn_mock_ftp(payload: Vec<u8>, finalize_reply: &'static str) -> u16 {
        let ctrl_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let Ok((stream, _)) = ctrl_listener.accept().await else {
                return;
            };
            let (r, mut w) = stream.into_split();
            let mut reader = BufReader::new(r);
            let _ = w.write_all(b"220 Mock FTP ready\r\n").await;

            let mut data_listener: Option<TcpListener> = None;
            let mut line = String::new();
            loop {
                line.clear();
                let Ok(n) = reader.read_line(&mut line).await else {
                    break;
                };
                if n == 0 {
                    break;
                }
                let upper = line.trim().to_ascii_uppercase();
                if upper.starts_with("USER ") {
                    let _ = w.write_all(b"331 OK\r\n").await;
                } else if upper.starts_with("PASS ") {
                    let _ = w.write_all(b"230 Logged in\r\n").await;
                } else if upper.starts_with("TYPE ") {
                    let _ = w.write_all(b"200 Type set\r\n").await;
                } else if upper.starts_with("PASV") {
                    let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let dp = dl.local_addr().unwrap().port();
                    let p1 = dp / 256;
                    let p2 = dp % 256;
                    data_listener = Some(dl);
                    let resp = format!("227 Entering Passive Mode (127,0,0,1,{p1},{p2})\r\n");
                    let _ = w.write_all(resp.as_bytes()).await;
                } else if upper.starts_with("RETR ") {
                    let _ = w.write_all(b"150 Opening data connection\r\n").await;
                    if let Some(dl) = data_listener.take()
                        && let Ok((mut ds, _)) = dl.accept().await
                    {
                        let _ = ds.write_all(&payload).await;
                        let _ = ds.shutdown().await;
                    }
                    let _ = w.write_all(finalize_reply.as_bytes()).await;
                } else if upper.starts_with("QUIT") {
                    let _ = w.write_all(b"221 Bye\r\n").await;
                    break;
                } else {
                    let _ = w.write_all(b"502 Not implemented\r\n").await;
                }
            }
        });
        ctrl_port
    }

    #[tokio::test]
    async fn ftp_worker_fails_on_426_finalize_error_and_truncated_stream() {
        let dir = std::env::temp_dir().join(format!("magicdown-ftp-test-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Server sends 426 transfer aborted on finalize_retr_stream
        let port_err = spawn_mock_ftp(b"partial-bytes".to_vec(), "426 Transfer aborted\r\n").await;
        let part1 = dir.join("p1.magicpart");
        open_or_create_magicpart(&part1, Some(13)).unwrap();
        let (_tx, rx) = watch::channel(false);
        let (rtx, _rrx) = tokio::sync::mpsc::unbounded_channel();
        let out1 = run_ftp_worker(FtpWorkSpec {
            url: format!("ftp://127.0.0.1:{port_err}/file.bin"),
            site_cred: None,
            part_path: part1,
            allow_local_network: true,
            resume_offset: 0,
            expected_total_bytes: Some(13),
            counters: Arc::new(SegmentCounters::new(0, 0, 12, 0, SegmentState::Pending)),
            limiter: BandwidthLimiter::new(None),
            cancel_rx: rx,
            retry_tx: rtx,
            syncer: Arc::new(OsPartSyncer),
        })
        .await;
        assert!(matches!(out1, WorkerOutcome::Failed(ref m) if m.contains("finalize")));

        // 2. Server sends 226 OK but stream closed early with fewer bytes than expected_total_bytes
        let port_trunc = spawn_mock_ftp(b"short".to_vec(), "226 Transfer complete\r\n").await;
        let part2 = dir.join("p2.magicpart");
        open_or_create_magicpart(&part2, Some(100)).unwrap();
        let (_tx2, rx2) = watch::channel(false);
        let (rtx2, _rrx2) = tokio::sync::mpsc::unbounded_channel();
        let out2 = run_ftp_worker(FtpWorkSpec {
            url: format!("ftp://127.0.0.1:{port_trunc}/file.bin"),
            site_cred: None,
            part_path: part2,
            allow_local_network: true,
            resume_offset: 0,
            expected_total_bytes: Some(100),
            counters: Arc::new(SegmentCounters::new(0, 0, 99, 0, SegmentState::Pending)),
            limiter: BandwidthLimiter::new(None),
            cancel_rx: rx2,
            retry_tx: rtx2,
            syncer: Arc::new(OsPartSyncer),
        })
        .await;
        assert!(matches!(out2, WorkerOutcome::Failed(ref m) if m.contains("truncated")));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

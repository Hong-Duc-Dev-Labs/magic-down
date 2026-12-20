use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use bytes::Bytes;
use futures_util::stream;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

#[derive(Clone)]
pub struct TestServerConfig {
    pub payload: Arc<Vec<u8>>,
    pub supports_range: bool,
    pub max_concurrent_connections: Option<usize>,
    /// Delay per 64 KiB chunk on the first GET request (simulates slow-tail connection).
    pub slow_first_connection_delay_ms: u64,
    /// Optional fixed delay before sending response body on every GET request.
    pub per_request_delay_ms: u64,
    /// Optional delay before answering HEAD requests (useful for in-probe state tests).
    pub head_delay_ms: u64,
    /// Optional delay per 64 KiB body chunk (simulates a slow multi-connection transfer).
    pub body_chunk_delay_ms: u64,
    pub drop_after_bytes: Option<u64>,
    pub redirect_to: Option<String>,
    pub etag: String,
    /// When set, requests whose `User-Agent` does not contain this substring get HTTP 403.
    pub required_user_agent_contains: Option<String>,
    /// Optional `Content-Disposition` header echoed on HEAD and GET responses.
    pub content_disposition: Option<String>,
}

impl Default for TestServerConfig {
    fn default() -> Self {
        Self {
            payload: Arc::new(Vec::new()),
            supports_range: true,
            max_concurrent_connections: None,
            slow_first_connection_delay_ms: 0,
            per_request_delay_ms: 0,
            head_delay_ms: 0,
            body_chunk_delay_ms: 0,
            drop_after_bytes: None,
            redirect_to: None,
            etag: "\"test-v1\"".to_string(),
            required_user_agent_contains: None,
            content_disposition: None,
        }
    }
}

#[derive(Default)]
pub struct TestServerStats {
    pub total_requests: AtomicUsize,
    pub get_requests: AtomicUsize,
    pub active_connections: AtomicUsize,
    pub max_observed_connections: AtomicUsize,
    pub rate_limited_429_count: AtomicUsize,
    /// Every header pair seen on HEAD/GET, for fingerprint assertions.
    pub captured_headers: Mutex<Vec<(String, String)>>,
}

struct HttpState {
    cfg: TestServerConfig,
    stats: Arc<TestServerStats>,
}

struct ActiveConnGuard(Arc<TestServerStats>);
impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

pub async fn start_http_test_server(
    cfg: TestServerConfig,
) -> (SocketAddr, Arc<TestServerStats>, tokio::task::JoinHandle<()>) {
    let stats = Arc::new(TestServerStats::default());
    let state = Arc::new(HttpState {
        cfg,
        stats: Arc::clone(&stats),
    });

    let app = Router::new()
        .route("/file.bin", get(handle_get).head(handle_head))
        .with_state(state);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (addr, stats, handle)
}

fn user_agent_allowed(cfg: &TestServerConfig, headers: &HeaderMap) -> bool {
    match cfg.required_user_agent_contains.as_deref() {
        Some(required) => headers
            .get(header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ua| ua.contains(required)),
        None => true,
    }
}

fn record_headers(stats: &TestServerStats, headers: &HeaderMap) {
    let mut buf = stats.captured_headers.try_lock().ok();
    if let Some(buf) = buf.as_mut() {
        for (k, v) in headers {
            if let Ok(v) = v.to_str() {
                buf.push((k.as_str().to_ascii_lowercase(), v.to_string()));
            }
        }
    }
}

async fn handle_head(State(st): State<Arc<HttpState>>, headers: HeaderMap) -> Response {
    st.stats.total_requests.fetch_add(1, Ordering::SeqCst);
    record_headers(&st.stats, &headers);
    if !user_agent_allowed(&st.cfg, &headers) {
        st.stats.rate_limited_429_count.fetch_add(1, Ordering::SeqCst);
        return StatusCode::FORBIDDEN.into_response();
    }
    if st.cfg.head_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(st.cfg.head_delay_ms)).await;
    }
    if let Some(ref target) = st.cfg.redirect_to {
        return (StatusCode::FOUND, [(header::LOCATION, target.clone())]).into_response();
    }
    let len = st.cfg.payload.len().to_string();
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_LENGTH, len)
        .header(header::ETAG, &st.cfg.etag);
    if st.cfg.supports_range {
        builder = builder.header(header::ACCEPT_RANGES, "bytes");
    }
    if let Some(disposition) = &st.cfg.content_disposition {
        builder = builder.header(header::CONTENT_DISPOSITION, disposition);
    }
    builder.body(Body::empty()).unwrap()
}

async fn handle_get(State(st): State<Arc<HttpState>>, headers: HeaderMap) -> Response {
    st.stats.total_requests.fetch_add(1, Ordering::SeqCst);
    let get_idx = st.stats.get_requests.fetch_add(1, Ordering::SeqCst);
    record_headers(&st.stats, &headers);
    if !user_agent_allowed(&st.cfg, &headers) {
        return StatusCode::FORBIDDEN.into_response();
    }

    if let Some(ref target) = st.cfg.redirect_to {
        return (StatusCode::FOUND, [(header::LOCATION, target.clone())]).into_response();
    }

    let cur = st.stats.active_connections.fetch_add(1, Ordering::SeqCst) + 1;
    st.stats.max_observed_connections.fetch_max(cur, Ordering::SeqCst);
    let _guard = ActiveConnGuard(Arc::clone(&st.stats));

    if let Some(cap) = st.cfg.max_concurrent_connections {
        if cur > cap {
            st.stats.rate_limited_429_count.fetch_add(1, Ordering::SeqCst);
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::RETRY_AFTER, "0")],
                "too many connections",
            )
                .into_response();
        }
    }

    if st.cfg.per_request_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(st.cfg.per_request_delay_ms)).await;
    }

    let total = st.cfg.payload.len() as u64;
    let range_hdr = headers.get(header::RANGE).and_then(|v| v.to_str().ok());

    let (status, start, end) = if st.cfg.supports_range {
        if let Some(r) = range_hdr.and_then(|h| parse_range(h, total)) {
            (StatusCode::PARTIAL_CONTENT, r.0, r.1)
        } else {
            (StatusCode::OK, 0, total.saturating_sub(1))
        }
    } else {
        (StatusCode::OK, 0, total.saturating_sub(1))
    };

    let mut slice_end = end;
    if let Some(drop_at) = st.cfg.drop_after_bytes {
        let cap_end = start.saturating_add(drop_at).saturating_sub(1);
        if cap_end < slice_end {
            slice_end = cap_end;
        }
    }

    let chunk_delay_ms = if get_idx == 0 {
        st.cfg.slow_first_connection_delay_ms
    } else {
        0
    };
    let body_chunk_delay_ms = st.cfg.body_chunk_delay_ms;

    let payload = Arc::clone(&st.cfg.payload);
    let declared_len = if total == 0 {
        0
    } else {
        end.saturating_sub(start) + 1
    };

    let body_stream = stream::unfold(
        (start, slice_end, _guard),
        move |(pos, lim, guard)| {
            let p = Arc::clone(&payload);
            async move {
                if pos > lim || pos >= p.len() as u64 {
                    drop(guard);
                    return None;
                }
                if chunk_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(chunk_delay_ms)).await;
                }
                if body_chunk_delay_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(body_chunk_delay_ms)).await;
                }
                let next_end = (pos + 64 * 1024 - 1).min(lim).min((p.len() - 1) as u64);
                let chunk = Bytes::copy_from_slice(&p[pos as usize..=next_end as usize]);
                Some((Ok::<Bytes, std::io::Error>(chunk), (next_end + 1, lim, guard)))
            }
        },
    );

    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, declared_len.to_string())
        .header(header::ETAG, &st.cfg.etag);
    if status == StatusCode::PARTIAL_CONTENT {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {start}-{end}/{total}"));
    }
    if let Some(disposition) = &st.cfg.content_disposition {
        builder = builder.header(header::CONTENT_DISPOSITION, disposition);
    }
    builder.body(Body::from_stream(body_stream)).unwrap()
}

fn parse_range(hdr: &str, total: u64) -> Option<(u64, u64)> {
    let rest = hdr.strip_prefix("bytes=")?;
    let (s_str, e_str) = rest.split_once('-')?;
    let start: u64 = s_str.parse().ok()?;
    let end: u64 = if e_str.is_empty() {
        total.saturating_sub(1)
    } else {
        e_str.parse::<u64>().ok()?.min(total.saturating_sub(1))
    };
    if start <= end && start < total {
        Some((start, end))
    } else {
        None
    }
}

#[derive(Default)]
pub struct FtpServerStats {
    pub rest_offsets: Mutex<Vec<u64>>,
    pub retr_count: AtomicUsize,
}

/// Starts a lightweight local FTP server supporting `USER`, `PASS`, `TYPE`, `SIZE`, `MDTM`,
/// `PASV`, `EPSV`, `REST`, `RETR`, and `QUIT`.
pub async fn start_ftp_test_server(
    payload: Arc<Vec<u8>>,
    expected_user: Option<String>,
    expected_pass: Option<String>,
) -> (SocketAddr, Arc<FtpServerStats>, tokio::task::JoinHandle<()>) {
    let stats = Arc::new(FtpServerStats::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let st = Arc::clone(&stats);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((socket, _)) = listener.accept().await else {
                break;
            };
            let p = Arc::clone(&payload);
            let s = Arc::clone(&st);
            let eu = expected_user.clone();
            let ep = expected_pass.clone();
            tokio::spawn(async move {
                handle_ftp_client(socket, p, s, eu, ep).await;
            });
        }
    });

    (addr, stats, handle)
}

async fn handle_ftp_client(
    socket: tokio::net::TcpStream,
    payload: Arc<Vec<u8>>,
    stats: Arc<FtpServerStats>,
    expected_user: Option<String>,
    expected_pass: Option<String>,
) {
    let (read_half, mut write_half) = socket.into_split();
    let mut reader = BufReader::new(read_half);
    let _ = write_half.write_all(b"220 MagicDown Test FTP Ready\r\n").await;

    let mut line = String::new();
    let mut authed_user = String::new();
    let mut rest_offset: u64 = 0;
    let mut passive_listener: Option<TcpListener> = None;

    loop {
        line.clear();
        let n = match reader.read_line(&mut line).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        if n == 0 {
            break;
        }
        let cmd_line = line.trim_end_matches(['\r', '\n']);
        let (verb, arg) = cmd_line
            .split_once(' ')
            .map(|(v, a)| (v.to_ascii_uppercase(), a.trim()))
            .unwrap_or_else(|| (cmd_line.to_ascii_uppercase(), ""));

        match verb.as_str() {
            "USER" => {
                authed_user = arg.to_string();
                let _ = write_half.write_all(b"331 Password required\r\n").await;
            }
            "PASS" => {
                let ok_user = expected_user
                    .as_deref()
                    .map(|u| u == authed_user)
                    .unwrap_or(true);
                let ok_pass = expected_pass.as_deref().map(|p| p == arg).unwrap_or(true);
                if ok_user && ok_pass {
                    let _ = write_half.write_all(b"230 Login successful\r\n").await;
                } else {
                    let _ = write_half.write_all(b"530 Login incorrect\r\n").await;
                }
            }
            "TYPE" => {
                let _ = write_half.write_all(b"200 Type set\r\n").await;
            }
            "SIZE" => {
                let msg = format!("213 {}\r\n", payload.len());
                let _ = write_half.write_all(msg.as_bytes()).await;
            }
            "MDTM" => {
                let _ = write_half.write_all(b"213 20261208120000\r\n").await;
            }
            "PASV" => {
                let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = dl.local_addr().unwrap().port();
                passive_listener = Some(dl);
                let msg = format!("227 Entering Passive Mode (127,0,0,1,{},{})\r\n", port >> 8, port & 0xff);
                let _ = write_half.write_all(msg.as_bytes()).await;
            }
            "EPSV" => {
                let dl = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = dl.local_addr().unwrap().port();
                passive_listener = Some(dl);
                let msg = format!("229 Entering Extended Passive Mode (|||{port}|)\r\n");
                let _ = write_half.write_all(msg.as_bytes()).await;
            }
            "REST" => {
                rest_offset = arg.parse().unwrap_or(0);
                stats.rest_offsets.lock().await.push(rest_offset);
                let msg = format!("350 Restarting at {rest_offset}\r\n");
                let _ = write_half.write_all(msg.as_bytes()).await;
            }
            "RETR" => {
                stats.retr_count.fetch_add(1, Ordering::SeqCst);
                let Some(dl) = passive_listener.take() else {
                    let _ = write_half.write_all(b"425 Use PASV first\r\n").await;
                    continue;
                };
                let _ = write_half
                    .write_all(b"150 Opening BINARY mode data connection\r\n")
                    .await;
                if let Ok((mut data_sock, _)) = dl.accept().await {
                    let off = (rest_offset as usize).min(payload.len());
                    rest_offset = 0;
                    let _ = data_sock.write_all(&payload[off..]).await;
                    let _ = data_sock.shutdown().await;
                }
                let _ = write_half.write_all(b"226 Transfer complete\r\n").await;
            }
            "QUIT" => {
                let _ = write_half.write_all(b"221 Goodbye\r\n").await;
                break;
            }
            _ => {
                let _ = write_half.write_all(b"200 OK\r\n").await;
            }
        }
    }
}

/// Starts a minimal local HTTP forward proxy (`GET http://host:port/path` and `CONNECT host:port`)
/// that counts proxied requests in the returned `AtomicUsize`.
pub async fn start_http_proxy_test_server(
) -> (SocketAddr, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let count = Arc::new(AtomicUsize::new(0));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let c = Arc::clone(&count);
    let handle = tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                break;
            };
            let c_conn = Arc::clone(&c);
            tokio::spawn(async move {
                proxy_conn(client, c_conn).await;
            });
        }
    });
    (addr, count, handle)
}

async fn proxy_conn(mut client: tokio::net::TcpStream, count: Arc<AtomicUsize>) {
    let mut buf = vec![0u8; 8192];
    let n = match client.read(&mut buf).await {
        Ok(0) | Err(_) => return,
        Ok(n) => n,
    };
    let req_str = String::from_utf8_lossy(&buf[..n]);
    let Some(first_line) = req_str.lines().next() else {
        return;
    };
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return;
    }
    count.fetch_add(1, Ordering::SeqCst);

    if parts[0].eq_ignore_ascii_case("CONNECT") {
        let target = parts[1];
        if let Ok(mut upstream) = tokio::net::TcpStream::connect(target).await {
            let _ = client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        }
    } else if let Some(rest) = parts[1].strip_prefix("http://") {
        let (host_port, path) = rest
            .split_once('/')
            .map(|(h, p)| (h, format!("/{p}")))
            .unwrap_or((rest, "/".to_string()));
        if let Ok(mut upstream) = tokio::net::TcpStream::connect(host_port).await {
            let rewritten = req_str.replacen(parts[1], &path, 1);
            let _ = upstream.write_all(rewritten.as_bytes()).await;
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        }
    }
}

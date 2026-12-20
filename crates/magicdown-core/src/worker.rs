use crate::fs_win::{PartSyncer, open_segment_handle, write_all_at};
use crate::probe::{AuthContext, parse_content_range, send_with_safe_redirects};
use crate::throttle::BandwidthLimiter;
use futures_util::StreamExt;
use magicdown_protocol::{RetryLogEntry, SegmentState};
use reqwest::{Client, Method, StatusCode};
use bytes::Bytes;
use std::fs::File;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const MAX_SEGMENT_RETRIES: u32 = 8;
const MAX_CHUNK_WRITE_BYTES: usize = 64 * 1024;

/// Cadence for periodic `sync_data` flushes of an active part-file segment.
pub(crate) const SYNC_INTERVAL: Duration = Duration::from_millis(1500);
/// Byte threshold for periodic `sync_data` flushes of an active part-file segment.
pub(crate) const SYNC_BYTES_THRESHOLD: u64 = 8 * 1024 * 1024;
/// Minimum spacing between whole-file `sync_data` calls shared by all segment workers of one
/// file. `FlushFileBuffers` flushes the entire file, so without sharing, every worker would
/// trigger its own whole-file flush every `SYNC_INTERVAL` (up to ~21 flushes/s at 32 segments).
/// Coalescing caps the file at 2 flushes/s regardless of segment count while writes completed
/// before the last flush started stay immediately publishable.
pub(crate) const SHARED_FLUSH_INTERVAL: Duration = Duration::from_millis(500);

/// Maximum remaining tail bytes eligible for the speculative tail racer.
pub const TAIL_RACE_MAX_BYTES: u64 = 4 * 1024 * 1024;
/// Grace period before a slow/stalled tail connection is raced on a second connection.
pub const TAIL_RACE_GRACE: Duration = Duration::from_millis(400);
/// Upper bound on a single tail racer attempt before it is silently abandoned.
pub const TAIL_RACE_TIMEOUT: Duration = Duration::from_secs(10);
/// Primary throughput below which a small final tail is considered slow enough to race.
pub const TAIL_RACE_SLOW_BPS: u64 = 512 * 1024;

/// Shared atomic progress tracker for one segment.
pub struct SegmentCounters {
    pub index: u8,
    pub start: u64,
    pub end: AtomicU64,
    /// Bytes written to the part file (may still be in the OS page cache). Drives live UI progress.
    pub downloaded: AtomicU64,
    /// Bytes confirmed durable on disk by a successful `sync_data`/`sync_all`.
    /// Never exceeds `downloaded`; only this watermark may be persisted as a resume offset.
    pub synced: AtomicU64,
    pub state: AtomicU8, // 0=Pending, 1=Active, 2=Done, 3=Failed
    /// Serializes positioned writes and syncs for this segment so a concurrent tail racer
    /// can commit its range atomically against the primary worker.
    pub write_gate: StdMutex<()>,
}

impl SegmentCounters {
    pub fn new(index: u8, start: u64, end: u64, downloaded: u64, state: SegmentState) -> Self {
        Self {
            index,
            start,
            end: AtomicU64::new(end),
            downloaded: AtomicU64::new(downloaded),
            synced: AtomicU64::new(downloaded),
            state: AtomicU8::new(encode_state(state)),
            write_gate: StdMutex::new(()),
        }
    }

    pub fn get_end(&self) -> u64 {
        self.end.load(Ordering::Acquire)
    }

    pub fn set_end(&self, new_end: u64) {
        self.end.store(new_end, Ordering::Release);
    }

    pub fn get_downloaded(&self) -> u64 {
        self.downloaded.load(Ordering::Acquire)
    }

    pub fn get_synced(&self) -> u64 {
        self.synced
            .load(Ordering::Acquire)
            .min(self.downloaded.load(Ordering::Acquire))
    }

    /// Advances the durable watermark. Clamped to the bytes already written so a lagging or
    /// stale sync can never publish an offset beyond what was written.
    pub fn publish_synced(&self, written_len: u64) {
        let cap = self.downloaded.load(Ordering::Acquire);
        let _ = self
            .synced
            .fetch_max(written_len.min(cap), Ordering::AcqRel);
    }

    /// Resets written and durable progress together (single-stream retry from byte 0).
    pub fn reset_progress(&self) {
        self.downloaded.store(0, Ordering::Release);
        self.synced.store(0, Ordering::Release);
    }

    pub fn get_state(&self) -> SegmentState {
        decode_state(self.state.load(Ordering::Relaxed))
    }

    pub fn set_state(&self, s: SegmentState) {
        self.state.store(encode_state(s), Ordering::Relaxed);
    }

    /// Live progress snapshot for UI ticks (includes bytes not yet flushed to disk).
    pub fn snapshot(&self) -> magicdown_protocol::SegmentProgress {
        magicdown_protocol::SegmentProgress {
            index: self.index,
            start: self.start,
            end: self.get_end(),
            downloaded: self.downloaded.load(Ordering::Relaxed),
            state: self.get_state(),
        }
    }

    /// Durable snapshot safe to persist to SQLite and reuse as a resume offset. A segment is
    /// never reported `Done` while some of its written bytes are still unsynced.
    pub fn snapshot_synced(&self) -> magicdown_protocol::SegmentProgress {
        let written = self.downloaded.load(Ordering::Acquire);
        let synced = self.synced.load(Ordering::Acquire).min(written);
        let mut state = self.get_state();
        if state == SegmentState::Done && synced < written {
            state = SegmentState::Active;
        }
        magicdown_protocol::SegmentProgress {
            index: self.index,
            start: self.start,
            end: self.get_end(),
            downloaded: synced,
            state,
        }
    }
}

fn encode_state(s: SegmentState) -> u8 {
    match s {
        SegmentState::Pending => 0,
        SegmentState::Active => 1,
        SegmentState::Done => 2,
        SegmentState::Failed => 3,
    }
}

fn decode_state(v: u8) -> SegmentState {
    match v {
        0 => SegmentState::Pending,
        1 => SegmentState::Active,
        2 => SegmentState::Done,
        _ => SegmentState::Failed,
    }
}

/// Outcome of a segment worker run.
#[derive(Debug)]
pub enum WorkerOutcome {
    Completed,
    Paused,
    /// Server ignored `Range` and returned `200 OK`; manager must switch to single-stream mode.
    RangeUnsupportedFallback,
    /// Server returned persistent `429`/`503` rate-limiting.
    RateLimited(String),
    Failed(String),
}

pub struct SegmentWorkSpec {
    pub url: String,
    pub auth: AuthContext,
    pub part_path: PathBuf,
    pub ranged: bool,
    pub allow_local_network: bool,
    pub counters: Arc<SegmentCounters>,
    pub limiter: BandwidthLimiter,
    pub cancel_rx: watch::Receiver<bool>,
    pub retry_tx: tokio::sync::mpsc::UnboundedSender<RetryLogEntry>,
    pub rate_limit_hits: Arc<AtomicU32>,
    pub syncer: Arc<dyn PartSyncer>,
    /// Per-file shared whole-file flush schedule; all workers of one file share one instance.
    pub flush: Arc<FileFlushCoordinator>,
    /// True only when the manager has confirmed a spare connection budget for this file
    /// (user connections > 1, no learned host-cap clamp, and fewer planned workers than the
    /// effective connection limit).
    pub allow_tail_race: bool,
    /// Full resource size when known, used to identify the file's final segment for tail racing.
    pub total_bytes: Option<u64>,
}

/// Serializes whole-file `sync_data` calls for all segment workers of one part file.
///
/// A single flush covers every write that completed before that flush started, so concurrent
/// or closely staggered requests coalesce into one `FlushFileBuffers` per file per interval.
/// A request only skips the flush when a previously started flush is known to have begun after
/// the caller's last write completed; otherwise it waits for the next shared slot and flushes.
pub struct FileFlushCoordinator {
    gate: tokio::sync::Mutex<Option<Instant>>,
    min_interval: Duration,
}

impl FileFlushCoordinator {
    pub(crate) fn new() -> Self {
        Self::with_interval(SHARED_FLUSH_INTERVAL)
    }

    pub(crate) fn with_interval(min_interval: Duration) -> Self {
        Self {
            gate: tokio::sync::Mutex::new(None),
            min_interval,
        }
    }

    pub(crate) async fn sync_covering_write(
        &self,
        file: &Arc<File>,
        syncer: &Arc<dyn PartSyncer>,
        write_done: Instant,
        wait_for_interval: bool,
    ) -> io::Result<()> {
        let mut last_started = self.gate.lock().await;
        if let Some(started) = *last_started {
            // That flush began after this caller's last write completed, so it covered it.
            if started >= write_done {
                return Ok(());
            }
            if wait_for_interval {
                let elapsed = started.elapsed();
                if elapsed < self.min_interval {
                    tokio::time::sleep(self.min_interval - elapsed).await;
                }
            }
        }
        let started = Instant::now();
        let file = Arc::clone(file);
        let syncer = Arc::clone(syncer);
        let res = tokio::task::spawn_blocking(move || syncer.sync_data(&file)).await;
        match res {
            Ok(Ok(())) => {
                *last_started = Some(started);
                Ok(())
            }
            Ok(Err(e)) => Err(e),
            Err(e) => Err(io::Error::other(format!("sync join error: {e}"))),
        }
    }
}

/// Complete tail buffer fetched by a racer connection, not yet written to the part file.
struct TailRaceData {
    rel_start: u64,
    abs_start: u64,
    abs_end: u64,
    bytes: Vec<u8>,
}

enum StreamEvent {
    Cancel,
    RaceDeadline,
    RacerDone(Result<Option<TailRaceData>, tokio::task::JoinError>),
    Chunk(Option<Result<Bytes, reqwest::Error>>),
}

async fn await_racer(
    racer: &mut Option<tokio::task::JoinHandle<Option<TailRaceData>>>,
) -> Result<Option<TailRaceData>, tokio::task::JoinError> {
    match racer.as_mut() {
        Some(handle) => handle.await,
        None => std::future::pending().await,
    }
}

/// Returns `(relative_start, absolute_start, absolute_end)` when the final segment's
/// remaining range is small enough to race on an extra connection.
fn tail_race_plan(spec: &SegmentWorkSpec) -> Option<(u64, u64, u64)> {
    if !spec.ranged || !spec.allow_tail_race {
        return None;
    }
    let total = spec.total_bytes?;
    if total == 0 {
        return None;
    }
    let seg_end = spec.counters.get_end();
    // Only the very last segment of the file is eligible; mid-file segments are covered by
    // dynamic stealing and racing them would distort that scheduler.
    if seg_end.saturating_add(1) != total {
        return None;
    }
    let expected_len = seg_end.saturating_sub(spec.counters.start) + 1;
    let done_rel = spec.counters.downloaded.load(Ordering::Acquire);
    if done_rel >= expected_len {
        return None;
    }
    let remaining = expected_len - done_rel;
    if remaining > TAIL_RACE_MAX_BYTES {
        return None;
    }
    let abs_start = spec.counters.start.saturating_add(done_rel);
    Some((done_rel, abs_start, seg_end))
}

/// Measured primary throughput in bytes per second (clamped to at least 1 ms).
pub(crate) fn measured_speed_bps(bytes: u64, elapsed: Duration) -> u64 {
    if elapsed.is_zero() {
        return 0;
    }
    let ms = elapsed.as_millis().max(1) as u64;
    bytes.saturating_mul(1000) / ms
}

/// Tail racing is only worthwhile when the primary connection is measured slow (including
/// stalled, 0 bytes received); a fast primary would finish sooner and the racer would just
/// duplicate traffic and consume speed-limit budget.
pub(crate) fn tail_race_speed_is_low(bytes_received: u64, elapsed: Duration) -> bool {
    measured_speed_bps(bytes_received, elapsed) < TAIL_RACE_SLOW_BPS
}

/// Fetches `[abs_start, abs_end]` on an extra connection using the same client/profile/auth as
/// the primary worker. Pure network work: never touches the part file or counters, so aborting
/// this task cannot race any on-disk state. Any mismatch, timeout, or network error => `None`.
#[allow(clippy::too_many_arguments)]
async fn fetch_tail_race(
    client: &Client,
    url: &str,
    auth: &AuthContext,
    allow_local_network: bool,
    abs_start: u64,
    abs_end: u64,
    total_bytes: u64,
    rel_start: u64,
    limiter: &BandwidthLimiter,
    cancel_rx: &mut watch::Receiver<bool>,
) -> Option<TailRaceData> {
    let expected_len = abs_end.saturating_sub(abs_start).checked_add(1)?;
    if expected_len == 0 || expected_len > TAIL_RACE_MAX_BYTES {
        return None;
    }
    if *cancel_rx.borrow() {
        return None;
    }
    let range_header = format!("bytes={abs_start}-{abs_end}");
    let (resp, _, _) = send_with_safe_redirects(
        client,
        Method::GET,
        url,
        auth,
        Some(&range_header),
        allow_local_network,
    )
    .await
    .ok()?;

    match resp.status() {
        StatusCode::PARTIAL_CONTENT => {
            let (cr_start, cr_end, cr_total) = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)?;
            if cr_start != abs_start || cr_end != abs_end {
                return None;
            }
            if let Some(total) = cr_total
                && total != total_bytes
            {
                return None;
            }
            if let Some(len) = resp.content_length()
                && len != expected_len
            {
                return None;
            }
        }
        StatusCode::OK => {
            // Accept an ignored Range only when the racer requested the whole file.
            if abs_start != 0 || abs_end.saturating_add(1) != total_bytes {
                return None;
            }
            if let Some(len) = resp.content_length()
                && len != total_bytes
            {
                return None;
            }
        }
        _ => return None,
    }

    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::with_capacity(expected_len as usize);
    let timeout = tokio::time::sleep(TAIL_RACE_TIMEOUT);
    tokio::pin!(timeout);
    loop {
        let next = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    return None;
                }
                continue;
            }
            _ = &mut timeout => return None,
            item = stream.next() => item,
        };
        match next {
            None => break,
            Some(Err(_)) => return None,
            Some(Ok(chunk)) => {
                if chunk.is_empty() {
                    continue;
                }
                limiter.acquire(chunk.len() as u64).await;
                if *cancel_rx.borrow() {
                    return None;
                }
                if buf.len().saturating_add(chunk.len()) > expected_len as usize {
                    return None;
                }
                buf.extend_from_slice(&chunk);
            }
        }
    }
    if buf.len() as u64 != expected_len {
        return None;
    }
    Some(TailRaceData {
        rel_start,
        abs_start,
        abs_end,
        bytes: buf,
    })
}

/// Writes the racer buffer through the same positioned-write path and flush policy as the
/// primary worker. The primary may have advanced since the racer started: only bytes past the
/// primary's current write offset are written, and the primary's already-written prefix is
/// left untouched. Returns `Ok(true)` when committed, `Ok(false)` when stale/superseded.
async fn commit_tail_race(
    data: TailRaceData,
    file: &Arc<File>,
    counters: &Arc<SegmentCounters>,
    syncer: &Arc<dyn PartSyncer>,
) -> io::Result<bool> {
    let file = Arc::clone(file);
    let counters = Arc::clone(counters);
    let syncer = Arc::clone(syncer);
    let joined = tokio::task::spawn_blocking(move || -> io::Result<bool> {
        let _gate = counters
            .write_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // Segment bounds may have changed (dynamic stealing split) while the racer ran.
        if counters.get_end() != data.abs_end {
            return Ok(false);
        }
        let expected_len = data.abs_end.saturating_sub(data.abs_start) + 1;
        if data.bytes.len() as u64 != expected_len {
            return Ok(false);
        }
        let primary_done = counters.downloaded.load(Ordering::Acquire);
        if primary_done < data.rel_start {
            return Ok(false);
        }
        let new_downloaded = data.rel_start + expected_len;
        if primary_done >= new_downloaded {
            return Ok(false);
        }
        // Skip the prefix the primary already wrote while the racer was in flight; commit only
        // bytes past its current offset.
        let skip = (primary_done - data.rel_start) as usize;
        let mut offset = data.abs_start.saturating_add(skip as u64);
        let mut rest = &data.bytes[skip..];
        while !rest.is_empty() {
            let n = rest.len().min(MAX_CHUNK_WRITE_BYTES);
            write_all_at(&file, offset, &rest[..n])?;
            offset += n as u64;
            rest = &rest[n..];
        }
        // Only publish the advanced watermark once the bytes are durable.
        syncer.sync_data(&file)?;
        counters
            .downloaded
            .store(new_downloaded, Ordering::Release);
        counters.publish_synced(new_downloaded);
        Ok(true)
    })
    .await;
    match joined {
        Ok(res) => res,
        Err(e) => Err(io::Error::other(format!(
            "tail racer commit join error: {e}"
        ))),
    }
}

/// Advances the durable watermark only when the sync call actually succeeded.
#[cfg(test)]
pub(crate) fn publish_after_sync(
    counters: &SegmentCounters,
    written_len: u64,
    sync_result: io::Result<()>,
) -> io::Result<()> {
    sync_result?;
    counters.publish_synced(written_len);
    Ok(())
}

/// Flushes the part file through the per-file coordinator and, on success, advances
/// `counters.synced` to `written_len` (relative to the segment start). `write_done` is the
/// instant of the caller's last completed write: a previously started shared flush that began
/// after it already covers this write, so the request coalesces without another OS flush.
pub(crate) async fn sync_part_watermark(
    file: &Arc<File>,
    counters: &Arc<SegmentCounters>,
    syncer: &Arc<dyn PartSyncer>,
    flush: &Arc<FileFlushCoordinator>,
    written_len: u64,
    write_done: Instant,
    wait_for_interval: bool,
) -> io::Result<()> {
    flush
        .sync_covering_write(file, syncer, write_done, wait_for_interval)
        .await?;
    counters.publish_synced(written_len);
    Ok(())
}

/// Executes a single HTTP segment with strict `206` + `Content-Range` verification,
/// `spawn_blocking` positioned writes, write-before-advance atomic counters,
/// periodic `sync_data` watermarking, and adaptive backoff on `429`/`503` and transient
/// network errors.
pub async fn run_segment_worker(client: Client, mut spec: SegmentWorkSpec) -> WorkerOutcome {
    let mut attempt: u32 = 0;

    loop {
        if *spec.cancel_rx.borrow() {
            spec.counters.set_state(SegmentState::Pending);
            return WorkerOutcome::Paused;
        }

        let current_downloaded = spec.counters.downloaded.load(Ordering::Relaxed);
        let seg_end = spec.counters.get_end();
        if spec.ranged {
            let expected_len = seg_end.saturating_sub(spec.counters.start) + 1;
            if current_downloaded >= expected_len {
                spec.counters.set_state(SegmentState::Done);
                return WorkerOutcome::Completed;
            }
        }

        spec.counters.set_state(SegmentState::Active);
        let range_start = spec.counters.start + current_downloaded;
        let range_header = if spec.ranged {
            Some(format!("bytes={}-{}", range_start, seg_end))
        } else {
            None
        };

        let send_res = send_with_safe_redirects(
            &client,
            Method::GET,
            &spec.url,
            &spec.auth,
            range_header.as_deref(),
            spec.allow_local_network,
        )
        .await;

        let resp = match send_res {
            Ok((r, _, _)) => r,
            Err(e) => {
                attempt += 1;
                if matches!(e, crate::probe::ProbeError::Http(ref re) if re.is_connect()) {
                    spec.rate_limit_hits.fetch_add(1, Ordering::Relaxed);
                }
                record_retry(&spec.retry_tx, spec.counters.index, format!("network error: {e}"));
                if attempt > MAX_SEGMENT_RETRIES {
                    spec.counters.set_state(SegmentState::Failed);
                    return WorkerOutcome::Failed(e.to_string());
                }
                if sleep_or_cancel(&mut spec.cancel_rx, backoff_duration(attempt, None)).await {
                    spec.counters.set_state(SegmentState::Pending);
                    return WorkerOutcome::Paused;
                }
                continue;
            }
        };

        let status = resp.status();

        // Adaptive backoff on 429 / 503
        if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
            attempt += 1;
            spec.rate_limit_hits.fetch_add(1, Ordering::Relaxed);
            let retry_after = resp
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            let delay = backoff_duration(attempt, retry_after);
            record_retry(
                &spec.retry_tx,
                spec.counters.index,
                format!("HTTP {} backoff {}ms", status.as_u16(), delay.as_millis()),
            );
            if attempt > MAX_SEGMENT_RETRIES {
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::RateLimited(format!(
                    "server returned HTTP {}",
                    status.as_u16()
                ));
            }
            if sleep_or_cancel(&mut spec.cancel_rx, delay).await {
                spec.counters.set_state(SegmentState::Pending);
                return WorkerOutcome::Paused;
            }
            continue;
        }

        if spec.ranged {
            if status == StatusCode::OK {
                // Critical crash-resume safety: never write a 200 OK body at a ranged offset!
                return WorkerOutcome::RangeUnsupportedFallback;
            }
            if status != StatusCode::PARTIAL_CONTENT {
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(format!(
                    "expected HTTP 206 for ranged request, got {}",
                    status.as_u16()
                ));
            }
            // Validate Content-Range matches requested start
            let cr_valid = resp
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(parse_content_range)
                .map(|(s, _e, _t)| s == range_start)
                .unwrap_or(false);
            if !cr_valid {
                return WorkerOutcome::RangeUnsupportedFallback;
            }
        } else if !status.is_success() {
            spec.counters.set_state(SegmentState::Failed);
            return WorkerOutcome::Failed(format!("HTTP error {}", status.as_u16()));
        }

        // Open independent shared file handle for this worker (offloaded to blocking pool).
        let part_path = spec.part_path.clone();
        let file = match tokio::task::spawn_blocking(move || open_segment_handle(&part_path)).await
        {
            Ok(Ok(f)) => Arc::new(f),
            Ok(Err(e)) => {
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(format!("open part file failed: {e}"));
            }
            Err(e) => {
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(format!("join error: {e}"));
            }
        };

        let mut stream = resp.bytes_stream();
        let mut write_offset = range_start;
        let stream_started = Instant::now();
        let stream_start_offset = range_start;
        let mut last_write_done = Instant::now();
        let mut stream_err: Option<String> = None;
        let mut superseded = false;
        let mut bytes_since_sync: u64 = 0;
        let mut last_sync = Instant::now();
        let mut racer: Option<tokio::task::JoinHandle<Option<TailRaceData>>> = None;
        let mut racer_attempted = false;
        let mut race_deadline = tokio::time::Instant::now() + TAIL_RACE_GRACE;

        'stream: loop {
            let event = tokio::select! {
                biased;
                _ = spec.cancel_rx.changed() => {
                    if *spec.cancel_rx.borrow() {
                        StreamEvent::Cancel
                    } else {
                        continue 'stream;
                    }
                }
                res = await_racer(&mut racer), if racer.is_some() => StreamEvent::RacerDone(res),
                _ = tokio::time::sleep_until(race_deadline), if spec.ranged && spec.allow_tail_race && !racer_attempted => StreamEvent::RaceDeadline,
                item = stream.next() => StreamEvent::Chunk(item),
            };

            match event {
                StreamEvent::Cancel => {
                    if let Some(handle) = racer.take() {
                        handle.abort();
                    }
                    best_effort_sync(
                        &file,
                        &spec.counters,
                        &spec.syncer,
                        &spec.flush,
                        write_offset,
                        last_write_done,
                    )
                    .await;
                    drop(file);
                    spec.counters.set_state(SegmentState::Pending);
                    return WorkerOutcome::Paused;
                }
                StreamEvent::RaceDeadline => {
                    let primary_bytes = write_offset.saturating_sub(stream_start_offset);
                    let slow_enough = tail_race_speed_is_low(primary_bytes, stream_started.elapsed());
                    if slow_enough
                        && let Some((rel_start, abs_start, abs_end)) = tail_race_plan(&spec)
                    {
                        let race_client = client.clone();
                        let race_url = spec.url.clone();
                        let race_auth = spec.auth.clone();
                        let allow_local = spec.allow_local_network;
                        let total = spec.total_bytes.unwrap_or(0);
                        let limiter = spec.limiter.clone();
                        let mut race_cancel = spec.cancel_rx.clone();
                        racer = Some(tokio::spawn(async move {
                            fetch_tail_race(
                                &race_client,
                                &race_url,
                                &race_auth,
                                allow_local,
                                abs_start,
                                abs_end,
                                total,
                                rel_start,
                                &limiter,
                                &mut race_cancel,
                            )
                            .await
                        }));
                        racer_attempted = true;
                    } else {
                        // Re-check later: the primary may slow down after a fast start.
                        race_deadline = tokio::time::Instant::now() + Duration::from_millis(200);
                    }
                    continue 'stream;
                }
                StreamEvent::RacerDone(res) => {
                    racer = None;
                    racer_attempted = true;
                    match res {
                        Ok(Some(data)) => {
                            match commit_tail_race(data, &file, &spec.counters, &spec.syncer)
                                .await
                            {
                                Ok(true) => {
                                    last_write_done = Instant::now();
                                    write_offset = spec
                                        .counters
                                        .start
                                        .saturating_add(spec.counters.get_downloaded());
                                    break 'stream;
                                }
                                Ok(false) => { /* stale racer data: keep primary stream */ }
                                Err(e) => {
                                    drop(file);
                                    spec.counters.set_state(SegmentState::Failed);
                                    return WorkerOutcome::Failed(format!(
                                        "tail racer write failed: {e}"
                                    ));
                                }
                            }
                        }
                        Ok(None) => { /* racer failed, timed out or mismatched: silently ignore */ }
                        Err(_) => { /* racer panicked/aborted: treat as failed racer */ }
                    }
                    continue 'stream;
                }
                StreamEvent::Chunk(None) => break 'stream,
                StreamEvent::Chunk(Some(Err(e))) => {
                    stream_err = Some(e.to_string());
                    break 'stream;
                }
                StreamEvent::Chunk(Some(Ok(mut chunk))) => {
                    if chunk.is_empty() {
                        continue 'stream;
                    }

                    // Clamp chunk to dynamic segment end if ranged (supports live segment stealing)
                    if spec.ranged {
                        let limit = spec.counters.get_end().saturating_add(1);
                        if write_offset >= limit {
                            break 'stream;
                        }
                        let remaining = (limit - write_offset) as usize;
                        if chunk.len() > remaining {
                            chunk = chunk.slice(0..remaining);
                        }
                    }

                    // Write in bounded <= 64 KB slices via spawn_blocking; advance atomic counter ONLY after OS write succeeds.
                    let mut cursor = 0usize;
                    while cursor < chunk.len() {
                        let end_slice = (cursor + MAX_CHUNK_WRITE_BYTES).min(chunk.len());
                        let mut slice = chunk.slice(cursor..end_slice);
                        if spec.ranged {
                            let limit = spec.counters.get_end().saturating_add(1);
                            if write_offset >= limit {
                                break;
                            }
                            let rem = (limit - write_offset) as usize;
                            if slice.len() > rem {
                                slice = slice.slice(0..rem);
                            }
                        }
                        if slice.is_empty() {
                            break;
                        }
                        let slice_len = slice.len() as u64;

                        spec.limiter.acquire(slice_len).await;

                        if *spec.cancel_rx.borrow() {
                            if let Some(handle) = racer.take() {
                                handle.abort();
                            }
                            best_effort_sync(
                                &file,
                                &spec.counters,
                                &spec.syncer,
                                &spec.flush,
                                write_offset,
                                last_write_done,
                            )
                            .await;
                            drop(file);
                            spec.counters.set_state(SegmentState::Pending);
                            return WorkerOutcome::Paused;
                        }

                        let f_clone = Arc::clone(&file);
                        let c_clone = Arc::clone(&spec.counters);
                        let off = write_offset;
                        let write_res = tokio::task::spawn_blocking(move || -> io::Result<bool> {
                            let _gate = c_clone
                                .write_gate
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            // Dynamic stealing may have shortened this segment after the slice
                            // was planned; never write past the current end under the gate.
                            if off.saturating_add(slice_len) > c_clone.get_end().saturating_add(1) {
                                return Ok(false);
                            }
                            let rel = off.saturating_sub(c_clone.start);
                            if c_clone.downloaded.load(Ordering::Acquire) != rel {
                                // Another writer (tail racer) already advanced this segment.
                                return Ok(false);
                            }
                            write_all_at(&f_clone, off, &slice)?;
                            c_clone
                                .downloaded
                                .store(rel + slice_len, Ordering::Release);
                            Ok(true)
                        })
                        .await;

                        match write_res {
                            Ok(Ok(true)) => {
                                write_offset += slice_len;
                                last_write_done = Instant::now();
                                bytes_since_sync = bytes_since_sync.saturating_add(slice_len);
                                if bytes_since_sync >= SYNC_BYTES_THRESHOLD
                                    || last_sync.elapsed() >= SYNC_INTERVAL
                                {
                                    if let Err(e) = sync_part_watermark(
                                        &file,
                                        &spec.counters,
                                        &spec.syncer,
                                        &spec.flush,
                                        write_offset.saturating_sub(spec.counters.start),
                                        last_write_done,
                                        true,
                                    )
                                    .await
                                    {
                                        tracing::warn!(
                                            segment = spec.counters.index,
                                            "periodic part-file sync failed: {e}"
                                        );
                                    }
                                    bytes_since_sync = 0;
                                    last_sync = Instant::now();
                                }
                            }
                            Ok(Ok(false)) => {
                                write_offset = spec
                                    .counters
                                    .start
                                    .saturating_add(spec.counters.get_downloaded());
                                superseded = true;
                                break;
                            }
                            Ok(Err(e)) => {
                                if let Some(handle) = racer.take() {
                                    handle.abort();
                                }
                                drop(file);
                                spec.counters.set_state(SegmentState::Failed);
                                return WorkerOutcome::Failed(format!("disk write error: {e}"));
                            }
                            Err(e) => {
                                if let Some(handle) = racer.take() {
                                    handle.abort();
                                }
                                drop(file);
                                spec.counters.set_state(SegmentState::Failed);
                                return WorkerOutcome::Failed(format!(
                                    "blocking write join error: {e}"
                                ));
                            }
                        }
                        cursor = end_slice;
                    }
                    if superseded {
                        break 'stream;
                    }
                }
            }
        }
        if let Some(handle) = racer.take() {
            handle.abort();
        }

        // Flush any page-cache bytes before retrying, finishing, or pausing so the durable
        // watermark matches what a crash-safe resume may skip.
        let written_rel = write_offset.saturating_sub(spec.counters.start);
        let final_sync = sync_part_watermark(
            &file,
            &spec.counters,
            &spec.syncer,
            &spec.flush,
            written_rel,
            last_write_done,
            false,
        )
        .await;

        // Explicitly drop file handle before retrying or finishing.
        drop(file);

        if let Err(e) = final_sync {
            spec.counters.set_state(SegmentState::Failed);
            return WorkerOutcome::Failed(format!("part file sync failed: {e}"));
        }

        if let Some(err) = stream_err {
            attempt += 1;
            record_retry(&spec.retry_tx, spec.counters.index, format!("stream interrupted: {err}"));
            if !spec.ranged {
                // Single-stream without range cannot resume mid-stream; reset to 0 on retry.
                spec.counters.reset_progress();
            }
            if attempt > MAX_SEGMENT_RETRIES {
                spec.counters.set_state(SegmentState::Failed);
                return WorkerOutcome::Failed(err);
            }
            if sleep_or_cancel(&mut spec.cancel_rx, backoff_duration(attempt, None)).await {
                spec.counters.set_state(SegmentState::Pending);
                return WorkerOutcome::Paused;
            }
            continue;
        }

        // Verify ranged segment completed its full byte count
        if spec.ranged {
            let expected_len = spec.counters.get_end().saturating_sub(spec.counters.start) + 1;
            let got = spec.counters.downloaded.load(Ordering::Acquire);
            if got < expected_len {
                attempt += 1;
                record_retry(
                    &spec.retry_tx,
                    spec.counters.index,
                    format!("short read ({got}/{expected_len} bytes)"),
                );
                if attempt > MAX_SEGMENT_RETRIES {
                    spec.counters.set_state(SegmentState::Failed);
                    return WorkerOutcome::Failed(format!(
                        "segment {} incomplete ({got}/{expected_len})",
                        spec.counters.index
                    ));
                }
                if sleep_or_cancel(&mut spec.cancel_rx, backoff_duration(attempt, None)).await {
                    spec.counters.set_state(SegmentState::Pending);
                    return WorkerOutcome::Paused;
                }
                continue;
            }
        }

        spec.counters.set_state(SegmentState::Done);
        return WorkerOutcome::Completed;
    }
}

async fn best_effort_sync(
    file: &Arc<File>,
    counters: &Arc<SegmentCounters>,
    syncer: &Arc<dyn PartSyncer>,
    flush: &Arc<FileFlushCoordinator>,
    write_offset: u64,
    write_done: Instant,
) {
    let written_rel = write_offset.saturating_sub(counters.start);
    if let Err(e) =
        sync_part_watermark(file, counters, syncer, flush, written_rel, write_done, false).await
    {
        tracing::warn!(segment = counters.index, "pause/cancel part-file sync failed: {e}");
    }
}

fn backoff_duration(attempt: u32, retry_after_secs: Option<u64>) -> Duration {
    if let Some(s) = retry_after_secs {
        return Duration::from_secs(s.clamp(1, 30));
    }
    // Fast initial backoff (150ms, 300ms, 600ms, 1.2s, ..., capped at 10s)
    let ms = 150u64.saturating_mul(1u64 << (attempt.saturating_sub(1)).min(6));
    Duration::from_millis(ms.min(10_000))
}

async fn sleep_or_cancel(cancel_rx: &mut watch::Receiver<bool>, dur: Duration) -> bool {
    tokio::select! {
        biased;
        _ = cancel_rx.changed() => *cancel_rx.borrow(),
        _ = tokio::time::sleep(dur) => *cancel_rx.borrow(),
    }
}

fn record_retry(
    tx: &tokio::sync::mpsc::UnboundedSender<RetryLogEntry>,
    seg_index: u8,
    message: String,
) {
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let _ = tx.send(RetryLogEntry {
        timestamp_ms: ts,
        segment_index: Some(seg_index),
        message,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_win::{OsPartSyncer, open_or_create_magicpart};
    use magicdown_testserver::{TestServerConfig, start_http_test_server};
    use std::sync::atomic::AtomicUsize;
    use uuid::Uuid;

    struct FailingSyncer {
        calls: AtomicUsize,
    }

    impl PartSyncer for FailingSyncer {
        fn sync_data(&self, _file: &File) -> io::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("injected sync failure"))
        }

        fn sync_all(&self, _file: &File) -> io::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::other("injected sync failure"))
        }
    }

    #[test]
    fn durable_watermark_only_advances_after_successful_sync() {
        let c = SegmentCounters::new(0, 0, 999, 0, SegmentState::Active);
        c.downloaded.store(700, Ordering::Release);

        let err = publish_after_sync(&c, 700, Err(io::Error::other("flush failed"))).unwrap_err();
        assert!(err.to_string().contains("flush failed"));
        assert_eq!(c.snapshot().downloaded, 700);
        assert_eq!(c.snapshot_synced().downloaded, 0);

        // A lagging sync may only publish the offset it actually confirmed.
        publish_after_sync(&c, 300, Ok(())).unwrap();
        assert_eq!(c.snapshot_synced().downloaded, 300);

        // Never publish beyond bytes actually written.
        publish_after_sync(&c, 10_000, Ok(())).unwrap();
        assert_eq!(c.snapshot_synced().downloaded, 700);

        // A Done segment is downgraded while some written bytes remain unsynced.
        c.downloaded.store(800, Ordering::Release);
        c.set_state(SegmentState::Done);
        assert_eq!(c.snapshot_synced().state, SegmentState::Active);
        assert_eq!(c.snapshot_synced().downloaded, 700);
    }

    #[tokio::test]
    async fn failed_sync_keeps_persisted_offset_at_synced_and_resume_restarts_from_it() {
        let payload: Arc<Vec<u8>> = Arc::new((0..512 * 1024u32).map(|i| (i * 31) as u8).collect());
        let expected = {
            use sha2::{Digest, Sha256};
            let mut h = Sha256::new();
            h.update(payload.as_slice());
            hex::encode(h.finalize())
        };
        let (addr, _stats, handle) = start_http_test_server(TestServerConfig {
            payload: Arc::clone(&payload),
            supports_range: true,
            ..Default::default()
        })
        .await;
        let url = format!("http://{addr}/file.bin");
        let dir = std::env::temp_dir().join(format!("magicdown-sync-test-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("sync.magicpart");
        open_or_create_magicpart(&part, Some(payload.len() as u64)).unwrap();

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // First run: the OS writes succeed, but every durability flush fails.
        let fail_syncer = Arc::new(FailingSyncer {
            calls: AtomicUsize::new(0),
        });
        let counters = Arc::new(SegmentCounters::new(
            0,
            0,
            payload.len() as u64 - 1,
            0,
            SegmentState::Pending,
        ));
        let (_tx, rx) = watch::channel(false);
        let (rtx, _rrx) = tokio::sync::mpsc::unbounded_channel();
        let out = run_segment_worker(
            client.clone(),
            SegmentWorkSpec {
                url: url.clone(),
                auth: AuthContext::default(),
                part_path: part.clone(),
                ranged: true,
                allow_local_network: true,
                counters: Arc::clone(&counters),
                limiter: BandwidthLimiter::new(None),
                cancel_rx: rx,
                retry_tx: rtx,
                rate_limit_hits: Arc::new(AtomicU32::new(0)),
                syncer: fail_syncer.clone(),
                flush: Arc::new(FileFlushCoordinator::new()),
                allow_tail_race: false,
                total_bytes: Some(payload.len() as u64),
            },
        )
        .await;
        assert!(matches!(out, WorkerOutcome::Failed(ref m) if m.contains("sync")));
        assert!(fail_syncer.calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(counters.snapshot().downloaded, payload.len() as u64);
        // Persisted/resume view must never include unsynced bytes.
        let persisted = counters.snapshot_synced();
        assert_eq!(persisted.downloaded, 0);
        assert_ne!(persisted.state, SegmentState::Done);

        // Resume starts from the persisted synced offset (0) with a working syncer.
        let resumed_counters = Arc::new(SegmentCounters::new(
            persisted.index,
            persisted.start,
            persisted.end,
            persisted.downloaded,
            persisted.state,
        ));
        let (_tx2, rx2) = watch::channel(false);
        let (rtx2, _rrx2) = tokio::sync::mpsc::unbounded_channel();
        let out2 = run_segment_worker(
            client,
            SegmentWorkSpec {
                url,
                auth: AuthContext::default(),
                part_path: part.clone(),
                ranged: true,
                allow_local_network: true,
                counters: Arc::clone(&resumed_counters),
                limiter: BandwidthLimiter::new(None),
                cancel_rx: rx2,
                retry_tx: rtx2,
                rate_limit_hits: Arc::new(AtomicU32::new(0)),
                syncer: Arc::new(OsPartSyncer),
                flush: Arc::new(FileFlushCoordinator::new()),
                allow_tail_race: false,
                total_bytes: Some(payload.len() as u64),
            },
        )
        .await;
        assert!(matches!(out2, WorkerOutcome::Completed));
        assert_eq!(resumed_counters.snapshot_synced().downloaded, payload.len() as u64);
        let actual = {
            use sha2::{Digest, Sha256};
            let bytes = std::fs::read(&part).unwrap();
            let mut h = Sha256::new();
            h.update(&bytes);
            hex::encode(h.finalize())
        };
        assert_eq!(actual, expected);

        let _ = std::fs::remove_dir_all(&dir);
        handle.abort();
    }

    #[test]
    fn tail_race_speed_gate_only_opens_for_measured_slow_primary() {
        // Stalled primary: 0 bytes over the 400 ms grace is slow.
        assert!(tail_race_speed_is_low(0, Duration::from_millis(400)));
        // 64 KiB in 400 ms = 160 KiB/s, below the 512 KiB/s threshold.
        assert!(tail_race_speed_is_low(64 * 1024, Duration::from_millis(400)));
        // 512 KiB in 400 ms = 1.25 MiB/s, fast enough that racing would duplicate traffic.
        assert!(!tail_race_speed_is_low(512 * 1024, Duration::from_millis(400)));
        assert_eq!(measured_speed_bps(0, Duration::ZERO), 0);
        assert_eq!(measured_speed_bps(512 * 1024, Duration::from_millis(500)), 1024 * 1024);
    }

    #[tokio::test]
    async fn commit_tail_race_skips_primary_written_prefix_and_commits_remaining_suffix() {
        let dir = std::env::temp_dir().join(format!("magicdown-tailcommit-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("tail.magicpart");
        let file = Arc::new(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&part)
                .unwrap(),
        );

        let seg_start = 1000u64;
        let total_tail = 1024u64;
        let seg_end = seg_start + total_tail - 1;
        // Primary wrote the first 300 bytes of the tail while the racer was in flight.
        let primary_prefix = vec![0xAAu8; 300];
        write_all_at(&file, seg_start, &primary_prefix).unwrap();
        let counters = Arc::new(SegmentCounters::new(
            0,
            seg_start,
            seg_end,
            300,
            SegmentState::Active,
        ));
        // Racer requested the full tail from rel_start=0 (the primary's offset when it started).
        let racer_bytes: Vec<u8> = (0..total_tail).map(|i| (i % 251) as u8).collect();
        let data = TailRaceData {
            rel_start: 0,
            abs_start: seg_start,
            abs_end: seg_end,
            bytes: racer_bytes.clone(),
        };
        let syncer: Arc<dyn PartSyncer> = Arc::new(OsPartSyncer);
        let committed = commit_tail_race(data, &file, &counters, &syncer)
            .await
            .unwrap();
        assert!(committed);
        assert_eq!(counters.downloaded.load(Ordering::Acquire), total_tail);
        assert_eq!(counters.get_synced(), total_tail);

        let actual = std::fs::read(&part).unwrap();
        let base = seg_start as usize;
        assert_eq!(
            &actual[base..base + 300],
            primary_prefix.as_slice(),
            "primary prefix must not be overwritten by the racer"
        );
        assert_eq!(&actual[base + 300..base + total_tail as usize], &racer_bytes[300..]);

        // A stale racer against changed segment bounds is rejected.
        let stale = TailRaceData {
            rel_start: 0,
            abs_start: seg_start + 1,
            abs_end: seg_end,
            bytes: vec![1u8; total_tail as usize],
        };
        let stale_committed = commit_tail_race(stale, &file, &counters, &syncer)
            .await
            .unwrap();
        assert!(!stale_committed);

        let _ = std::fs::remove_dir_all(&dir);
    }

    struct CountingSyncer {
        calls: AtomicUsize,
    }

    impl PartSyncer for CountingSyncer {
        fn sync_data(&self, _file: &File) -> io::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        fn sync_all(&self, _file: &File) -> io::Result<()> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test]
    async fn shared_flush_coordinator_coalesces_parallel_segment_flushes() {
        let dir = std::env::temp_dir().join(format!("magicdown-flushcoord-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join("flush.magicpart");
        let file = Arc::new(
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .open(&part)
                .unwrap(),
        );
        let syncer = Arc::new(CountingSyncer {
            calls: AtomicUsize::new(0),
        });
        let syncer_dyn: Arc<dyn PartSyncer> = syncer.clone();
        let coordinator = Arc::new(FileFlushCoordinator::with_interval(Duration::from_millis(10)));

        // Simulate all segment workers finishing writes before any flush starts; they request
        // their periodic/final flush simultaneously.
        let write_done = Instant::now();
        let calls = (0..16).map(|_| {
            let file = Arc::clone(&file);
            let syncer = Arc::clone(&syncer_dyn);
            let coordinator = Arc::clone(&coordinator);
            async move {
                coordinator
                    .sync_covering_write(&file, &syncer, write_done, true)
                    .await
            }
        });
        for res in futures_util::future::join_all(calls).await {
            res.unwrap();
        }
        assert_eq!(
            syncer.calls.load(Ordering::SeqCst),
            1,
            "16 concurrent workers must share one whole-file flush"
        );
        // A late request whose writes were covered by that same flush skips too.
        coordinator
            .sync_covering_write(&file, &syncer_dyn, write_done, true)
            .await
            .unwrap();
        assert_eq!(syncer.calls.load(Ordering::SeqCst), 1);
        // A request with writes completed after the last flush start must not skip.
        let later_write = Instant::now();
        coordinator
            .sync_covering_write(&file, &syncer_dyn, later_write, true)
            .await
            .unwrap();
        assert_eq!(
            syncer.calls.load(Ordering::SeqCst),
            2,
            "bytes written after the previous flush began still require a new flush"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}

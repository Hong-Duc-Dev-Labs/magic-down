use crate::batch::{BatchError, MAX_BATCH_URLS, export_download_list, parse_import_list};
use crate::category::{
    CategoryMatchInput, RuleReEvalState, SaveDirSource, infer_name_from_url, resolve_category,
    resolve_save_dir,
};
use crate::clipboard::extract_clipboard_url_candidate_with_rules;
use crate::db::{
    DbActor, DbError, DownloadRecord, HostCapability, ProgressFlushItem, SiteCredential,
    dpapi_encrypt_hex,
};
use crate::fs_win::{
    NON_SPARSE_ALLOC_STEP_BYTES, OsPartSyncer, PartSyncer, finalize_magicpart, magicpart_path,
    open_or_create_magicpart, open_or_create_part, write_all_at,
};
use crate::ftp_worker::{FtpWorkSpec, probe_ftp, run_ftp_worker};
use crate::grabber::{GrabberError, scan_site_with_rules};
use crate::http_client::{HttpClientFactory, apply_profile_to_auth, next_profile, resolve_profile};
use crate::media::{MediaProbeCache, select_acceleratable_direct_url};
use crate::probe::{
    AuthContext, ProbeError, probe_url_with_rules, sanitize_windows_filename, validate_save_dir,
};
use crate::proxy::{ProxyError, build_http_client_async};
use crate::scheduler::{
    PowerActionExecutor, ScheduleTransitionKind, WindowsPowerExecutor, current_local_time_parts,
    next_transitions_after,
};
use crate::throttle::BandwidthLimiter;
use crate::worker::{
    FileFlushCoordinator, SegmentCounters, SegmentWorkSpec, WorkerOutcome, run_segment_worker,
};
use magicdown_protocol::{
    AddDownloadRequest, AppSettings, BatchAddRequest, ClipboardUrlCandidate, DaemonEvent,
    DaemonSnapshot, DownloadDetails, DownloadListFormat, DownloadProgressTick, DownloadQueue,
    DownloadSnapshot, DownloadStatus, DownloadTaskKind, ExportedDownloadItem, LocaleMode,
    CategoryRule, MediaDownloadOptions,
    PROTOCOL_VERSION, PostQueueAction, RetryLogEntry, ScheduleRule, SegmentProgress, SegmentState,
    ClientProfile, SiteGrabRequest, SiteGrabResult, UpdateDownloadRequest, UrlProbeResult,
    redact_headers,
};
use reqwest::Client;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::sync::{Mutex, Notify, RwLock, Semaphore, broadcast, watch};
use tokio::task::JoinSet;
use uuid::Uuid;

const MIN_SEGMENT_BYTES: u64 = 256 * 1024; // 256 KiB minimum per segment

/// Upper bound for the per-host learned connection cap and for requested connections.
const MAX_CONNECTIONS: u8 = 32;

#[derive(Debug, Error)]
pub enum ManagerError {
    #[error("database error: {0}")]
    Db(#[from] DbError),
    #[error("probe error: {0}")]
    Probe(#[from] ProbeError),
    #[error("download not found: {0}")]
    NotFound(String),
    #[error("invalid state: {0}")]
    InvalidState(String),
    #[error("proxy error: {0}")]
    Proxy(#[from] ProxyError),
    #[error("batch error: {0}")]
    Batch(#[from] BatchError),
    #[error("site grabber error: {0}")]
    Grabber(#[from] GrabberError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("unsupported: {0}")]
    Unsupported(String),
}

/// Trust-boundary policy applied when adding a download to `DownloadManager`.
#[derive(Debug, Clone, Copy, Default)]
pub struct DownloadAddPolicy {
    /// Strip caller-supplied `save_dir` completely (browser extensions).
    pub strip_save_dir: bool,
    /// Require `save_dir` to remain strictly inside `settings.default_download_dir`.
    pub enforce_under_root: bool,
    /// Strictly forbid local/private/loopback targets even if `settings.allow_local_network_downloads` is enabled (MCP).
    pub force_disallow_local_network: bool,
}

/// Live progress of a bounded non-sparse part-file allocation pass.
struct AllocationState {
    allocated: AtomicU64,
    #[allow(dead_code)]
    total: u64,
}

struct ActiveTask {
    cancel_tx: watch::Sender<bool>,
    counters: Vec<Arc<SegmentCounters>>,
    total_bytes: Option<u64>,
    total_bytes_atomic: Option<Arc<AtomicU64>>,
    last_bytes: u64,
    last_tick: Instant,
    smoothed_speed_bps: u64,
    /// Set only while a non-sparse part file is being pre-allocated in bounded steps.
    allocating: Option<Arc<AllocationState>>,
}

/// Callback invoked when active download count transitions to 0 (e.g. for `EmptyWorkingSet`).
pub type IdleHook = Arc<dyn Fn() + Send + Sync>;

/// Terminal download outcome plus the current notification preferences.
///
/// Passed to [`StatusNotifyHook`] after a download reaches `Completed` or `Failed`, so a
/// background owner (the daemon) can raise a Windows notification when no UI is connected.
#[derive(Debug, Clone)]
pub struct TerminalNotification {
    pub filename: String,
    pub failed: bool,
    pub error: Option<String>,
    pub toast_enabled: bool,
    pub sound_enabled: bool,
    pub custom_sound: Option<String>,
    pub locale: LocaleMode,
}

/// Callback invoked for `Completed` / `Failed` status transitions.
///
/// It runs on the download task, so it must avoid network/disk I/O: enqueue or show the
/// notification and return. The daemon's Windows implementation may lazily start its balloon
/// worker on the first call.
pub type StatusNotifyHook = Arc<dyn Fn(TerminalNotification) + Send + Sync>;

/// Core orchestrator owning HTTP client, SQLite actor, per-queue semaphores, scheduler, throttle, and event bus.
pub struct DownloadManager {
    db: DbActor,
    client: Arc<RwLock<Client>>,
    clients: Arc<RwLock<HttpClientFactory>>,
    settings: Arc<RwLock<AppSettings>>,
    downloads: Arc<RwLock<HashMap<String, DownloadRecord>>>,
    active: Arc<Mutex<HashMap<String, ActiveTask>>>,
    semaphore: Arc<RwLock<Arc<Semaphore>>>,
    queues: Arc<RwLock<HashMap<String, DownloadQueue>>>,
    queue_semaphores: Arc<RwLock<HashMap<String, Arc<Semaphore>>>>,
    schedules: Arc<RwLock<Vec<ScheduleRule>>>,
    scheduler_notify: Arc<Notify>,
    post_action_cancel: Arc<Mutex<Option<watch::Sender<bool>>>>,
    power_executor: Arc<dyn PowerActionExecutor>,
    exit_requested_tx: watch::Sender<bool>,
    limiter: BandwidthLimiter,
    events_tx: broadcast::Sender<DaemonEvent>,
    idle_hook: Option<IdleHook>,
    media_probe_cache: MediaProbeCache,
    strict_public_ids: Arc<Mutex<HashSet<String>>>,
    status_notify_hook: std::sync::RwLock<Option<StatusNotifyHook>>,
    /// Incremented by every user pause/cancel; lets edit-download distinguish its own stop.
    intent_epoch: Arc<AtomicU64>,
    /// Test-only: force the non-sparse (FAT32/exFAT) allocation path.
    #[cfg(test)]
    force_non_sparse: std::sync::atomic::AtomicBool,
    /// Test-only: override the bounded allocation step size (0 = production default).
    #[cfg(test)]
    allocation_step_override: AtomicU64,
    /// Test-only: delay between allocation steps so pause/cancel can be exercised.
    #[cfg(test)]
    allocation_step_delay_ms: AtomicU64,
}

impl DownloadManager {
    /// Initializes `DownloadManager`, loading persisted downloads, queues, schedules, and settings from SQLite.
    /// Any previously running downloads (e.g. after abrupt crash) are normalized to `Paused`
    /// so they can be cleanly resumed.
    pub async fn new(db_path: PathBuf, idle_hook: Option<IdleHook>) -> Result<Arc<Self>, ManagerError> {
        Self::new_with_power_executor(db_path, idle_hook, Arc::new(WindowsPowerExecutor)).await
    }

    pub async fn new_with_power_executor(
        db_path: PathBuf,
        idle_hook: Option<IdleHook>,
        power_executor: Arc<dyn PowerActionExecutor>,
    ) -> Result<Arc<Self>, ManagerError> {
        let db = DbActor::open(db_path)?;
        let settings = db.load_settings().await?;
        let mut records = db.load_all_downloads().await?;
        let loaded_queues = db.load_queues().await?;
        let loaded_schedules = db.load_schedules().await?;

        let now = now_ms();
        let mut map = HashMap::with_capacity(records.len());
        for rec in records.drain(..) {
            let mut rec = rec;
            if matches!(
                rec.snapshot.status,
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
            ) {
                rec.snapshot.status = DownloadStatus::Paused;
                let _ = db
                    .update_status(
                        rec.snapshot.id.clone(),
                        DownloadStatus::Paused,
                        None,
                        None,
                        now,
                        false,
                    )
                    .await;
            }
            map.insert(rec.snapshot.id.clone(), rec);
        }

        // Disable automatic redirects so probe/worker enforce SSRF + cross-origin credential stripping manually.
        let client = build_http_client_async(&settings.proxy).await.unwrap_or_else(|e| {
            tracing::warn!("invalid saved proxy config ({e}); falling back to direct client");
            Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .connect_timeout(Duration::from_secs(20))
                .pool_idle_timeout(Duration::from_secs(30))
                .build()
                .expect("build fallback reqwest client")
        });

        let default_profile: ClientProfile = settings
            .default_client_profile
            .parse()
            .unwrap_or_default();
        let clients = HttpClientFactory::new(settings.proxy.clone(), default_profile).await;

        let max_conc = settings.max_concurrent_downloads.max(1) as usize;
        let mut queue_map = HashMap::with_capacity(loaded_queues.len());
        let mut queue_sem_map = HashMap::with_capacity(loaded_queues.len());
        for q in loaded_queues {
            let sem = Arc::new(Semaphore::new(q.max_concurrent.max(1) as usize));
            queue_sem_map.insert(q.id.clone(), sem);
            queue_map.insert(q.id.clone(), q);
        }
        let limiter = BandwidthLimiter::new(settings.global_speed_limit_bps);
        let (events_tx, _) = broadcast::channel(256);
        let (exit_requested_tx, _) = watch::channel(false);

        let mgr = Arc::new(Self {
            db,
            client: Arc::new(RwLock::new(client)),
            clients: Arc::new(RwLock::new(clients)),
            settings: Arc::new(RwLock::new(settings)),
            downloads: Arc::new(RwLock::new(map)),
            active: Arc::new(Mutex::new(HashMap::new())),
            semaphore: Arc::new(RwLock::new(Arc::new(Semaphore::new(max_conc)))),
            queues: Arc::new(RwLock::new(queue_map)),
            queue_semaphores: Arc::new(RwLock::new(queue_sem_map)),
            schedules: Arc::new(RwLock::new(loaded_schedules)),
            scheduler_notify: Arc::new(Notify::new()),
            post_action_cancel: Arc::new(Mutex::new(None)),
            power_executor,
            exit_requested_tx,
            limiter,
            events_tx,
            idle_hook,
            media_probe_cache: MediaProbeCache::new(),
            strict_public_ids: Arc::new(Mutex::new(HashSet::new())),
            status_notify_hook: std::sync::RwLock::new(None),
            intent_epoch: Arc::new(AtomicU64::new(0)),
            #[cfg(test)]
            force_non_sparse: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            allocation_step_override: AtomicU64::new(0),
            #[cfg(test)]
            allocation_step_delay_ms: AtomicU64::new(0),
        });

        // Start 200ms coalesced progress broadcaster + 500ms batched DB offset flusher.
        let mgr_bg = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr_bg.progress_loop().await;
        });

        // Start single sleep_until scheduler task (0% idle CPU between transitions).
        let mgr_sched = Arc::clone(&mgr);
        tokio::spawn(async move {
            mgr_sched.scheduler_loop().await;
        });

        Ok(mgr)
    }

    pub fn subscribe_exit(&self) -> watch::Receiver<bool> {
        self.exit_requested_tx.subscribe()
    }

    pub fn request_exit(&self) {
        let _ = self.exit_requested_tx.send(true);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    /// Direct handle to the SQLite actor (used by the aria2 facade for GID mapping and secrets).
    pub fn db(&self) -> &DbActor {
        &self.db
    }

    /// Returns the current in-memory snapshot for a single download.
    pub async fn snapshot_of(&self, id: &str) -> Option<DownloadSnapshot> {
        self.downloads
            .read()
            .await
            .get(id)
            .map(|r| r.snapshot.clone())
    }

    /// Returns the stable aria2 GID for a download, allocating a fresh 16-hex GID on first exposure.
    pub async fn aria2_gid(&self, download_id: &str) -> Result<String, ManagerError> {
        if let Some(existing) = self.db.aria2_gid_for(download_id.to_string()).await? {
            return Ok(existing);
        }
        for _ in 0..8 {
            let candidate = &Uuid::new_v4().simple().to_string()[..16];
            if let Some(gid) = self
                .db
                .aria2_get_or_assign_gid(
                    download_id.to_string(),
                    candidate.to_string(),
                    now_ms(),
                )
                .await?
            {
                return Ok(gid);
            }
        }
        Err(ManagerError::InvalidState(
            "failed to allocate a unique aria2 GID".into(),
        ))
    }

    pub fn media_probe_cache(&self) -> &MediaProbeCache {
        &self.media_probe_cache
    }

    pub async fn settings(&self) -> AppSettings {
        self.settings.read().await.clone()
    }

    pub async fn update_settings(
        &self,
        mut new_settings: AppSettings,
    ) -> Result<AppSettings, ManagerError> {
        new_settings.max_concurrent_downloads = new_settings.max_concurrent_downloads.clamp(1, 16);
        new_settings.default_connections = new_settings.default_connections.clamp(1, 32);

        {
            let existing = self.settings.read().await;
            if new_settings.proxy.has_password && new_settings.proxy.password_dpapi.is_none() {
                new_settings.proxy.password_dpapi = existing.proxy.password_dpapi.clone();
            }
            new_settings.proxy.has_password =
                new_settings.proxy.has_password || new_settings.proxy.password_dpapi.is_some();
        }

        let new_client = build_http_client_async(&new_settings.proxy).await?;
        *self.client.write().await = new_client;
        let default_profile: ClientProfile = new_settings
            .default_client_profile
            .parse()
            .unwrap_or_default();
        *self.clients.write().await =
            HttpClientFactory::new(new_settings.proxy.clone(), default_profile).await;

        self.db.save_settings(new_settings.clone()).await?;
        self.limiter.set_limit(new_settings.global_speed_limit_bps);

        let new_conc = new_settings.max_concurrent_downloads as usize;
        *self.semaphore.write().await = Arc::new(Semaphore::new(new_conc));
        *self.settings.write().await = new_settings.clone();

        let mut redacted_settings = new_settings.clone();
        redacted_settings.proxy = redacted_settings.proxy.redacted();
        let _ = self
            .events_tx
            .send(DaemonEvent::SettingsUpdated(redacted_settings.clone()));
        Ok(redacted_settings)
    }

    pub async fn set_proxy_auth(
        &self,
        username: Option<String>,
        password: String,
    ) -> Result<AppSettings, ManagerError> {
        let mut s = self.settings.read().await.clone();
        s.proxy.username = username.filter(|u| !u.trim().is_empty());
        if password.is_empty() {
            s.proxy.password_dpapi = None;
            s.proxy.has_password = false;
        } else {
            s.proxy.password_dpapi = Some(dpapi_encrypt_hex(&password)?);
            s.proxy.has_password = true;
        }
        self.update_settings(s).await
    }

    pub async fn set_site_credential(
        &self,
        host: String,
        username: String,
        password: String,
    ) -> Result<(), ManagerError> {
        self.db
            .save_site_credential(host, SiteCredential { username, password }, now_ms())
            .await?;
        Ok(())
    }

    pub async fn probe_url(
        &self,
        url: &str,
        auth: &AuthContext,
        filename_hint: Option<&str>,
    ) -> Result<UrlProbeResult, ManagerError> {
        self.probe_url_with_policy(url, auth, filename_hint, None).await
    }

    pub async fn probe_url_with_policy(
        &self,
        url: &str,
        auth: &AuthContext,
        filename_hint: Option<&str>,
        allow_local_override: Option<bool>,
    ) -> Result<UrlProbeResult, ManagerError> {
        let settings = self.settings.read().await.clone();
        let allow_local = match allow_local_override {
            Some(v) => v,
            None => settings.allow_local_network_downloads,
        };
        let profile: ClientProfile = settings
            .default_client_profile
            .parse()
            .unwrap_or_default();
        let factory = self.clients.read().await.clone();
        let attempt = probe_with_profile_retry_with_rules(
            &factory,
            url,
            auth,
            filename_hint,
            allow_local,
            profile,
            &settings.category_rules,
        )
        .await?;
        Ok(attempt.result)
    }

    /// Adds a new download. When `untrusted_source` is true (e.g. Browser Extension HTTP/WS bridge),
    /// `save_dir` is stripped and strictly enforced to stay under the configured `default_download_dir`.
    pub async fn add_download(
        self: &Arc<Self>,
        req: AddDownloadRequest,
        untrusted_source: bool,
    ) -> Result<String, ManagerError> {
        self.add_download_with_policy(
            req,
            DownloadAddPolicy {
                strip_save_dir: untrusted_source,
                enforce_under_root: untrusted_source,
                force_disallow_local_network: false,
            },
        )
        .await
    }

    /// Adds a new download with an explicit `DownloadAddPolicy` (used by MCP and extension callers).
    pub async fn add_download_with_policy(
        self: &Arc<Self>,
        req: AddDownloadRequest,
        policy: DownloadAddPolicy,
    ) -> Result<String, ManagerError> {
        self.add_download_inner(req, policy, true).await
    }

    async fn add_download_inner(
        self: &Arc<Self>,
        req: AddDownloadRequest,
        policy: DownloadAddPolicy,
        emit_snapshot: bool,
    ) -> Result<String, ManagerError> {
        let settings = self.settings.read().await.clone();
        let allow_local =
            !policy.force_disallow_local_network && settings.allow_local_network_downloads;
        // Validate URL scheme/host upfront
        crate::probe::validate_url_target(&req.url, allow_local).await?;

        let initial_name = req
            .filename_hint
            .as_deref()
            .map(sanitize_windows_filename)
            .unwrap_or_else(|| infer_name_from_url(&req.url));
        let rule_decision = resolve_category(
            &settings.category_rules,
            &CategoryMatchInput {
                url: &req.url,
                page_url: req.referrer.as_deref(),
                filename: &initial_name,
            },
        );
        let rule_matched = rule_decision.rule_id.is_some();
        // A user-chosen category overrides the rule result; its folder must not be carried
        // over from the rule that matched the URL when the category changed.
        let category_pinned = req
            .category
            .is_some_and(|chosen| chosen != rule_decision.category);
        let category = req.category.unwrap_or_else(|| match &req.task_kind {
            DownloadTaskKind::Media {
                audio_format: Some(_),
                ..
            } => {
                if rule_matched {
                    rule_decision.category
                } else {
                    magicdown_protocol::DownloadCategory::Music
                }
            }
            DownloadTaskKind::Media { .. } => {
                if rule_matched {
                    rule_decision.category
                } else {
                    magicdown_protocol::DownloadCategory::Videos
                }
            }
            DownloadTaskKind::Http => rule_decision.category,
        });
        let explicit_requested = if policy.strip_save_dir {
            None
        } else {
            req.save_dir.as_deref()
        };
        let rule_folder = if category_pinned {
            None
        } else {
            rule_decision.folder.as_deref()
        };
        let (chosen_dir, dir_source) = resolve_save_dir(
            explicit_requested,
            rule_folder,
            &settings.category_dirs,
            category,
            &settings.default_download_dir,
        );
        let save_dir = validate_resolved_save_dir(
            &chosen_dir,
            dir_source,
            &settings.default_download_dir,
            policy.enforce_under_root,
        )?;

        let id = Uuid::now_v7().to_string();
        if policy.force_disallow_local_network {
            self.strict_public_ids.lock().await.insert(id.clone());
        }
        let now = now_ms();
        let connections = req
            .connections
            .unwrap_or(settings.default_connections)
            .clamp(1, 32);

        let auth = AuthContext {
            headers: req.headers.clone(),
            cookies: req.cookies.clone(),
            referrer: req.referrer.clone(),
            user_agent: req.user_agent.clone(),
        };
        let mut raw_for_redact = auth.headers.clone();
        if let Some(c) = &auth.cookies {
            raw_for_redact.insert("Cookie".into(), c.clone());
        }
        let redacted_headers = redact_headers(&raw_for_redact);

        let initial_status = if req.start_immediately {
            DownloadStatus::Queued
        } else {
            DownloadStatus::Paused
        };

        let requested_profile = match req
            .client_profile
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(raw) => Some(
                raw.parse::<ClientProfile>()
                    .map_err(|e| {
                        ManagerError::InvalidState(format!("unknown client profile: {e}"))
                    })?
                    .to_string(),
            ),
            None => None,
        };

        let record = DownloadRecord {
            snapshot: DownloadSnapshot {
                id: id.clone(),
                url: req.url.clone(),
                filename: initial_name,
                save_dir,
                category,
                task_kind: req.task_kind,
                status: initial_status,
                total_bytes: None,
                downloaded_bytes: 0,
                allocating_bytes: None,
                speed_bps: 0,
                eta_secs: None,
                supports_range: false,
                connections,
                connections_effective: connections,
                connections_clamped_by_host_cap: false,
                segments: Vec::new(),
                error: None,
                expected_sha256: req
                    .expected_sha256
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty()),
                actual_sha256: None,
                queue_id: req
                    .queue_id
                    .map(|q| q.trim().to_string())
                    .filter(|q| !q.is_empty())
                    .unwrap_or_else(|| "main".to_string()),
                client_profile: requested_profile.clone(),
                note: req
                    .note
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty()),
                created_at_ms: now,
                updated_at_ms: now,
            },
            final_url: req.url,
            etag: None,
            last_modified: None,
            content_type: None,
            metadata_json: None,
            retry_log: Vec::new(),
            redacted_headers,
            rule_eval: Some(RuleReEvalState {
                category_pinned,
                save_dir_pinned: dir_source == SaveDirSource::Request,
                enforce_under_root: policy.enforce_under_root,
            }),
        };

        let has_auth = !auth.headers.is_empty()
            || auth.cookies.is_some()
            || auth.referrer.is_some()
            || auth.user_agent.is_some();

        self.db
            .insert_download(record.clone(), if has_auth { Some(auth) } else { None })
            .await?;
        self.downloads
            .write()
            .await
            .insert(id.clone(), record.clone());

        self.emit_status(&id, initial_status, None);
        if emit_snapshot {
            self.emit_snapshot().await;
        }

        if req.start_immediately {
            self.spawn_download_task(id.clone());
        }

        Ok(id)
    }

    pub async fn pause(&self, id: &str) -> Result<(), ManagerError> {
        self.intent_epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(active) = self.active.lock().await.get(id) {
            let _ = active.cancel_tx.send(true);
        }
        let mut dls = self.downloads.write().await;
        let rec = dls
            .get_mut(id)
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        if matches!(
            rec.snapshot.status,
            DownloadStatus::Queued | DownloadStatus::Probing | DownloadStatus::Downloading
        ) {
            rec.snapshot.status = DownloadStatus::Paused;
            rec.snapshot.allocating_bytes = None;
            rec.snapshot.speed_bps = 0;
            rec.snapshot.eta_secs = None;
            let now = now_ms();
            rec.snapshot.updated_at_ms = now;
            self.db
                .update_status(id.to_string(), DownloadStatus::Paused, None, None, now, false)
                .await?;
            self.emit_status(id, DownloadStatus::Paused, None);
        }
        Ok(())
    }

    pub async fn resume(self: &Arc<Self>, id: &str) -> Result<(), ManagerError> {
        {
            let mut dls = self.downloads.write().await;
            let rec = dls
                .get_mut(id)
                .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
            if matches!(
                rec.snapshot.status,
                DownloadStatus::Completed
                    | DownloadStatus::Downloading
                    | DownloadStatus::Queued
                    | DownloadStatus::Probing
                    | DownloadStatus::Merging
            ) {
                return Ok(());
            }
            rec.snapshot.status = DownloadStatus::Queued;
            rec.snapshot.error = None;
            let now = now_ms();
            rec.snapshot.updated_at_ms = now;
            self.db
                .update_status(id.to_string(), DownloadStatus::Queued, None, None, now, false)
                .await?;
            self.emit_status(id, DownloadStatus::Queued, None);
        }
        self.spawn_download_task(id.to_string());
        Ok(())
    }

    /// Edits URL/headers of an existing task in place.
    ///
    /// Validation and probing happen before the worker is stopped, so a rejected edit leaves a
    /// running download untouched. Segments survive only when the size *and* the stored validator
    /// (ETag / Last-Modified) match; otherwise `reset_progress` must be explicit.
    pub async fn update_download(
        self: &Arc<Self>,
        req: UpdateDownloadRequest,
    ) -> Result<(), ManagerError> {
        let rec = self
            .downloads
            .read()
            .await
            .get(&req.id)
            .cloned()
            .ok_or_else(|| ManagerError::NotFound(req.id.clone()))?;

        if req.proxy.is_some() {
            return Err(ManagerError::Unsupported(
                "per-download proxy is not implemented; edit the global proxy in Settings".into(),
            ));
        }
        let status = rec.snapshot.status;
        if matches!(status, DownloadStatus::Completed | DownloadStatus::Cancelled) {
            return Err(ManagerError::InvalidState(
                "completed or cancelled downloads are not editable".into(),
            ));
        }
        let was_active = matches!(
            status,
            DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
        );

        let settings = self.settings.read().await.clone();
        let allow_local = settings.allow_local_network_downloads;
        let explicit_profile = match req.client_profile.as_deref().map(str::trim) {
            Some(raw) if !raw.is_empty() => Some(raw.parse::<ClientProfile>().map_err(|e| {
                ManagerError::InvalidState(format!("unknown client profile: {e}"))
            })?),
            _ => None,
        };
        let new_url = req
            .url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| rec.snapshot.url.clone());
        crate::probe::validate_url_target(&new_url, allow_local).await?;

        let mut auth = self.db.load_auth(req.id.clone()).await?.unwrap_or_default();
        // Tri-state UA/Referer/Cookie: None keeps, Some("") clears, non-empty replaces.
        if let Some(ua) = &req.user_agent {
            auth.user_agent = non_empty_trimmed(ua);
        }
        if let Some(referrer) = &req.referrer {
            auth.referrer = non_empty_trimmed(referrer);
        }
        if let Some(cookies) = &req.cookies {
            auth.cookies = non_empty_trimmed(cookies);
        }
        if req.clear_headers {
            // Explicit clear wins over any editor prefill; the UI also submits no headers.
            auth.headers.clear();
        } else if let Some(new_headers) = req.headers.clone() {
            // An empty map means "editor not loaded / nothing submitted"; never wipe credentials.
            if !new_headers.is_empty() {
                let prior = auth.headers.clone();
                let mut merged = std::collections::BTreeMap::new();
                for (k, v) in new_headers {
                    let lower = k.to_ascii_lowercase();
                    // Synthetic display keys are only a CLI compatibility bridge; dedicated
                    // tri-state fields are authoritative and [REDACTED] means "keep current".
                    if lower == "user-agent" || lower == "referer" || lower == "cookie" {
                        if v != "[REDACTED]" {
                            if lower == "user-agent" && req.user_agent.is_none() {
                                auth.user_agent = non_empty_trimmed(&v);
                            } else if lower == "referer" && req.referrer.is_none() {
                                auth.referrer = non_empty_trimmed(&v);
                            } else if lower == "cookie" && req.cookies.is_none() {
                                auth.cookies = non_empty_trimmed(&v);
                            }
                        }
                        continue;
                    }
                    let old_value = prior
                        .iter()
                        .find(|(old_key, _)| old_key.eq_ignore_ascii_case(&k))
                        .map(|(_, old_value)| old_value.clone());
                    if v == "[REDACTED]" {
                        if let Some(old_value) = old_value {
                            merged.insert(k, old_value);
                        }
                    } else {
                        merged.insert(k, v);
                    }
                }
                auth.headers = merged;
            }
        }
        let redacted_headers = redacted_auth_map(&auth);

        let profile_host = host_from_url(&new_url);
        let host_cap = if let Some(ref h) = profile_host {
            self.db
                .load_host_capability(h.clone())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let explicit_profile_id = explicit_profile.as_ref().map(|p| p.to_string());
        let initial_profile = resolve_profile(
            explicit_profile_id
                .as_deref()
                .or(rec.snapshot.client_profile.as_deref()),
            host_cap.as_ref().and_then(|c| c.client_profile.as_deref()),
            &settings.default_client_profile,
        );
        let factory = self.clients.read().await.clone();
        let attempt_result = probe_with_profile_retry(
            &factory,
            &new_url,
            &auth,
            Some(&rec.snapshot.filename),
            allow_local,
            initial_profile.clone(),
        )
        .await;
        // A pause/cancel/completion that landed while the probe was in flight wins over the edit.
        // Re-read the live status: an external resume/pause/cancel may have changed it while
        // the probe was in flight, so entry-time `was_active` is not authoritative.
        let status_now = self.snapshot_of(&req.id).await.map(|s| s.status);
        let active_edit = matches!(
            status_now,
            Some(DownloadStatus::Downloading)
                | Some(DownloadStatus::Probing)
                | Some(DownloadStatus::Merging)
        );
        if matches!(
            status_now,
            Some(DownloadStatus::Cancelled) | Some(DownloadStatus::Completed)
        ) || (was_active && !active_edit)
        {
            return Ok(());
        }
        let attempt = attempt_result?;
        let probe = attempt.result;
        let mut profile_id = explicit_profile_id.clone();
        if attempt.profile != initial_profile {
            profile_id = Some(attempt.profile.to_string());
            if let Some(ref host) = profile_host {
                let max_conns = host_cap
                    .as_ref()
                    .map(|c| c.max_connections)
                    .unwrap_or(rec.snapshot.connections);
                let _ = self
                    .db
                    .upsert_host_capability(
                        host.clone(),
                        max_conns,
                        None,
                        Some(attempt.profile.to_string()),
                        now_ms(),
                    )
                    .await;
            }
        }

        let size_changed = match (rec.snapshot.total_bytes, probe.total_bytes) {
            (Some(old), Some(new)) => old != new,
            (Some(_), None) => true,
            _ => false,
        };
        let same_size = !size_changed;
        let validator_matches = match (
            &rec.etag,
            &probe.etag,
            &rec.last_modified,
            &probe.last_modified,
        ) {
            (Some(old), Some(new), _, _) => old == new,
            (None, None, Some(old), Some(new)) => old == new,
            _ => false,
        };
        let has_progress = rec.snapshot.downloaded_bytes > 0 || !rec.snapshot.segments.is_empty();
        let preserve = has_progress && same_size && validator_matches;
        if has_progress && !preserve && !req.reset_progress {
            return Err(ManagerError::InvalidState(format!(
                "resource validator changed or size mismatch (size {} -> {}, validator match: {validator_matches}); pass reset_progress=true to restart",
                rec.snapshot
                    .total_bytes
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                probe
                    .total_bytes
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "unknown".into()),
            )));
        }

        // Validated: now stop the worker before persisting, so progress cannot race the update.
        if active_edit {
            // Sample the epoch together with the pre-stop status so an external pause/cancel
            // that lands between the two cannot be missed.
            let epoch_before_stop = self.intent_epoch.load(Ordering::SeqCst);
            let pre_stop = self.snapshot_of(&req.id).await.map(|s| s.status);
            if !matches!(
                pre_stop,
                Some(DownloadStatus::Downloading)
                    | Some(DownloadStatus::Probing)
                    | Some(DownloadStatus::Merging)
            ) {
                return Ok(());
            }
            if let Some(active) = self.active.lock().await.get(&req.id) {
                let _ = active.cancel_tx.send(true);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while self.active.lock().await.contains_key(&req.id) {
                if Instant::now() >= deadline {
                    return Err(ManagerError::InvalidState(
                        "download is still stopping; retry the edit".into(),
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            // Our own cancel makes the worker write Paused; an external pause/cancel bumps the
            // intent epoch and wins. Completion shows up as a terminal status.
            let user_intervened =
                self.intent_epoch.load(Ordering::SeqCst) != epoch_before_stop;
            let after_wait = self.snapshot_of(&req.id).await.map(|s| s.status);
            if user_intervened
                || matches!(
                    after_wait,
                    Some(DownloadStatus::Cancelled) | Some(DownloadStatus::Completed)
                )
            {
                return Ok(());
            }
            // Atomic Paused transition: closes the window where an external cancel could be
            // overwritten between the check above and this write.
            if !self.pause_for_edit(&req.id).await {
                return Ok(());
            }
        }

        let reset = req.reset_progress || (has_progress && !preserve) || (!has_progress && size_changed);
        let conn_decision = decide_host_connections(
            rec.snapshot.connections,
            host_cap.as_ref(),
            probe.supports_range && probe.total_bytes.is_some(),
            now_ms(),
        );
        let requested_conns = rec.snapshot.connections.clamp(1, 32);
        let effective_conns = conn_decision.effective;
        if conn_decision.contradicts_stored_cap
            && let Some(host) = &profile_host
        {
            let _ = self
                .db
                .upsert_host_capability(
                    host.clone(),
                    MAX_CONNECTIONS,
                    Some(true),
                    None,
                    now_ms(),
                )
                .await;
        }
        let (segments, downloaded) = if preserve && !req.reset_progress {
            (rec.snapshot.segments.clone(), rec.snapshot.downloaded_bytes)
        } else {
            let (segs, _) = plan_segments(probe.total_bytes, probe.supports_range, effective_conns);
            (segs, 0)
        };
        let filename = if downloaded > 0 {
            rec.snapshot.filename.clone()
        } else {
            probe.filename.clone()
        };
        let supports_range = probe.supports_range;

        if reset {
            let part_path = magicpart_path(&rec.snapshot.save_dir, &req.id);
            let _ = tokio::fs::remove_file(part_path).await;
        }

        let now = now_ms();
        self.db
            .update_request(
                req.id.clone(),
                new_url.clone(),
                probe.final_url.clone(),
                Some(auth),
                redacted_headers.clone(),
                profile_id.clone(),
                now,
            )
            .await?;
        if reset || rec.snapshot.segments.is_empty() {
            self.db
                .reset_progress(req.id.clone(), segments.clone(), probe.total_bytes, now)
                .await?;
        }
        self.db
            .update_download_meta(
                req.id.clone(),
                probe.final_url.clone(),
                filename.clone(),
                probe.total_bytes,
                supports_range,
                requested_conns,
                segments.len().max(1) as u8,
                conn_decision.clamped_by_host_cap,
                probe.etag.clone(),
                probe.last_modified.clone(),
                probe.content_type.clone(),
                segments.clone(),
                now,
            )
            .await?;

        {
            let mut dls = self.downloads.write().await;
            if let Some(r) = dls.get_mut(&req.id) {
                r.snapshot.url = new_url;
                r.final_url = probe.final_url.clone();
                r.etag = probe.etag.clone();
                r.last_modified = probe.last_modified.clone();
                r.content_type = probe.content_type.clone();
                r.redacted_headers = redacted_headers;
                if profile_id.is_some() {
                    r.snapshot.client_profile = profile_id.clone();
                }
                r.snapshot.filename = filename;
                r.snapshot.total_bytes = probe.total_bytes;
                r.snapshot.supports_range = supports_range;
                r.snapshot.connections = requested_conns;
                r.snapshot.connections_effective = segments.len().max(1) as u8;
                r.snapshot.connections_clamped_by_host_cap = conn_decision.clamped_by_host_cap;
                r.snapshot.segments = segments.clone();
                r.snapshot.downloaded_bytes = downloaded;
                r.snapshot.updated_at_ms = now;
                if reset {
                    r.snapshot.actual_sha256 = None;
                }
            }
        }

        let _ = self.events_tx.send(DaemonEvent::DownloadUpdated {
            id: req.id.clone(),
        });
        self.emit_snapshot().await;

        if active_edit {
            {
                let mut dls = self.downloads.write().await;
                if let Some(r) = dls.get_mut(&req.id) {
                    r.snapshot.status = DownloadStatus::Queued;
                    r.snapshot.error = None;
                    r.snapshot.updated_at_ms = now;
                }
            }
            let _ = self
                .db
                .update_status(
                    req.id.clone(),
                    DownloadStatus::Queued,
                    None,
                    None,
                    now,
                    false,
                )
                .await;
            self.emit_status(&req.id, DownloadStatus::Queued, None);
            self.spawn_download_task(req.id.clone());
        }
        Ok(())
    }

    pub async fn cancel(&self, id: &str) -> Result<(), ManagerError> {
        self.intent_epoch.fetch_add(1, Ordering::SeqCst);
        if let Some(active) = self.active.lock().await.get(id) {
            let _ = active.cancel_tx.send(true);
        }
        let part_path = {
            let mut dls = self.downloads.write().await;
            let rec = dls
                .get_mut(id)
                .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
            rec.snapshot.status = DownloadStatus::Cancelled;
            rec.snapshot.allocating_bytes = None;
            rec.snapshot.speed_bps = 0;
            rec.snapshot.eta_secs = None;
            let now = now_ms();
            rec.snapshot.updated_at_ms = now;
            let p = magicpart_path(&rec.snapshot.save_dir, id);
            self.db
                .update_status(
                    id.to_string(),
                    DownloadStatus::Cancelled,
                    None,
                    None,
                    now,
                    true, // Purge DPAPI auth_blob immediately on cancel
                )
                .await?;
            p
        };
        let _ = tokio::fs::remove_file(part_path).await;
        self.emit_status(id, DownloadStatus::Cancelled, None);
        Ok(())
    }

    pub async fn remove(&self, id: &str, delete_file: bool) -> Result<(), ManagerError> {
        if let Some(active) = self.active.lock().await.get(id) {
            let _ = active.cancel_tx.send(true);
        }
        let removed = self.downloads.write().await.remove(id);
        self.db.delete_download(id.to_string()).await?;
        if let Ok(Some(gid)) = self.db.aria2_gid_for(id.to_string()).await {
            let _ = self.db.aria2_delete_gid(gid).await;
        }
        if let Some(rec) = removed {
            let part = magicpart_path(&rec.snapshot.save_dir, id);
            let _ = tokio::fs::remove_file(part).await;
            if delete_file {
                let final_p = rec.snapshot.save_dir.join(&rec.snapshot.filename);
                let _ = tokio::fs::remove_file(final_p).await;
            }
        }
        self.emit_snapshot().await;
        Ok(())
    }

    /// aria2 `removeDownloadResult`: deletes a terminal download result (and its GID mapping).
    pub async fn purge_download_result(
        self: &Arc<Self>,
        id: &str,
    ) -> Result<bool, ManagerError> {
        let Some(rec) = self.downloads.read().await.get(id).cloned() else {
            return Ok(false);
        };
        if !matches!(
            rec.snapshot.status,
            DownloadStatus::Completed | DownloadStatus::Failed | DownloadStatus::Cancelled
        ) {
            return Err(ManagerError::InvalidState(
                "only completed, failed or cancelled results can be purged".into(),
            ));
        }
        self.downloads.write().await.remove(id);
        self.db.delete_download(id.to_string()).await?;
        if let Ok(Some(gid)) = self.db.aria2_gid_for(id.to_string()).await {
            let _ = self.db.aria2_delete_gid(gid).await;
        }
        self.emit_snapshot().await;
        Ok(true)
    }

    /// aria2 `purgeDownloadResult`: removes every terminal result.
    ///
    /// This intentionally deletes the Magic Down history rows (aria2 parity). Downloaded files are
    /// kept; a failed item's `.magicpart` is left on disk for inspection.
    pub async fn purge_download_results(self: &Arc<Self>) -> Result<usize, ManagerError> {
        let ids: Vec<String> = {
            self.downloads
                .read()
                .await
                .values()
                .filter(|r| {
                    matches!(
                        r.snapshot.status,
                        DownloadStatus::Completed
                            | DownloadStatus::Failed
                            | DownloadStatus::Cancelled
                    )
                })
                .map(|r| r.snapshot.id.clone())
                .collect()
        };
        let mut removed = 0usize;
        for id in ids {
            if self.purge_download_result(&id).await? {
                removed += 1;
            }
        }
        Ok(removed)
    }

    pub async fn pause_all(&self) {
        let ids: Vec<String> = {
            let dls = self.downloads.read().await;
            dls.values()
                .filter(|r| {
                    matches!(
                        r.snapshot.status,
                        DownloadStatus::Queued | DownloadStatus::Probing | DownloadStatus::Downloading
                    )
                })
                .map(|r| r.snapshot.id.clone())
                .collect()
        };
        for id in ids {
            let _ = self.pause(&id).await;
        }
    }

    pub async fn resume_all(self: &Arc<Self>) {
        let ids: Vec<String> = {
            let dls = self.downloads.read().await;
            dls.values()
                .filter(|r| matches!(r.snapshot.status, DownloadStatus::Paused | DownloadStatus::Failed))
                .map(|r| r.snapshot.id.clone())
                .collect()
        };
        for id in ids {
            let _ = self.resume(&id).await;
        }
    }

    pub async fn get_snapshot(&self) -> DaemonSnapshot {
        let mut settings = self.settings.read().await.clone();
        settings.proxy = settings.proxy.redacted();
        let mut downloads: Vec<DownloadSnapshot> = self
            .downloads
            .read()
            .await
            .values()
            .map(|r| r.snapshot.clone())
            .collect();
        downloads.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms));

        let global_speed_bps: u64 = downloads.iter().map(|d| d.speed_bps).sum();
        let active_count = downloads
            .iter()
            .filter(|d| {
                matches!(
                    d.status,
                    DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
                )
            })
            .count() as u32;

        let queues = self.get_queues().await;
        let schedules = self.get_schedules().await;

        DaemonSnapshot {
            protocol_version: PROTOCOL_VERSION,
            downloads,
            settings,
            global_speed_bps,
            active_count,
            queues,
            schedules,
        }
    }

    pub async fn get_download_details(&self, id: &str) -> Result<DownloadDetails, ManagerError> {
        let rec = self
            .db
            .load_download(id.to_string())
            .await?
            .ok_or_else(|| ManagerError::NotFound(id.to_string()))?;
        let mut details = rec.into_details();
        if let Some(auth) = self.db.load_auth(id.to_string()).await.ok().flatten() {
            details.user_agent = auth.user_agent;
            details.referrer = auth.referrer;
            details.has_cookies = auth.cookies.is_some();
        }
        Ok(details)
    }

    /// Cleanly pauses active downloads and checkpoints SQLite WAL for shutdown/WM_ENDSESSION.
    pub async fn shutdown(&self) {
        self.pause_all().await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let _ = self.db.checkpoint_and_close().await;
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_media_download(
        self: &Arc<Self>,
        id: &str,
        rec: &DownloadRecord,
        auth: &AuthContext,
        format_id: Option<String>,
        audio_format: Option<String>,
        audio_bitrate: Option<String>,
        options: MediaDownloadOptions,
    ) {
        self.set_status(id, DownloadStatus::Downloading, None, None, false)
            .await;

        let seg = Arc::new(SegmentCounters::new(0, 0, 0, 0, SegmentState::Active));
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let dl_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let tot_atomic = Arc::new(std::sync::atomic::AtomicU64::new(0));

        self.active.lock().await.insert(
            id.to_string(),
            ActiveTask {
                cancel_tx,
                counters: vec![Arc::clone(&seg)],
                total_bytes: None,
                total_bytes_atomic: Some(Arc::clone(&tot_atomic)),
                last_bytes: 0,
                last_tick: Instant::now(),
                smoothed_speed_bps: 0,
                allocating: None,
            },
        );

        let dl_mirror = Arc::clone(&dl_atomic);
        let seg_mirror = Arc::clone(&seg);
        let mut cancel_mirror = cancel_rx.clone();
        let mirror_handle = tokio::spawn(async move {
            let mut iv = tokio::time::interval(Duration::from_millis(200));
            loop {
                tokio::select! {
                    biased;
                    _ = cancel_mirror.changed() => break,
                    _ = iv.tick() => {
                        seg_mirror.downloaded.store(dl_mirror.load(Ordering::Relaxed), Ordering::Relaxed);
                    }
                }
            }
        });

        let res = crate::media::run_media_download_with_options(
            &rec.snapshot.url,
            format_id.as_deref(),
            audio_format.as_deref(),
            audio_bitrate.as_deref(),
            options,
            &rec.snapshot.save_dir,
            auth,
            Arc::clone(&dl_atomic),
            Arc::clone(&tot_atomic),
            cancel_rx,
        )
        .await;

        mirror_handle.abort();
        self.active.lock().await.remove(id);

        let final_dl = dl_atomic.load(Ordering::Relaxed);
        let final_tot = tot_atomic.load(Ordering::Relaxed);

        match res {
            Ok(()) => {
                let final_size = final_tot.max(final_dl);
                let total_opt = if final_size > 0 { Some(final_size) } else { None };
                let completed_segs = if final_size > 0 {
                    vec![SegmentProgress {
                        index: 0,
                        start: 0,
                        end: final_size.saturating_sub(1),
                        downloaded: final_size,
                        state: SegmentState::Done,
                    }]
                } else {
                    vec![SegmentProgress {
                        index: 0,
                        start: 0,
                        end: 0,
                        downloaded: 0,
                        state: SegmentState::Done,
                    }]
                };
                self.complete_download(id, final_size, total_opt, completed_segs, None)
                    .await;
            }
            Err(crate::media::MediaError::Cancelled) => {
                if final_dl > 0 || final_tot > 0 {
                    let total_opt = if final_tot > 0 { Some(final_tot) } else { None };
                    let seg_snap = SegmentProgress {
                        index: 0,
                        start: 0,
                        end: total_opt.map(|t| t.saturating_sub(1)).unwrap_or(0),
                        downloaded: final_dl,
                        state: SegmentState::Pending,
                    };
                    self.flush_and_emit_progress(id, final_dl, total_opt, vec![seg_snap])
                        .await;
                }
                self.set_status(id, DownloadStatus::Paused, None, None, false)
                    .await;
            }
            Err(e) => {
                self.fail_download(id, e.to_string()).await;
            }
        }
    }

    fn spawn_download_task(self: &Arc<Self>, id: String) {
        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            let queue_id = {
                let dls = mgr.downloads.read().await;
                dls.get(&id)
                    .map(|r| r.snapshot.queue_id.clone())
                    .unwrap_or_else(|| "main".to_string())
            };
            let q_sem = {
                let map = mgr.queue_semaphores.read().await;
                map.get(&queue_id)
                    .or_else(|| map.get("main"))
                    .cloned()
            };
            let _q_permit = match q_sem {
                Some(s) => match s.acquire_owned().await {
                    Ok(p) => Some(p),
                    Err(_) => return,
                },
                None => None,
            };
            let sem = mgr.semaphore.read().await.clone();
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };
            mgr.execute_download(&id).await;
            let ended_completed = {
                let dls = mgr.downloads.read().await;
                dls.get(&id)
                    .map(|r| r.snapshot.status == DownloadStatus::Completed)
                    .unwrap_or(false)
            };
            if ended_completed {
                mgr.check_queue_post_action(&queue_id).await;
            }
            mgr.check_idle_cleanup().await;
        });
    }

    async fn execute_download(self: &Arc<Self>, id: &str) {
        // Atomically claim `Queued -> Probing` inside one write lock so concurrent resume/start_queue
        // calls can never launch two overlapping executions for the same download ID.
        let mut rec = {
            let mut dls = self.downloads.write().await;
            let Some(r) = dls.get_mut(id) else {
                return;
            };
            if r.snapshot.status != DownloadStatus::Queued {
                return;
            }
            r.snapshot.status = DownloadStatus::Probing;
            r.snapshot.error = None;
            r.snapshot.updated_at_ms = now_ms();
            r.clone()
        };
        let _ = self
            .db
            .update_status(
                id.to_string(),
                DownloadStatus::Probing,
                None,
                None,
                rec.snapshot.updated_at_ms,
                false,
            )
            .await;
        self.emit_status(id, DownloadStatus::Probing, None);

        let auth = self
            .db
            .load_auth(id.to_string())
            .await
            .ok()
            .flatten()
            .unwrap_or_default();

        let force_disallow_local = self.strict_public_ids.lock().await.contains(id);
        let (allow_local, enable_stealing, default_profile) = {
            let s = self.settings.read().await;
            (
                !force_disallow_local && s.allow_local_network_downloads,
                s.enable_dynamic_stealing,
                s.default_client_profile.clone(),
            )
        };

        // Route Media tasks through hardened yt-dlp/ffmpeg/deno sidecar,
        // or hand off plain progressive HTTP single-file formats when `accelerate_http` is enabled.
        let mut target_http_url = rec.snapshot.url.clone();
        if let DownloadTaskKind::Media {
            format_id,
            audio_format,
            audio_bitrate,
            subtitles,
            chapters,
            sponsorblock,
            accelerate_http,
        } = rec.snapshot.task_kind.clone()
        {
            let options = MediaDownloadOptions {
                subtitles,
                chapters,
                sponsorblock,
                accelerate_http,
            };
            let mut handed_off_url: Option<String> = None;
            if options.accelerate_http
                && audio_format.is_none()
                && !options.subtitles
                && !options.chapters
                && !options.sponsorblock
                && let Ok(probe) = self
                    .media_probe_cache
                    .probe_or_cached_with_policy(&rec.snapshot.url, &auth, allow_local)
                    .await
            {
                handed_off_url = select_acceleratable_direct_url(
                    &probe,
                    format_id.as_deref(),
                    audio_format.as_deref(),
                    options,
                );
            }
            if let Some(direct_url) = handed_off_url {
                target_http_url = direct_url;
            } else {
                self.execute_media_download(
                    id,
                    &rec,
                    &auth,
                    format_id,
                    audio_format,
                    audio_bitrate,
                    options,
                )
                .await;
                return;
            }
        }

        // Route FTP / FTPS downloads through the on-demand FTP worker
        let lower_url = target_http_url.to_ascii_lowercase();
        if lower_url.starts_with("ftp://") || lower_url.starts_with("ftps://") {
            self.execute_ftp_download(id, &rec, allow_local).await;
            return;
        }

        // Resolve the fingerprint profile: per-download -> per-host -> global default.
        let profile_host = host_from_url(&target_http_url);
        let pre_host_cap = if let Some(ref h) = profile_host {
            self.db
                .load_host_capability(h.clone())
                .await
                .ok()
                .flatten()
        } else {
            None
        };
        let profile = resolve_profile(
            rec.snapshot.client_profile.as_deref(),
            pre_host_cap
                .as_ref()
                .and_then(|c| c.client_profile.as_deref()),
            &default_profile,
        );
        let factory = self.clients.read().await.clone();
        let attempt = probe_with_profile_retry(
            &factory,
            &target_http_url,
            &auth,
            Some(&rec.snapshot.filename),
            allow_local,
            profile.clone(),
        )
        .await;
        let attempt = match attempt {
            Ok(a) => a,
            Err(e) => {
                self.fail_download(id, format!("probe failed: {e}")).await;
                return;
            }
        };
        let (probe, same_origin) = (attempt.result, attempt.same_origin);
        let client = attempt.client;
        let effective_auth = attempt.auth;
        let winning_profile = attempt.profile;
        if winning_profile != profile {
            if let Some(ref host) = profile_host {
                let max_conns = pre_host_cap
                    .as_ref()
                    .map(|c| c.max_connections)
                    .unwrap_or(rec.snapshot.connections);
                let _ = self
                    .db
                    .upsert_host_capability(
                        host.clone(),
                        max_conns,
                        None,
                        Some(winning_profile.to_string()),
                        now_ms(),
                    )
                    .await;
            }
            let _ = self
                .db
                .set_download_profile(id.to_string(), winning_profile.to_string(), now_ms())
                .await;
            if let Some(r) = self.downloads.write().await.get_mut(id) {
                r.snapshot.client_profile = Some(winning_profile.to_string());
            }
            self.emit_status(id, DownloadStatus::Probing, None);
        }

        // Pause/cancel can land while the probe is in flight; never overwrite that intent.
        let still_running = self
            .downloads
            .read()
            .await
            .get(id)
            .map(|r| r.snapshot.status);
        if !matches!(
            still_running,
            Some(DownloadStatus::Probing) | Some(DownloadStatus::Queued)
        ) {
            return;
        }

        // Rules are first checked against the URL before probing; now that the probe knows the
        // final URL and Content-Disposition filename, re-evaluate them so extension/filename
        // rules (e.g. a URL with no extension that serves `report.pdf`) pick the right
        // category and folder too. Explicit request choices stay pinned.
        let mut destination_changed = false;
        let settings = self.settings.read().await.clone();
        if let Some(rule_state) = rec.rule_eval
            && rec.snapshot.downloaded_bytes == 0
            && rec.snapshot.segments.is_empty()
        {
            let probe_decision = resolve_category(
                &settings.category_rules,
                &CategoryMatchInput {
                    url: &probe.final_url,
                    page_url: auth.referrer.as_deref(),
                    filename: &probe.filename,
                },
            );
            let is_media = matches!(&rec.snapshot.task_kind, DownloadTaskKind::Media { .. });
            let (new_category, new_rule_folder) = if rule_state.category_pinned {
                (rec.snapshot.category, None)
            } else if is_media && probe_decision.rule_id.is_none() {
                // Media handoffs keep their format-derived category unless a rule matched.
                (rec.snapshot.category, None)
            } else {
                (probe_decision.category, probe_decision.folder.clone())
            };
            let new_save_dir = if rule_state.save_dir_pinned {
                rec.snapshot.save_dir.clone()
            } else {
                let (chosen, source) = resolve_save_dir(
                    None,
                    new_rule_folder.as_deref(),
                    &settings.category_dirs,
                    new_category,
                    &settings.default_download_dir,
                );
                match validate_resolved_save_dir(
                    &chosen,
                    source,
                    &settings.default_download_dir,
                    rule_state.enforce_under_root,
                ) {
                    Ok(dir) => dir,
                    Err(err) => {
                        self.fail_download(id, err.to_string()).await;
                        return;
                    }
                }
            };
            destination_changed = new_save_dir != rec.snapshot.save_dir
                || new_category != rec.snapshot.category;
            rec.snapshot.save_dir = new_save_dir;
            rec.snapshot.category = new_category;
            if destination_changed {
                let _ = self
                    .db
                    .update_download_destination(
                        id.to_string(),
                        rec.snapshot.save_dir.to_string_lossy().to_string(),
                        new_category,
                        now_ms(),
                    )
                    .await;
            }
        }

        // Strip sensitive headers/cookies permanently for worker requests if probe redirected cross-origin.
        let worker_auth = if same_origin {
            effective_auth
        } else {
            let mut stripped = effective_auth.clone();
            stripped.cookies = None;
            stripped.headers.retain(|k, _| {
                let l = k.to_ascii_lowercase();
                l != "cookie" && l != "authorization" && l != "proxy-authorization"
            });
            stripped
        };

        // Decide whether existing segments can be resumed or must be reset (ETag/Last-Modified check).
        let filename = if rec.snapshot.downloaded_bytes > 0 {
            rec.snapshot.filename.clone()
        } else {
            probe.filename.clone()
        };
        let part_path = magicpart_path(&rec.snapshot.save_dir, id);

        let validator_matches = match (&rec.etag, &probe.etag, &rec.last_modified, &probe.last_modified) {
            (Some(old_e), Some(new_e), _, _) => old_e == new_e,
            (None, None, Some(old_m), Some(new_m)) => old_m == new_m,
            _ => false,
        };

        let can_resume_existing = !rec.snapshot.segments.is_empty()
            && rec.snapshot.supports_range
            && probe.supports_range
            && rec.snapshot.total_bytes == probe.total_bytes
            && validator_matches
            && part_path.exists();

        let target_host = host_from_url(&probe.final_url);
        let learned_cap = if let Some(ref h) = target_host {
            self.db
                .load_host_capability(h.clone())
                .await
                .ok()
                .flatten()
        } else {
            None
        };

        // A learned cap is advisory: it expires and is outranked by a probe that proves the
        // server serves byte ranges. `rec.snapshot.connections` stays the requested count, so a
        // clamp can never be read back as user intent on a later attempt.
        let conn_decision = decide_host_connections(
            rec.snapshot.connections,
            learned_cap.as_ref(),
            probe.supports_range && probe.total_bytes.is_some(),
            now_ms(),
        );
        let effective_conns = conn_decision.effective;
        let requested_conns = rec.snapshot.connections.clamp(1, 32);
        if conn_decision.contradicts_stored_cap
            && let Some(host) = &target_host
        {
            // Forget a disproven verdict instead of re-arming it at this attempt's width: a
            // n=1 probe would otherwise re-freeze the cap at 1 for the next multi-connection run.
            let _ = self
                .db
                .upsert_host_capability(
                    host.clone(),
                    MAX_CONNECTIONS,
                    Some(true),
                    None,
                    now_ms(),
                )
                .await;
        }

        let (mut segments, mut use_ranged) = if can_resume_existing {
            (rec.snapshot.segments.clone(), true)
        } else {
            // Fresh or validator-mismatched download: truncate/create sparse `.magicpart` cleanly.
            let _ = tokio::fs::remove_file(&part_path).await;
            let (segs, ranged) = plan_segments(probe.total_bytes, probe.supports_range, effective_conns);
            (segs, ranged)
        };
        let planned_workers = segments
            .iter()
            .filter(|s| s.state != SegmentState::Done)
            .count()
            .clamp(1, effective_conns as usize);
        let allow_tail_race = tail_race_allowed(
            requested_conns,
            effective_conns,
            conn_decision.clamped_by_host_cap,
            planned_workers,
        );

        let part_path_create = part_path.clone();
        let total_for_file = if use_ranged { probe.total_bytes } else { None };
        let force_non_sparse = {
            #[cfg(test)]
            {
                self.force_non_sparse.load(Ordering::Relaxed)
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        let open_res = tokio::task::spawn_blocking(move || {
            let (file, sparse) = open_or_create_part(&part_path_create, force_non_sparse)?;
            if sparse
                && let Some(len) = total_for_file
            {
                // NTFS fast path: pre-size the sparse file in one call.
                file.set_len(len)?;
            }
            Ok::<_, std::io::Error>((file, sparse))
        })
        .await;
        let (part_file, part_is_sparse) = match open_res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                self.fail_download(id, format!("failed to open part file: {e}"))
                    .await;
                return;
            }
            Err(e) => {
                self.fail_download(id, format!("failed to prepare part file: {e}"))
                    .await;
                return;
            }
        };
        // On non-sparse volumes (FAT32/exFAT) never call `set_len(total)` up front: grow the
        // part file in bounded, cancellable steps from its current allocated length.
        let mut pending_allocation: Option<(Arc<File>, u64, u64)> = None;
        if !part_is_sparse {
            let file = Arc::new(part_file);
            if let Some(total) = total_for_file {
                let f_meta = Arc::clone(&file);
                let cur_len = match tokio::task::spawn_blocking(move || {
                    f_meta.metadata().map(|m| m.len())
                })
                .await
                {
                    Ok(Ok(len)) => len,
                    Ok(Err(e)) => {
                        self.fail_download(id, format!("failed to inspect part file: {e}"))
                            .await;
                        return;
                    }
                    Err(e) => {
                        self.fail_download(
                            id,
                            format!("failed to inspect part file: {e}"),
                        )
                        .await;
                        return;
                    }
                };
                if cur_len < total {
                    pending_allocation = Some((file, cur_len, total));
                }
            }
        }

        // Persist probed metadata & segment plan
        let now = now_ms();
        let _ = self
            .db
            .update_download_meta(
                id.to_string(),
                probe.final_url.clone(),
                filename.clone(),
                probe.total_bytes,
                use_ranged,
                requested_conns,
                segments.len().max(1) as u8,
                conn_decision.clamped_by_host_cap,
                probe.etag.clone(),
                probe.last_modified.clone(),
                probe.content_type.clone(),
                segments.clone(),
                now,
            )
            .await;

        {
            let mut dls = self.downloads.write().await;
            if let Some(r) = dls.get_mut(id) {
                r.final_url = probe.final_url.clone();
                r.etag = probe.etag.clone();
                r.last_modified = probe.last_modified.clone();
                r.content_type = probe.content_type.clone();
                r.snapshot.filename = filename.clone();
                r.snapshot.save_dir = rec.snapshot.save_dir.clone();
                r.snapshot.category = rec.snapshot.category;
                r.snapshot.total_bytes = probe.total_bytes;
                r.snapshot.supports_range = use_ranged;
                r.snapshot.connections = requested_conns;
                r.snapshot.connections_effective = segments.len().max(1) as u8;
                r.snapshot.connections_clamped_by_host_cap = conn_decision.clamped_by_host_cap;
                r.snapshot.segments = segments.clone();
                r.snapshot.allocating_bytes = None;
                r.snapshot.downloaded_bytes = segments.iter().map(|s| s.downloaded).sum();
            }
        }
        if destination_changed {
            self.emit_snapshot().await;
        }

        // One shared whole-file flush schedule per download, shared by every segment worker.
        let flush_coordinator = Arc::new(FileFlushCoordinator::new());

        // Loop allows a single clean restart in single-stream mode if server returns 200 OK on Range.
        for mode_pass in 0..2 {
            if !self.begin_downloading(id).await {
                return;
            }

            let counters: Vec<Arc<SegmentCounters>> = segments
                .iter()
                .map(|s| {
                    Arc::new(SegmentCounters::new(
                        s.index,
                        s.start,
                        s.end,
                        s.downloaded,
                        s.state,
                    ))
                })
                .collect();

            let counters_shared = Arc::new(Mutex::new(counters.clone()));
            let steal_mutex = Arc::new(Mutex::new(()));
            let rate_limit_hits = Arc::new(AtomicU32::new(0));
            let initial_conns = counters.len() as u8;
            let part_syncer: Arc<dyn PartSyncer> = Arc::new(OsPartSyncer);

            let (cancel_tx, cancel_rx) = watch::channel(false);
            let initial_bytes: u64 = counters
                .iter()
                .map(|c| c.downloaded.load(Ordering::Relaxed))
                .sum();

            self.active.lock().await.insert(
                id.to_string(),
                ActiveTask {
                    cancel_tx: cancel_tx.clone(),
                    counters,
                    total_bytes: probe.total_bytes,
                    total_bytes_atomic: None,
                    last_bytes: initial_bytes,
                    last_tick: Instant::now(),
                    smoothed_speed_bps: 0,
                    allocating: None,
                },
            );

            // A pause/cancel that raced with the download probe or active registration must stop
            // before any allocation or worker writes begin.
            let still_running = {
                let dls = self.downloads.read().await;
                dls.get(id)
                    .is_some_and(|r| r.snapshot.status == DownloadStatus::Downloading)
                    && !*cancel_rx.borrow()
            };
            if !still_running {
                self.active.lock().await.remove(id);
                return;
            }

            // Non-sparse (FAT32/exFAT) part files are grown in bounded steps and workers are
            // gated until the full allocation completes.
            if mode_pass == 0
                && let Some((alloc_file, start_len, total)) = pending_allocation.take()
            {
                let mut alloc_rx = cancel_rx.clone();
                match self
                    .run_preallocation(id, alloc_file, start_len, total, &mut alloc_rx)
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        self.active.lock().await.remove(id);
                        let (downloaded, segs) = {
                            let guard = counters_shared.lock().await;
                            synced_progress(&guard)
                        };
                        self.flush_and_emit_progress(
                            id,
                            downloaded,
                            probe.total_bytes,
                            segs,
                        )
                        .await;
                        return;
                    }
                    Err(e) => {
                        self.active.lock().await.remove(id);
                        self.fail_download(id, format!("failed to allocate part file: {e}"))
                            .await;
                        return;
                    }
                }
            }

            let (retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel::<RetryLogEntry>();
            let db_retry = self.db.clone();
            let id_retry = id.to_string();
            let retry_task = tokio::spawn(async move {
                while let Some(entry) = retry_rx.recv().await {
                    let _ = db_retry.append_retry_log(id_retry.clone(), entry).await;
                }
            });

            let max_active_workers = (effective_conns as usize).clamp(1, 32);
            let mut pending_workers: VecDeque<Arc<SegmentCounters>> = VecDeque::new();
            {
                let guard = counters_shared.lock().await;
                for c in guard.iter() {
                    if c.get_state() != SegmentState::Done {
                        pending_workers.push_back(Arc::clone(c));
                    }
                }
            }

            let mut join_set = JoinSet::new();
            let mut active_workers: usize = 0;
            while active_workers < max_active_workers {
                let Some(c) = pending_workers.pop_front() else {
                    break;
                };
                let spec = SegmentWorkSpec {
                    url: probe.final_url.clone(),
                    auth: worker_auth.clone(),
                    part_path: part_path.clone(),
                    ranged: use_ranged,
                    allow_local_network: allow_local,
                    counters: c,
                    limiter: self.limiter.clone(),
                    cancel_rx: cancel_rx.clone(),
                    retry_tx: retry_tx.clone(),
                    rate_limit_hits: Arc::clone(&rate_limit_hits),
                    syncer: Arc::clone(&part_syncer),
                    flush: Arc::clone(&flush_coordinator),
                    allow_tail_race,
                    total_bytes: probe.total_bytes,
                };
                join_set.spawn(run_segment_worker(client.clone(), spec));
                active_workers += 1;
            }

            let mut needs_single_fallback = false;
            let mut any_paused = false;
            let mut first_err: Option<String> = None;

            while let Some(res) = join_set.join_next().await {
                active_workers = active_workers.saturating_sub(1);
                match res {
                    Ok(WorkerOutcome::Completed) => {
                        if !*cancel_rx.borrow() && active_workers < max_active_workers {
                            if let Some(next_counter) = pending_workers.pop_front() {
                                let spec = SegmentWorkSpec {
                                    url: probe.final_url.clone(),
                                    auth: worker_auth.clone(),
                                    part_path: part_path.clone(),
                                    ranged: use_ranged,
                                    allow_local_network: allow_local,
                                    counters: next_counter,
                                    limiter: self.limiter.clone(),
                                    cancel_rx: cancel_rx.clone(),
                                    retry_tx: retry_tx.clone(),
                                    rate_limit_hits: Arc::clone(&rate_limit_hits),
                                    syncer: Arc::clone(&part_syncer),
                                    flush: Arc::clone(&flush_coordinator),
                                    allow_tail_race,
                                    total_bytes: probe.total_bytes,
                                };
                                join_set.spawn(run_segment_worker(client.clone(), spec));
                                active_workers += 1;
                            } else if use_ranged && enable_stealing {
                                match self
                                    .try_steal_segment(id, &steal_mutex, &counters_shared)
                                    .await
                                {
                                    Ok(Some(stolen_counter)) => {
                                        let spec = SegmentWorkSpec {
                                            url: probe.final_url.clone(),
                                            auth: worker_auth.clone(),
                                            part_path: part_path.clone(),
                                            ranged: true,
                                            allow_local_network: allow_local,
                                            counters: stolen_counter,
                                            limiter: self.limiter.clone(),
                                            cancel_rx: cancel_rx.clone(),
                                            retry_tx: retry_tx.clone(),
                                            rate_limit_hits: Arc::clone(&rate_limit_hits),
                                            syncer: Arc::clone(&part_syncer),
                                            flush: Arc::clone(&flush_coordinator),
                                            // Stealing only runs when all worker slots are busy;
                                            // never add a speculative connection on top of that.
                                            allow_tail_race: false,
                                            total_bytes: probe.total_bytes,
                                        };
                                        join_set.spawn(run_segment_worker(client.clone(), spec));
                                        active_workers += 1;
                                    }
                                    Ok(None) => {}
                                    Err(steal_err) => {
                                        if first_err.is_none() {
                                            first_err = Some(steal_err);
                                        }
                                        let _ = cancel_tx.send(true);
                                    }
                                }
                            }
                        }
                    }
                    Ok(WorkerOutcome::Paused) => {
                        any_paused = true;
                    }
                    Ok(WorkerOutcome::RangeUnsupportedFallback) => {
                        needs_single_fallback = true;
                        let _ = cancel_tx.send(true);
                    }
                    Ok(WorkerOutcome::RateLimited(e)) => {
                        rate_limit_hits.fetch_add(1, Ordering::Relaxed);
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                        let _ = cancel_tx.send(true);
                    }
                    Ok(WorkerOutcome::Failed(e)) => {
                        if first_err.is_none() {
                            first_err = Some(e);
                        }
                        let _ = cancel_tx.send(true);
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("worker panicked: {e}"));
                        }
                        let _ = cancel_tx.send(true);
                    }
                }
            }

            drop(retry_tx);
            let _ = retry_task.await;

            // Server-aware host capability learning: only a proven rate limit on a genuinely
            // multi-connection attempt may lower the cap. A 429 observed on our own clamped
            // single-connection attempt proves nothing about the server and must not re-arm it.
            if let Some(host) = &target_host
                && rate_limit_hits.load(Ordering::Relaxed) > 0
                && let Some(learned_max) = learned_cap_after_rate_limit(initial_conns)
            {
                // `use_ranged` is our plan, not a server verdict: never persist it as one.
                let _ = self
                    .db
                    .upsert_host_capability(host.clone(), learned_max, None, None, now_ms())
                    .await;
            }

            // Remove active entry, then flush final segment counters to memory, DB, and live subscribers.
            self.active.lock().await.remove(id);
            // Workers have stopped; persist/emit only durable (fsynced) offsets so an in-process
            // resume or a crash resume never skips bytes that were never flushed to disk.
            let final_segs: Vec<SegmentProgress> = {
                let guard = counters_shared.lock().await;
                synced_progress(&guard).1
            };
            let final_downloaded: u64 = final_segs.iter().map(|s| s.downloaded).sum();
            self.flush_and_emit_progress(id, final_downloaded, probe.total_bytes, final_segs.clone())
                .await;

            if needs_single_fallback && mode_pass == 0 {
                // Server returned 200 OK instead of 206; reset `.magicpart` and restart in single-stream mode.
                let _ = tokio::fs::remove_file(&part_path).await;
                let p = part_path.clone();
                let _ = tokio::task::spawn_blocking(move || open_or_create_magicpart(&p, None)).await;
                use_ranged = false;
                segments = vec![SegmentProgress {
                    index: 0,
                    start: 0,
                    end: probe.total_bytes.map(|t| t.saturating_sub(1)).unwrap_or(0),
                    downloaded: 0,
                    state: SegmentState::Pending,
                }];
                let _ = self
                    .db
                    .update_download_meta(
                        id.to_string(),
                        probe.final_url.clone(),
                        filename.clone(),
                        probe.total_bytes,
                        false,
                        requested_conns,
                        1,
                        false,
                        probe.etag.clone(),
                        probe.last_modified.clone(),
                        probe.content_type.clone(),
                        segments.clone(),
                        now_ms(),
                    )
                    .await;
                if let Some(r) = self.downloads.write().await.get_mut(id) {
                    r.snapshot.connections = requested_conns;
                    r.snapshot.connections_effective = 1;
                    r.snapshot.connections_clamped_by_host_cap = false;
                }
                continue;
            }

            if let Some(err) = first_err {
                self.fail_download(id, err).await;
                return;
            }
            if any_paused || *cancel_rx.borrow() {
                // Status already updated to Paused/Cancelled by caller; ensure not stuck in Downloading.
                let st = self
                    .downloads
                    .read()
                    .await
                    .get(id)
                    .map(|r| r.snapshot.status);
                if st == Some(DownloadStatus::Downloading) {
                    self.set_status(id, DownloadStatus::Paused, None, None, false)
                        .await;
                }
                return;
            }

            // Never transition to Merging/Completed if any segment or expected byte range is incomplete.
            if let Err(incomplete_err) =
                verify_transfer_complete(&final_segs, probe.total_bytes, use_ranged)
            {
                self.fail_download(id, incomplete_err).await;
                return;
            }

            // A completed ranged transfer at N connections is proof the host serves ranges at
            // that width; it outranks any stored cap or stale `supports_range = false` verdict.
            // A contradicted row was already reset from the probe, so never re-apply its old cap.
            if !conn_decision.contradicts_stored_cap
                && let (Some(host), Some(cap)) = (target_host.as_ref(), learned_cap.as_ref())
                && let Some(new_cap) = cap_upgrade_after_completed_transfer(
                    cap,
                    initial_conns,
                    use_ranged,
                )
            {
                let _ = self
                    .db
                    .upsert_host_capability(host.clone(), new_cap, Some(true), None, now_ms())
                    .await;
            }

            // All segment handles have been awaited and dropped; finalize atomically with Defender retry.
            self.set_status(id, DownloadStatus::Merging, None, None, false)
                .await;

            match finalize_magicpart(part_path.clone(), rec.snapshot.save_dir.clone(), filename.clone()).await {
                Ok(final_path) => {
                    self.finalize_and_verify_sha256(
                        id,
                        final_path,
                        rec.snapshot.expected_sha256.as_deref(),
                    )
                    .await;
                }
                Err(e) => {
                    self.fail_download(id, format!("finalization failed: {e}"))
                        .await;
                }
            }
            return;
        }
    }

    async fn try_steal_segment(
        &self,
        id: &str,
        steal_mutex: &Mutex<()>,
        counters_shared: &Mutex<Vec<Arc<SegmentCounters>>>,
    ) -> Result<Option<Arc<SegmentCounters>>, String> {
        let _steal_guard = steal_mutex.lock().await;
        let mut guard = counters_shared.lock().await;
        if guard.len() >= 32 {
            return Ok(None);
        }

        // Find active/pending segment with largest remaining byte range >= 2 * MIN_SEGMENT_BYTES.
        let mut best_idx: Option<usize> = None;
        let mut best_rem: u64 = 0;
        for (i, c) in guard.iter().enumerate() {
            if matches!(c.get_state(), SegmentState::Done | SegmentState::Failed) {
                continue;
            }
            let cur_pos = c.start.saturating_add(c.downloaded.load(Ordering::Acquire));
            let cur_end = c.get_end();
            let rem = cur_end.saturating_add(1).saturating_sub(cur_pos);
            if rem >= MIN_SEGMENT_BYTES * 2 && rem > best_rem {
                best_rem = rem;
                best_idx = Some(i);
            }
        }

        let Some(idx) = best_idx else {
            return Ok(None);
        };
        let donor = Arc::clone(&guard[idx]);
        // Take the same write gate as positioned writes and tail-racer commits while shortening
        // the donor end, so no in-flight write/commit can land past the new boundary and the
        // handed-off range [steal_start..=donor_old_end] never overlaps the donor's bytes.
        let donor_for_gate = Arc::clone(&donor);
        let split = tokio::task::spawn_blocking(move || -> Option<(u64, u64, u64)> {
            let _gate = donor_for_gate
                .write_gate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let cur_pos = donor_for_gate
                .start
                .saturating_add(donor_for_gate.downloaded.load(Ordering::Acquire));
            let donor_old_end = donor_for_gate.get_end();
            let rem = donor_old_end.saturating_add(1).saturating_sub(cur_pos);
            if rem < MIN_SEGMENT_BYTES * 2 {
                return None;
            }
            let steal_start = cur_pos + rem / 2;
            let donor_new_end = steal_start - 1;
            donor_for_gate.set_end(donor_new_end);
            // Defensive re-check under the gate: the donor cannot have written past the new end.
            let post_pos = donor_for_gate
                .start
                .saturating_add(donor_for_gate.downloaded.load(Ordering::Acquire));
            if post_pos > donor_new_end.saturating_add(1) {
                donor_for_gate.set_end(donor_old_end);
                return None;
            }
            Some((steal_start, donor_old_end, donor_new_end))
        })
        .await
        .map_err(|e| format!("steal gate join error: {e}"))?;
        let Some((steal_start, donor_old_end, donor_new_end)) = split else {
            return Ok(None);
        };

        let new_index = guard.len() as u8;
        let new_seg = SegmentProgress {
            index: new_index,
            start: steal_start,
            end: donor_old_end,
            downloaded: 0,
            state: SegmentState::Pending,
        };
        if let Err(e) = self
            .db
            .steal_segment(
                id.to_string(),
                donor.index,
                donor_new_end,
                new_seg.clone(),
                guard.len() as u8,
                now_ms(),
            )
            .await
        {
            {
                let _gate = donor
                    .write_gate
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                donor.set_end(donor_old_end);
            }
            // If donor already finished at donor_new_end while DB call failed, restoring donor_old_end
            // would leave [steal_start..=donor_old_end] undownloaded; fail explicitly instead of corrupting the file.
            if donor.get_state() == SegmentState::Done {
                return Err(format!(
                    "segment steal persistence failed ({e}) after donor stopped early"
                ));
            }
            return Ok(None);
        }

        let new_counter = Arc::new(SegmentCounters::new(
            new_seg.index,
            new_seg.start,
            new_seg.end,
            0,
            SegmentState::Pending,
        ));
        guard.push(Arc::clone(&new_counter));
        drop(guard);

        // Expose stolen segment to progress_loop & snapshots immediately.
        if let Some(active) = self.active.lock().await.get_mut(id) {
            active.counters.push(Arc::clone(&new_counter));
        }

        Ok(Some(new_counter))
    }

    async fn finalize_and_verify_sha256(
        &self,
        id: &str,
        final_path: PathBuf,
        expected_sha256: Option<&str>,
    ) {
        let final_name = final_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_string);

        let disk_size = match tokio::fs::metadata(&final_path).await {
            Ok(meta) => meta.len(),
            Err(e) => {
                self.fail_download(id, format!("final file verification failed: {e}"))
                    .await;
                return;
            }
        };

        let (expected_total, supports_range, existing_segs) = {
            let dls = self.downloads.read().await;
            dls.get(id)
                .map(|r| {
                    (
                        r.snapshot.total_bytes,
                        r.snapshot.supports_range,
                        r.snapshot.segments.clone(),
                    )
                })
                .unwrap_or((None, false, Vec::new()))
        };
        if let Some(expected) = expected_total
            && disk_size < expected
        {
            self.fail_download(
                id,
                format!("finalized file is truncated ({disk_size} of {expected} bytes)"),
            )
            .await;
            return;
        }

        if let Some(expected) = expected_sha256 {
            let p = final_path.clone();
            match tokio::task::spawn_blocking(move || compute_file_sha256(&p)).await {
                Ok(Ok(actual)) => {
                    let _ = self
                        .db
                        .set_actual_sha256(id.to_string(), actual.clone(), now_ms())
                        .await;
                    if let Some(rec) = self.downloads.write().await.get_mut(id) {
                        rec.snapshot.actual_sha256 = Some(actual.clone());
                    }
                    if !actual.eq_ignore_ascii_case(expected.trim()) {
                        self.fail_download(
                            id,
                            format!(
                                "SHA-256 checksum mismatch: expected {}, got {}",
                                expected.trim(),
                                actual
                            ),
                        )
                        .await;
                        return;
                    }
                }
                Ok(Err(e)) => {
                    self.fail_download(id, format!("SHA-256 verification read failed: {e}"))
                        .await;
                    return;
                }
                Err(e) => {
                    self.fail_download(id, format!("SHA-256 verification join failed: {e}"))
                        .await;
                    return;
                }
            }
        }

        let completed_segs =
            normalize_completed_segments(&existing_segs, supports_range, disk_size);
        self.complete_download(id, disk_size, Some(disk_size), completed_segs, final_name)
            .await;
    }

    async fn flush_and_emit_progress(
        &self,
        id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        segments: Vec<SegmentProgress>,
    ) {
        let now = now_ms();
        let _ = self
            .db
            .flush_progress(vec![ProgressFlushItem {
                id: id.to_string(),
                downloaded_bytes,
                total_bytes,
                updated_at_ms: now,
                segments: segments.clone(),
                only_if_downloading: false,
            }])
            .await;

        let (live_total, global_speed_bps) = {
            let mut dls = self.downloads.write().await;
            let live_total = if let Some(r) = dls.get_mut(id) {
                r.snapshot.segments = segments.clone();
                r.snapshot.downloaded_bytes = downloaded_bytes;
                if total_bytes.is_some() {
                    r.snapshot.total_bytes = total_bytes;
                }
                r.snapshot.speed_bps = 0;
                r.snapshot.eta_secs = None;
                r.snapshot.updated_at_ms = now;
                r.snapshot.total_bytes
            } else {
                total_bytes
            };
            let global_speed_bps = dls.values().map(|r| r.snapshot.speed_bps).sum();
            (live_total, global_speed_bps)
        };

        let _ = self.events_tx.send(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: id.to_string(),
                downloaded_bytes,
                total_bytes: live_total,
                speed_bps: 0,
                eta_secs: None,
                segments,
            }],
            global_speed_bps,
        });
    }

    async fn complete_download(
        &self,
        id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        segments: Vec<SegmentProgress>,
        final_name: Option<String>,
    ) {
        let now = now_ms();
        let (effective_total, global_speed_bps) = {
            let mut dls = self.downloads.write().await;
            let effective_total = if let Some(rec) = dls.get_mut(id) {
                rec.snapshot.downloaded_bytes = downloaded_bytes;
                if total_bytes.is_some() {
                    rec.snapshot.total_bytes = total_bytes;
                }
                rec.snapshot.segments = segments.clone();
                rec.snapshot.speed_bps = 0;
                rec.snapshot.eta_secs = None;
                rec.snapshot.status = DownloadStatus::Completed;
                rec.snapshot.error = None;
                if let Some(f) = &final_name {
                    rec.snapshot.filename = f.clone();
                }
                rec.snapshot.updated_at_ms = now;
                rec.snapshot.total_bytes
            } else {
                total_bytes
            };
            let global_speed_bps = dls.values().map(|r| r.snapshot.speed_bps).sum();
            (effective_total, global_speed_bps)
        };

        let _ = self
            .db
            .flush_progress(vec![ProgressFlushItem {
                id: id.to_string(),
                downloaded_bytes,
                total_bytes: effective_total,
                updated_at_ms: now,
                segments: segments.clone(),
                only_if_downloading: false,
            }])
            .await;
        let _ = self
            .db
            .update_status(
                id.to_string(),
                DownloadStatus::Completed,
                None,
                final_name,
                now,
                true, // Purge DPAPI auth_blob immediately on completion!
            )
            .await;

        // Emit 100% progress BEFORE StatusChanged(Completed) so toast notifications see prev_status != Completed,
        // then broadcast an authoritative Snapshot so filename/sha256/counts stay synced across all clients.
        let _ = self.events_tx.send(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: id.to_string(),
                downloaded_bytes,
                total_bytes: effective_total,
                speed_bps: 0,
                eta_secs: None,
                segments,
            }],
            global_speed_bps,
        });
        self.emit_status(id, DownloadStatus::Completed, None);
        // Completion bypasses `set_status`, so fire the terminal notify hook here (daemon
        // background notifications must still see real completions, not just direct transitions).
        self.notify_terminal(id, DownloadStatus::Completed).await;
        self.emit_snapshot().await;
    }

    async fn execute_ftp_download(
        self: &Arc<Self>,
        id: &str,
        rec: &DownloadRecord,
        allow_local: bool,
    ) {
        let site_cred = match host_from_url(&rec.snapshot.url) {
            Some(h) => self.db.load_site_credential(h).await.ok().flatten(),
            None => None,
        };

        let probe = match probe_ftp(&rec.snapshot.url, site_cred.as_ref(), allow_local).await {
            Ok(p) => p,
            Err(e) => {
                self.fail_download(id, format!("ftp probe failed: {e}")).await;
                return;
            }
        };

        let filename = if rec.snapshot.downloaded_bytes > 0 {
            rec.snapshot.filename.clone()
        } else {
            probe.filename.clone()
        };
        let part_path = magicpart_path(&rec.snapshot.save_dir, id);

        let can_resume = probe.supports_resume
            && rec.snapshot.total_bytes == probe.total_bytes
            && rec.last_modified.is_some()
            && rec.last_modified == probe.last_modified
            && part_path.exists();

        let resume_offset = if can_resume {
            rec.snapshot
                .segments
                .first()
                .map(|s| s.downloaded)
                .unwrap_or(0)
        } else {
            let _ = tokio::fs::remove_file(&part_path).await;
            0
        };

        let p_open = part_path.clone();
        let total_for_file = probe.total_bytes;
        let force_non_sparse = {
            #[cfg(test)]
            {
                self.force_non_sparse.load(Ordering::Relaxed)
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        let open_res = tokio::task::spawn_blocking(move || {
            let (file, sparse) = open_or_create_part(&p_open, force_non_sparse)?;
            if sparse
                && let Some(len) = total_for_file
            {
                file.set_len(len)?;
            }
            Ok::<_, std::io::Error>((file, sparse))
        })
        .await;
        let (part_file, part_is_sparse) = match open_res {
            Ok(Ok(v)) => v,
            Ok(Err(e)) => {
                self.fail_download(id, format!("failed to open part file: {e}"))
                    .await;
                return;
            }
            Err(e) => {
                self.fail_download(id, format!("failed to prepare part file: {e}"))
                    .await;
                return;
            }
        };
        let mut pending_allocation: Option<(Arc<File>, u64, u64)> = None;
        if !part_is_sparse {
            let file = Arc::new(part_file);
            if let Some(total) = total_for_file {
                let f_meta = Arc::clone(&file);
                let cur_len = match tokio::task::spawn_blocking(move || {
                    f_meta.metadata().map(|m| m.len())
                })
                .await
                {
                    Ok(Ok(len)) => len,
                    Ok(Err(e)) => {
                        self.fail_download(id, format!("failed to inspect part file: {e}"))
                            .await;
                        return;
                    }
                    Err(e) => {
                        self.fail_download(id, format!("failed to inspect part file: {e}"))
                            .await;
                        return;
                    }
                };
                if cur_len < total {
                    pending_allocation = Some((file, cur_len, total));
                }
            }
        }

        let seg = SegmentProgress {
            index: 0,
            start: 0,
            end: probe.total_bytes.map(|t| t.saturating_sub(1)).unwrap_or(0),
            downloaded: resume_offset,
            state: SegmentState::Pending,
        };

        let _ = self
            .db
            .update_download_meta(
                id.to_string(),
                rec.snapshot.url.clone(),
                filename.clone(),
                probe.total_bytes,
                probe.supports_resume,
                1,
                1,
                false,
                None,
                probe.last_modified.clone(),
                None,
                vec![seg.clone()],
                now_ms(),
            )
            .await;

        {
            let mut dls = self.downloads.write().await;
            if let Some(r) = dls.get_mut(id) {
                r.last_modified = probe.last_modified.clone();
                r.snapshot.filename = filename.clone();
                r.snapshot.total_bytes = probe.total_bytes;
                r.snapshot.supports_range = probe.supports_resume;
                r.snapshot.connections = 1;
                r.snapshot.connections_effective = 1;
                r.snapshot.connections_clamped_by_host_cap = false;
                r.snapshot.segments = vec![seg.clone()];
                r.snapshot.allocating_bytes = None;
                r.snapshot.downloaded_bytes = resume_offset;
            }
        }

        self.set_status(id, DownloadStatus::Downloading, None, None, false)
            .await;

        let counters = Arc::new(SegmentCounters::new(
            0,
            seg.start,
            seg.end,
            resume_offset,
            SegmentState::Pending,
        ));
        let (cancel_tx, cancel_rx) = watch::channel(false);

        self.active.lock().await.insert(
            id.to_string(),
            ActiveTask {
                cancel_tx: cancel_tx.clone(),
                counters: vec![Arc::clone(&counters)],
                total_bytes: probe.total_bytes,
                total_bytes_atomic: None,
                last_bytes: resume_offset,
                last_tick: Instant::now(),
                smoothed_speed_bps: 0,
                allocating: None,
            },
        );

        let still_running = {
            let dls = self.downloads.read().await;
            dls.get(id)
                .is_some_and(|r| r.snapshot.status == DownloadStatus::Downloading)
                && !*cancel_rx.borrow()
        };
        if !still_running {
            self.active.lock().await.remove(id);
            return;
        }

        if let Some((alloc_file, start_len, total)) = pending_allocation.take() {
            let mut alloc_rx = cancel_rx.clone();
            match self
                .run_preallocation(id, alloc_file, start_len, total, &mut alloc_rx)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    self.active.lock().await.remove(id);
                    let final_seg = counters.snapshot_synced();
                    let downloaded = final_seg.downloaded;
                    self.flush_and_emit_progress(
                        id,
                        downloaded,
                        probe.total_bytes,
                        vec![final_seg],
                    )
                    .await;
                    return;
                }
                Err(e) => {
                    self.active.lock().await.remove(id);
                    self.fail_download(id, format!("failed to allocate part file: {e}"))
                        .await;
                    return;
                }
            }
        }

        let (retry_tx, mut retry_rx) = tokio::sync::mpsc::unbounded_channel::<RetryLogEntry>();
        let db_retry = self.db.clone();
        let id_retry = id.to_string();
        let retry_task = tokio::spawn(async move {
            while let Some(entry) = retry_rx.recv().await {
                let _ = db_retry.append_retry_log(id_retry.clone(), entry).await;
            }
        });

        let outcome = run_ftp_worker(FtpWorkSpec {
            url: rec.snapshot.url.clone(),
            site_cred,
            part_path: part_path.clone(),
            allow_local_network: allow_local,
            resume_offset,
            expected_total_bytes: probe.total_bytes,
            counters: Arc::clone(&counters),
            limiter: self.limiter.clone(),
            cancel_rx: cancel_rx.clone(),
            retry_tx,
            syncer: Arc::new(OsPartSyncer),
        })
        .await;

        let _ = retry_task.await;
        self.active.lock().await.remove(id);

        let final_seg = counters.snapshot_synced();
        let final_downloaded = final_seg.downloaded;
        self.flush_and_emit_progress(id, final_downloaded, probe.total_bytes, vec![final_seg])
            .await;

        match outcome {
            WorkerOutcome::Completed => {
                if let Some(total) = probe.total_bytes
                    && final_downloaded < total
                {
                    self.fail_download(
                        id,
                        format!(
                            "ftp transfer incomplete: downloaded {final_downloaded} of {total} bytes"
                        ),
                    )
                    .await;
                    return;
                }
                self.set_status(id, DownloadStatus::Merging, None, None, false)
                    .await;
                match finalize_magicpart(part_path, rec.snapshot.save_dir.clone(), filename).await {
                    Ok(final_path) => {
                        self.finalize_and_verify_sha256(
                            id,
                            final_path,
                            rec.snapshot.expected_sha256.as_deref(),
                        )
                        .await;
                    }
                    Err(e) => {
                        self.fail_download(id, format!("finalization failed: {e}"))
                            .await;
                    }
                }
            }
            WorkerOutcome::Paused => {
                let st = self
                    .downloads
                    .read()
                    .await
                    .get(id)
                    .map(|r| r.snapshot.status);
                if st == Some(DownloadStatus::Downloading) {
                    self.set_status(id, DownloadStatus::Paused, None, None, false)
                        .await;
                }
            }
            WorkerOutcome::Failed(e) | WorkerOutcome::RateLimited(e) => {
                self.fail_download(id, e).await;
            }
            WorkerOutcome::RangeUnsupportedFallback => {
                self.fail_download(id, "unexpected FTP fallback".into()).await;
            }
        }
    }

    fn allocation_step_bytes(&self) -> u64 {
        #[cfg(test)]
        {
            let override_bytes = self.allocation_step_override.load(Ordering::Relaxed);
            if override_bytes > 0 {
                override_bytes
            } else {
                NON_SPARSE_ALLOC_STEP_BYTES
            }
        }
        #[cfg(not(test))]
        {
            NON_SPARSE_ALLOC_STEP_BYTES
        }
    }

    /// Grows a non-sparse `.magicpart` from `start_len` to `total` in bounded steps by writing
    /// real zero-filled data. On NTFS with the sparse flag absent (and on FAT32/exFAT), growing
    /// with `set_len` alone only changes the logical length and defers the whole zero-fill onto
    /// the first high-offset worker write, stalling that worker for seconds. Writing zeros in
    /// bounded, spawn_blocking steps makes every range genuinely allocated before workers start
    /// and keeps each step short enough for Pause/Cancel to stay responsive.
    /// Returns `Ok(false)` when interrupted by pause/cancel; workers must not start in that case.
    async fn run_preallocation(
        &self,
        id: &str,
        file: Arc<File>,
        start_len: u64,
        total: u64,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> std::io::Result<bool> {
        let state = Arc::new(AllocationState {
            allocated: AtomicU64::new(start_len),
            total,
        });
        if let Some(active) = self.active.lock().await.get_mut(id) {
            active.allocating = Some(Arc::clone(&state));
        }
        {
            let mut dls = self.downloads.write().await;
            if let Some(rec) = dls.get_mut(id) {
                rec.snapshot.allocating_bytes = Some(start_len);
                rec.snapshot.downloaded_bytes = start_len;
                rec.snapshot.speed_bps = 0;
                rec.snapshot.eta_secs = None;
            }
        }
        self.emit_snapshot().await;

        let step_max = self.allocation_step_bytes().max(1);
        let zero_block = Arc::new(vec![0u8; step_max.min(total.saturating_sub(start_len).max(1)) as usize]);
        let mut cur = start_len;
        let mut outcome: std::io::Result<bool> = Ok(true);
        while cur < total {
            if *cancel_rx.borrow() {
                outcome = Ok(false);
                break;
            }
            #[cfg(test)]
            {
                let delay_ms = self.allocation_step_delay_ms.load(Ordering::Relaxed);
                if delay_ms > 0 {
                    tokio::select! {
                        biased;
                        _ = cancel_rx.changed() => {}
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                    if *cancel_rx.borrow() {
                        outcome = Ok(false);
                        break;
                    }
                }
            }
            let next_len = cur.saturating_add(step_max).min(total);
            let write_len = (next_len - cur) as usize;
            let f = Arc::clone(&file);
            let zeros = Arc::clone(&zero_block);
            let off = cur;
            let step_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
                write_all_at(&f, off, &zeros[..write_len])?;
                f.set_len(next_len)?;
                Ok(())
            })
            .await;
            match step_res {
                Ok(Ok(())) => {
                    cur = next_len;
                    state.allocated.store(cur, Ordering::Relaxed);
                    // Yield so pause/cancel tasks and progress ticks can run between steps.
                    tokio::task::yield_now().await;
                }
                Ok(Err(e)) => {
                    outcome = Err(e);
                    break;
                }
                Err(e) => {
                    outcome = Err(std::io::Error::other(format!(
                        "allocation step join error: {e}"
                    )));
                    break;
                }
            }
        }

        if let Some(active) = self.active.lock().await.get_mut(id) {
            active.allocating = None;
        }
        drop(file);

        // Restore durable segment progress and clear the allocation marker once allocation stops.
        {
            let mut dls = self.downloads.write().await;
            if let Some(rec) = dls.get_mut(id) {
                let resumed: u64 = rec.snapshot.segments.iter().map(|s| s.downloaded).sum();
                rec.snapshot.allocating_bytes = None;
                rec.snapshot.downloaded_bytes = resumed;
                rec.snapshot.speed_bps = 0;
                rec.snapshot.eta_secs = None;
            }
        }
        self.emit_snapshot().await;
        outcome
    }

    async fn progress_loop(self: Arc<Self>) {
        let mut tick_interval = tokio::time::interval(Duration::from_millis(200));
        let mut tick_count: u64 = 0;

        loop {
            tick_interval.tick().await;
            tick_count += 1;

            let mut db_flushes = Vec::new();

            {
                let mut active = self.active.lock().await;
                if active.is_empty() {
                    continue;
                }
                let now_inst = Instant::now();
                let now_epoch = now_ms();
                let mut batch = Vec::with_capacity(active.len());

                for (id, task) in active.iter_mut() {
                    let segs: Vec<SegmentProgress> =
                        task.counters.iter().map(|c| c.snapshot()).collect();
                    let allocating = task
                        .allocating
                        .as_ref()
                        .map(|a| a.allocated.load(Ordering::Relaxed));
                    let (downloaded, synced_downloaded, synced_segs) =
                        if let Some(allocated) = allocating {
                            (allocated, 0u64, Vec::new())
                        } else {
                            let (sd, ss) = synced_progress(&task.counters);
                            (segs.iter().map(|s| s.downloaded).sum(), sd, ss)
                        };
                    let speed = if let Some(_allocated) = allocating {
                        0
                    } else {
                        let dt = now_inst.duration_since(task.last_tick).as_secs_f64();
                        if dt >= 0.1 {
                            let delta = downloaded.saturating_sub(task.last_bytes);
                            let instant_bps = (delta as f64 / dt) as u64;
                            task.smoothed_speed_bps = if task.smoothed_speed_bps == 0 {
                                instant_bps
                            } else {
                                (task.smoothed_speed_bps * 3 + instant_bps) / 4
                            };
                            task.last_bytes = downloaded;
                            task.last_tick = now_inst;
                        }
                        task.smoothed_speed_bps
                    };

                    let live_total = task
                        .total_bytes_atomic
                        .as_ref()
                        .map(|a| a.load(Ordering::Relaxed))
                        .filter(|&v| v > 0)
                        .or(task.total_bytes);
                    if live_total.is_some() {
                        task.total_bytes = live_total;
                    }

                    let eta = if allocating.is_some() {
                        None
                    } else {
                        live_total.and_then(|total| {
                            if speed > 0 && total > downloaded {
                                Some((total - downloaded) / speed)
                            } else {
                                None
                            }
                        })
                    };

                    batch.push((
                        DownloadProgressTick {
                            id: id.clone(),
                            downloaded_bytes: downloaded,
                            total_bytes: live_total,
                            speed_bps: speed,
                            eta_secs: eta,
                            segments: segs,
                        },
                        synced_downloaded,
                        synced_segs,
                        allocating,
                    ));
                }

                // Update in-memory snapshot cache & emit ProgressBatch while still holding `active`
                // so a completing download cannot interleave stale ticks after `active.remove(id)`.
                let mut live_batch = Vec::with_capacity(batch.len());
                let mut global_speed_bps: u64 = 0;
                {
                    let mut dls = self.downloads.write().await;
                    for (tick, synced_downloaded, synced_segs, allocating) in batch {
                        if let Some(rec) = dls.get_mut(&tick.id)
                            && rec.snapshot.status == DownloadStatus::Downloading
                        {
                            rec.snapshot.downloaded_bytes = tick.downloaded_bytes;
                            if tick.total_bytes.is_some() {
                                rec.snapshot.total_bytes = tick.total_bytes;
                            }
                            rec.snapshot.allocating_bytes = allocating;
                            rec.snapshot.speed_bps = tick.speed_bps;
                            rec.snapshot.eta_secs = tick.eta_secs;
                            rec.snapshot.segments = tick.segments.clone();
                            global_speed_bps = global_speed_bps.saturating_add(tick.speed_bps);
                            if tick_count % 3 == 0 && allocating.is_none() && !synced_segs.is_empty()
                            {
                                // ~600ms batched DB offset flush (guarded by status = 'downloading').
                                // Persist only fsync-confirmed offsets so a crash cannot make resume
                                // skip bytes that never reached disk. Never persist allocation
                                // progress as downloaded bytes.
                                db_flushes.push(ProgressFlushItem {
                                    id: tick.id.clone(),
                                    downloaded_bytes: synced_downloaded,
                                    total_bytes: tick.total_bytes,
                                    updated_at_ms: now_epoch,
                                    segments: synced_segs,
                                    only_if_downloading: true,
                                });
                            }
                            live_batch.push(tick);
                        }
                    }
                }

                if !live_batch.is_empty() {
                    let _ = self.events_tx.send(DaemonEvent::ProgressBatch {
                        items: live_batch,
                        global_speed_bps,
                    });
                }
            }

            if !db_flushes.is_empty() {
                let _ = self.db.flush_progress(db_flushes).await;
            }
        }
    }

    async fn check_idle_cleanup(&self) {
        if self.active.lock().await.is_empty() {
            self.media_probe_cache.purge_expired();
            let _ = self.db.shrink_memory().await;
            if let Some(hook) = &self.idle_hook {
                hook();
            }
        }
    }

    /// Atomically moves an active task to Paused for an edit; false when an external
    /// pause/cancel/completion already won.
    async fn pause_for_edit(&self, id: &str) -> bool {
        let now = now_ms();
        let changed = {
            let mut dls = self.downloads.write().await;
            match dls.get_mut(id) {
                // The worker's own cancel may already have written Paused; that is the state
                // we want. External pauses are caught by the intent epoch before this call.
                Some(r) if r.snapshot.status == DownloadStatus::Paused => true,
                Some(r)
                    if matches!(
                        r.snapshot.status,
                        DownloadStatus::Downloading
                            | DownloadStatus::Probing
                            | DownloadStatus::Merging
                    ) =>
                {
                    r.snapshot.status = DownloadStatus::Paused;
                    r.snapshot.speed_bps = 0;
                    r.snapshot.eta_secs = None;
                    r.snapshot.updated_at_ms = now;
                    true
                }
                _ => false,
            }
        };
        if changed {
            let _ = self
                .db
                .update_status(
                    id.to_string(),
                    DownloadStatus::Paused,
                    None,
                    None,
                    now,
                    false,
                )
                .await;
            self.emit_status(id, DownloadStatus::Paused, None);
        }
        changed
    }

    /// Atomically claims `Probing/Queued/Downloading -> Downloading` so a pause/cancel that landed
    /// during the probe or file setup can never be overwritten.
    async fn begin_downloading(&self, id: &str) -> bool {
        let now = now_ms();
        let claimed = {
            let mut dls = self.downloads.write().await;
            match dls.get_mut(id) {
                Some(r) if matches!(
                    r.snapshot.status,
                    DownloadStatus::Probing
                        | DownloadStatus::Queued
                        | DownloadStatus::Downloading
                ) =>
                {
                    r.snapshot.status = DownloadStatus::Downloading;
                    r.snapshot.error = None;
                    r.snapshot.updated_at_ms = now;
                    true
                }
                _ => false,
            }
        };
        if !claimed {
            return false;
        }
        let _ = self
            .db
            .update_status(
                id.to_string(),
                DownloadStatus::Downloading,
                None,
                None,
                now,
                false,
            )
            .await;
        self.emit_status(id, DownloadStatus::Downloading, None);
        true
    }

    async fn set_status(
        &self,
        id: &str,
        status: DownloadStatus,
        error: Option<String>,
        filename: Option<String>,
        purge_auth: bool,
    ) {
        let now = now_ms();
        {
            let mut dls = self.downloads.write().await;
            if let Some(rec) = dls.get_mut(id) {
                rec.snapshot.status = status;
                rec.snapshot.error = error.clone();
                if let Some(f) = &filename {
                    rec.snapshot.filename = f.clone();
                }
                if !matches!(status, DownloadStatus::Downloading) {
                    rec.snapshot.allocating_bytes = None;
                    rec.snapshot.speed_bps = 0;
                    rec.snapshot.eta_secs = None;
                }
                rec.snapshot.updated_at_ms = now;
            }
        }
        let _ = self
            .db
            .update_status(
                id.to_string(),
                status,
                error.clone(),
                filename,
                now,
                purge_auth,
            )
            .await;
        self.emit_status(id, status, error);
        if matches!(
            status,
            DownloadStatus::Completed | DownloadStatus::Failed
        ) {
            self.notify_terminal(id, status).await;
        }
    }

    /// Invokes the installed [`StatusNotifyHook`] once per terminal download status.
    async fn notify_terminal(&self, id: &str, status: DownloadStatus) {
        let Some(hook) = self
            .status_notify_hook
            .read()
            .ok()
            .and_then(|slot| slot.clone())
        else {
            return;
        };
        let (filename, error) = {
            let dls = self.downloads.read().await;
            match dls.get(id) {
                Some(rec) => (rec.snapshot.filename.clone(), rec.snapshot.error.clone()),
                None => return,
            }
        };
        let (toast_enabled, sound_enabled, custom_sound, locale) = {
            let s = self.settings.read().await;
            (
                s.toast_notifications_enabled,
                s.sound_notifications_enabled,
                s.notification_sound.clone(),
                s.locale,
            )
        };
        if !toast_enabled && !sound_enabled {
            return;
        }
        hook(TerminalNotification {
            filename,
            failed: status == DownloadStatus::Failed,
            error,
            toast_enabled,
            sound_enabled,
            custom_sound,
            locale,
        });
    }

    /// Installs the terminal-status notification hook (daemon background notifications).
    pub fn set_status_notify_hook(&self, hook: StatusNotifyHook) {
        if let Ok(mut slot) = self.status_notify_hook.write() {
            *slot = Some(hook);
        }
    }

    async fn fail_download(&self, id: &str, message: String) {
        self.set_status(id, DownloadStatus::Failed, Some(message.clone()), None, false)
            .await;
        let _ = self.events_tx.send(DaemonEvent::ToastError { message });
    }

    fn emit_status(&self, id: &str, status: DownloadStatus, error: Option<String>) {
        let _ = self.events_tx.send(DaemonEvent::StatusChanged {
            id: id.to_string(),
            status,
            error,
        });
    }

    async fn emit_snapshot(&self) {
        let snap = self.get_snapshot().await;
        let _ = self.events_tx.send(DaemonEvent::Snapshot(snap));
    }

    // --- Phase 3: Multi-Queue, Scheduler, Batch/Import-Export, Site Grabber, Clipboard ---

    pub async fn get_queues(&self) -> Vec<DownloadQueue> {
        let mut list: Vec<DownloadQueue> = self.queues.read().await.values().cloned().collect();
        list.sort_by(|a, b| {
            let rank = |id: &str| match id {
                "main" => 0,
                "media" => 1,
                _ => 2,
            };
            rank(&a.id).cmp(&rank(&b.id)).then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub async fn upsert_queue(&self, mut queue: DownloadQueue) -> Result<Vec<DownloadQueue>, ManagerError> {
        queue.id = queue.id.trim().to_string();
        if queue.id.is_empty() {
            queue.id = Uuid::now_v7().to_string();
        }
        queue.max_concurrent = queue.max_concurrent.clamp(1, 32);
        self.db.upsert_queue(queue.clone()).await?;
        let sem = Arc::new(Semaphore::new(queue.max_concurrent as usize));
        self.queues.write().await.insert(queue.id.clone(), queue.clone());
        self.queue_semaphores.write().await.insert(queue.id, sem);
        let list = self.get_queues().await;
        let _ = self.events_tx.send(DaemonEvent::QueuesUpdated {
            queues: list.clone(),
        });
        Ok(list)
    }

    pub async fn delete_queue(&self, id: &str) -> Result<Vec<DownloadQueue>, ManagerError> {
        if id == "main" || id == "media" {
            return Err(ManagerError::InvalidState(
                "built-in queues cannot be deleted".into(),
            ));
        }
        self.db.delete_queue(id.to_string()).await?;
        self.queues.write().await.remove(id);
        self.queue_semaphores.write().await.remove(id);
        {
            let mut dls = self.downloads.write().await;
            for rec in dls.values_mut() {
                if rec.snapshot.queue_id == id {
                    rec.snapshot.queue_id = "main".to_string();
                }
            }
        }
        let schedules_changed = {
            let mut scheds = self.schedules.write().await;
            let before = scheds.len();
            scheds.retain(|s| s.queue_id != id);
            scheds.len() != before
        };
        if schedules_changed {
            self.scheduler_notify.notify_one();
            let updated_scheds = self.get_schedules().await;
            let _ = self.events_tx.send(DaemonEvent::SchedulesUpdated {
                schedules: updated_scheds,
            });
        }
        let list = self.get_queues().await;
        let _ = self.events_tx.send(DaemonEvent::QueuesUpdated {
            queues: list.clone(),
        });
        self.emit_snapshot().await;
        Ok(list)
    }

    pub async fn start_queue(self: &Arc<Self>, queue_id: &str) -> Result<usize, ManagerError> {
        let ids: Vec<String> = {
            let dls = self.downloads.read().await;
            dls.iter()
                .filter(|(_, r)| {
                    r.snapshot.queue_id == queue_id && r.snapshot.status == DownloadStatus::Paused
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        let count = ids.len();
        for id in ids {
            let _ = self.resume(&id).await;
        }
        Ok(count)
    }

    pub async fn stop_queue(&self, queue_id: &str) -> Result<usize, ManagerError> {
        let ids: Vec<String> = {
            let dls = self.downloads.read().await;
            dls.iter()
                .filter(|(_, r)| {
                    r.snapshot.queue_id == queue_id
                        && matches!(
                            r.snapshot.status,
                            DownloadStatus::Queued
                                | DownloadStatus::Probing
                                | DownloadStatus::Downloading
                        )
                })
                .map(|(id, _)| id.clone())
                .collect()
        };
        let count = ids.len();
        for id in ids {
            let _ = self.pause(&id).await;
        }
        Ok(count)
    }

    pub async fn get_schedules(&self) -> Vec<ScheduleRule> {
        let mut list = self.schedules.read().await.clone();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }

    pub async fn upsert_schedule(
        &self,
        mut rule: ScheduleRule,
    ) -> Result<Vec<ScheduleRule>, ManagerError> {
        if rule.id.trim().is_empty() {
            rule.id = Uuid::now_v7().to_string();
        }
        self.db.upsert_schedule(rule.clone()).await?;
        {
            let mut list = self.schedules.write().await;
            if let Some(existing) = list.iter_mut().find(|r| r.id == rule.id) {
                *existing = rule;
            } else {
                list.push(rule);
            }
        }
        self.scheduler_notify.notify_one();
        let updated = self.get_schedules().await;
        let _ = self
            .events_tx
            .send(DaemonEvent::SchedulesUpdated {
                schedules: updated.clone(),
            });
        Ok(updated)
    }

    pub async fn delete_schedule(&self, id: &str) -> Result<Vec<ScheduleRule>, ManagerError> {
        self.db.delete_schedule(id.to_string()).await?;
        {
            let mut list = self.schedules.write().await;
            list.retain(|r| r.id != id);
        }
        self.scheduler_notify.notify_one();
        let updated = self.get_schedules().await;
        let _ = self
            .events_tx
            .send(DaemonEvent::SchedulesUpdated {
                schedules: updated.clone(),
            });
        Ok(updated)
    }

    async fn scheduler_loop(self: Arc<Self>) {
        loop {
            let rules = self.schedules.read().await.clone();
            let (wd, hh, mm, ss) = current_local_time_parts();
            let due_list = next_transitions_after(&rules, wd, hh, mm, ss);

            if let Some(first) = due_list.first() {
                let deadline = tokio::time::Instant::now() + first.delay;
                tokio::select! {
                    _ = tokio::time::sleep_until(deadline) => {
                        for due in due_list {
                            match due.kind {
                                ScheduleTransitionKind::Start => {
                                    let _ = self.start_queue(&due.queue_id).await;
                                }
                                ScheduleTransitionKind::Stop => {
                                    let _ = self.stop_queue(&due.queue_id).await;
                                }
                            }
                        }
                        // Yield briefly past the exact second boundary so the same transitions aren't re-matched.
                        tokio::time::sleep(Duration::from_millis(1100)).await;
                    }
                    _ = self.scheduler_notify.notified() => {}
                }
            } else {
                self.scheduler_notify.notified().await;
            }
        }
    }

    async fn check_queue_post_action(self: &Arc<Self>, queue_id: &str) {
        let post_action = {
            let queues = self.queues.read().await;
            queues
                .get(queue_id)
                .map(|q| q.post_action)
                .unwrap_or(PostQueueAction::None)
        };
        if post_action == PostQueueAction::None {
            return;
        }

        let has_remaining = {
            let dls = self.downloads.read().await;
            dls.values().any(|r| {
                r.snapshot.queue_id == queue_id
                    && matches!(
                        r.snapshot.status,
                        DownloadStatus::Queued
                            | DownloadStatus::Probing
                            | DownloadStatus::Downloading
                            | DownloadStatus::Merging
                    )
            })
        };
        if !has_remaining {
            self.start_post_queue_countdown(post_action, 30).await;
        }
    }

    pub async fn start_post_queue_countdown(
        self: &Arc<Self>,
        action: PostQueueAction,
        seconds: u16,
    ) {
        if action == PostQueueAction::None {
            return;
        }
        self.cancel_post_queue_action().await;
        let (tx, mut rx) = watch::channel(false);
        *self.post_action_cancel.lock().await = Some(tx);

        let mgr = Arc::clone(self);
        tokio::spawn(async move {
            for remaining in (1..=seconds).rev() {
                let _ = mgr.events_tx.send(DaemonEvent::PostQueueCountdown {
                    action,
                    seconds_remaining: remaining,
                });
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                    _ = rx.changed() => {
                        if *rx.borrow() {
                            return;
                        }
                    }
                }
            }
            *mgr.post_action_cancel.lock().await = None;
            let _ = mgr.confirm_post_queue_action(action).await;
        });
    }

    pub async fn cancel_post_queue_action(&self) {
        if let Some(tx) = self.post_action_cancel.lock().await.take() {
            let _ = tx.send(true);
            let _ = self.events_tx.send(DaemonEvent::PostQueueCountdown {
                action: PostQueueAction::None,
                seconds_remaining: 0,
            });
        }
    }

    pub async fn confirm_post_queue_action(&self, action: PostQueueAction) -> Result<(), String> {
        self.cancel_post_queue_action().await;
        match action {
            PostQueueAction::None => Ok(()),
            PostQueueAction::ExitDaemon => {
                let _ = self.exit_requested_tx.send(true);
                Ok(())
            }
            other => self.power_executor.execute(other),
        }
    }

    pub async fn add_batch_downloads(
        self: &Arc<Self>,
        req: BatchAddRequest,
        untrusted_source: bool,
    ) -> (Vec<String>, Vec<String>) {
        let mut download_ids = Vec::new();
        let mut failed = Vec::new();
        if req.urls.len() > MAX_BATCH_URLS {
            failed.push(format!(
                "batch size {} exceeds maximum limit of {MAX_BATCH_URLS} URLs",
                req.urls.len()
            ));
            return (download_ids, failed);
        }
        let policy = DownloadAddPolicy {
            strip_save_dir: untrusted_source,
            enforce_under_root: untrusted_source,
            force_disallow_local_network: false,
        };
        for url in req.urls {
            let add_req = AddDownloadRequest {
                url: url.clone(),
                filename_hint: None,
                save_dir: req.save_dir.clone(),
                capture: None,
                note: None,
                headers: Default::default(),
                cookies: None,
                referrer: None,
                user_agent: None,
                connections: req.connections,
                category: req.category,
                start_immediately: req.start_immediately,
                confirm_in_ui: false,
                bulk_confirmed: false,
                task_kind: DownloadTaskKind::Http,
                expected_sha256: None,
                queue_id: req.queue_id.clone(),
                client_profile: None,
            };
            match self.add_download_inner(add_req, policy, false).await {
                Ok(id) => download_ids.push(id),
                Err(e) => failed.push(format!("{url}: {e}")),
            }
        }
        if !download_ids.is_empty() {
            self.emit_snapshot().await;
        }
        (download_ids, failed)
    }

    pub async fn import_downloads(
        self: &Arc<Self>,
        format: DownloadListFormat,
        content: &str,
        save_dir: Option<PathBuf>,
        queue_id: Option<String>,
        start_immediately: bool,
        untrusted_source: bool,
    ) -> Result<(Vec<String>, Vec<String>), ManagerError> {
        let items = parse_import_list(format, content)?;
        let mut download_ids = Vec::new();
        let mut failed = Vec::new();
        let policy = DownloadAddPolicy {
            strip_save_dir: untrusted_source,
            enforce_under_root: untrusted_source,
            force_disallow_local_network: false,
        };
        for item in items {
            let add_req = AddDownloadRequest {
                url: item.url.clone(),
                filename_hint: item.filename,
                save_dir: item.save_dir.or_else(|| save_dir.clone()),
                capture: None,
                note: None,
                headers: Default::default(),
                cookies: None,
                referrer: None,
                user_agent: None,
                connections: None,
                category: item.category,
                start_immediately,
                confirm_in_ui: false,
                bulk_confirmed: false,
                task_kind: DownloadTaskKind::Http,
                expected_sha256: item.expected_sha256,
                queue_id: item.queue_id.or_else(|| queue_id.clone()),
                client_profile: None,
            };
            match self.add_download_inner(add_req, policy, false).await {
                Ok(id) => download_ids.push(id),
                Err(e) => failed.push(format!("{}: {e}", item.url)),
            }
        }
        if !download_ids.is_empty() {
            self.emit_snapshot().await;
        }
        Ok((download_ids, failed))
    }

    pub async fn export_downloads(
        &self,
        format: DownloadListFormat,
        ids: Option<&[String]>,
    ) -> Result<(String, usize), ManagerError> {
        let dls = self.downloads.read().await;
        let mut records: Vec<&DownloadRecord> = dls
            .values()
            .filter(|r| match ids {
                Some(filter) => filter.iter().any(|id| id == &r.snapshot.id),
                None => true,
            })
            .collect();
        records.sort_by(|a, b| b.snapshot.created_at_ms.cmp(&a.snapshot.created_at_ms));
        let items: Vec<ExportedDownloadItem> = records
            .into_iter()
            .map(|r| ExportedDownloadItem {
                url: r.snapshot.url.clone(),
                filename: Some(r.snapshot.filename.clone()),
                save_dir: Some(r.snapshot.save_dir.clone()),
                category: Some(r.snapshot.category),
                queue_id: Some(r.snapshot.queue_id.clone()),
                expected_sha256: r.snapshot.expected_sha256.clone(),
            })
            .collect();
        let count = items.len();
        let content = export_download_list(format, &items)?;
        Ok((content, count))
    }

    pub async fn scan_site(&self, req: &SiteGrabRequest) -> Result<SiteGrabResult, ManagerError> {
        let settings = self.settings.read().await.clone();
        let allow_local = settings.allow_local_network_downloads;
        let client = self.client.read().await.clone();
        let hook = self.idle_hook.as_deref();
        Ok(scan_site_with_rules(
            &client,
            req,
            allow_local,
            hook,
            &settings.category_rules,
        )
        .await?)
    }

    pub async fn check_clipboard_text(&self, text: &str) -> Option<ClipboardUrlCandidate> {
        let settings = self.settings.read().await.clone();
        extract_clipboard_url_candidate_with_rules(
            text,
            &settings.clipboard_extensions,
            &settings.category_rules,
        )
    }
}

/// Durable progress view of live segment counters: only fsync-confirmed offsets may be
/// persisted to SQLite or reused as resume positions.
fn synced_progress(counters: &[Arc<SegmentCounters>]) -> (u64, Vec<SegmentProgress>) {
    let segs: Vec<SegmentProgress> = counters.iter().map(|c| c.snapshot_synced()).collect();
    let total = segs.iter().map(|s| s.downloaded).sum();
    (total, segs)
}

fn verify_transfer_complete(
    segments: &[SegmentProgress],
    total_bytes: Option<u64>,
    use_ranged: bool,
) -> Result<(), String> {
    let downloaded_sum: u64 = segments.iter().map(|s| s.downloaded).sum();
    if use_ranged {
        for seg in segments {
            let expected_len = seg.end.saturating_sub(seg.start) + 1;
            if seg.state != SegmentState::Done || seg.downloaded < expected_len {
                return Err(format!(
                    "segment {} incomplete ({}/{} bytes, state={:?})",
                    seg.index, seg.downloaded, expected_len, seg.state
                ));
            }
        }
    } else if segments.iter().any(|s| s.state != SegmentState::Done) {
        return Err("download stream did not finish cleanly".to_string());
    }
    if let Some(total) = total_bytes
        && downloaded_sum < total
    {
        return Err(format!(
            "download incomplete: downloaded {downloaded_sum} of {total} bytes"
        ));
    }
    Ok(())
}

fn normalize_completed_segments(
    segments: &[SegmentProgress],
    supports_range: bool,
    final_size: u64,
) -> Vec<SegmentProgress> {
    if segments.is_empty() {
        return Vec::new();
    }
    if segments.len() == 1 && !supports_range {
        return vec![SegmentProgress {
            index: segments[0].index,
            start: 0,
            end: final_size.saturating_sub(1),
            downloaded: final_size,
            state: SegmentState::Done,
        }];
    }
    segments
        .iter()
        .map(|s| {
            let seg_len = if final_size == 0 {
                0
            } else {
                s.end.saturating_sub(s.start) + 1
            };
            SegmentProgress {
                index: s.index,
                start: s.start,
                end: s.end,
                downloaded: seg_len,
                state: SegmentState::Done,
            }
        })
        .collect()
}

/// Result of applying a learned host cap to one attempt's requested connection count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HostConnectionDecision {
    effective: u8,
    clamped_by_host_cap: bool,
    /// The stored row was disproven by this probe; its cap must be forgotten, not re-applied.
    contradicts_stored_cap: bool,
}

/// Resolves how many connections this attempt may use.
///
/// The learned row is advisory, never authoritative:
/// - an expired row (older than the host-capability TTL) is ignored, so a host is re-validated;
/// - a row claiming `supports_range = false` is ignored when the fresh probe proves ranges and a
///   total size, which also prevents an earlier crippled probe from sticking forever;
/// - only a fresh, non-contradicted row may lower the requested count.
fn decide_host_connections(
    requested: u8,
    cap: Option<&HostCapability>,
    probe_proves_range_and_size: bool,
    now_ms: i64,
) -> HostConnectionDecision {
    let requested = requested.clamp(1, 32);
    let Some(cap) = cap else {
        return HostConnectionDecision {
            effective: requested,
            clamped_by_host_cap: false,
            contradicts_stored_cap: false,
        };
    };
    if !cap.is_fresh(now_ms) {
        return HostConnectionDecision {
            effective: requested,
            clamped_by_host_cap: false,
            contradicts_stored_cap: false,
        };
    }
    if probe_proves_range_and_size && cap.supports_range == Some(false) {
        return HostConnectionDecision {
            effective: requested,
            clamped_by_host_cap: false,
            contradicts_stored_cap: true,
        };
    }
    let effective = requested.min(cap.max_connections.clamp(1, 32));
    HostConnectionDecision {
        effective,
        clamped_by_host_cap: effective < requested,
        contradicts_stored_cap: false,
    }
}

/// A 429 only proves a lower cap when the attempt itself used more than one connection.
/// Returning `None` for `initial_connections <= 1` is the anti-self-confirmation guard: our own
/// clamped single-connection attempt must never rewrite the row that produced the clamp.
fn learned_cap_after_rate_limit(initial_connections: u8) -> Option<u8> {
    (initial_connections > 1).then(|| (initial_connections / 2).max(1))
}

/// Cap update proven by a completed transfer: only a completed *ranged* transfer may raise the
/// stored width or overwrite a `supports_range = false` verdict.
fn cap_upgrade_after_completed_transfer(
    cap: &HostCapability,
    effective_connections: u8,
    used_ranged: bool,
) -> Option<u8> {
    if !used_ranged {
        return None;
    }
    let effective = effective_connections.clamp(1, 32);
    (effective > cap.max_connections || cap.supports_range == Some(false))
        .then(|| effective.max(cap.max_connections))
}

/// Whether the tail racer may open one extra connection for this attempt.
///
/// Must honour the user's connection choice, any learned per-host cap clamp, and the number
/// of planned segment workers: the racer is only allowed when at least one connection slot of
/// the effective limit remains free.
fn tail_race_allowed(
    requested_conns: u8,
    effective_conns: u8,
    clamped_by_host_cap: bool,
    planned_workers: usize,
) -> bool {
    requested_conns.clamp(1, 32) > 1
        && effective_conns.clamp(1, 32) > 1
        && !clamped_by_host_cap
        && planned_workers < effective_conns as usize
}

fn plan_segments(
    total_bytes: Option<u64>,
    supports_range: bool,
    requested_conns: u8,
) -> (Vec<SegmentProgress>, bool) {
    let Some(total) = total_bytes else {
        return (
            vec![SegmentProgress {
                index: 0,
                start: 0,
                end: 0,
                downloaded: 0,
                state: SegmentState::Pending,
            }],
            false,
        );
    };

    if !supports_range || total < MIN_SEGMENT_BYTES * 2 || requested_conns <= 1 {
        return (
            vec![SegmentProgress {
                index: 0,
                start: 0,
                end: total.saturating_sub(1),
                downloaded: 0,
                state: SegmentState::Pending,
            }],
            supports_range && total > 0,
        );
    }

    let max_by_size = (total / MIN_SEGMENT_BYTES).clamp(1, 32) as u8;
    let count = requested_conns.clamp(1, 32).min(max_by_size).max(1);
    let chunk_size = total / count as u64;
    let mut segs = Vec::with_capacity(count as usize);

    for i in 0..count {
        let start = i as u64 * chunk_size;
        let end = if i == count - 1 {
            total - 1
        } else {
            (i as u64 + 1) * chunk_size - 1
        };
        segs.push(SegmentProgress {
            index: i,
            start,
            end,
            downloaded: 0,
            state: SegmentState::Pending,
        });
    }

    (segs, true)
}

/// Builds the credential-safe header view persisted for display and event payloads.
fn redacted_auth_map(auth: &AuthContext) -> std::collections::BTreeMap<String, String> {
    let mut map = auth.headers.clone();
    if let Some(c) = &auth.cookies {
        map.insert("Cookie".into(), c.clone());
    }
    if let Some(r) = &auth.referrer {
        map.insert("Referer".into(), r.clone());
    }
    if let Some(ua) = &auth.user_agent {
        map.insert("User-Agent".into(), ua.clone());
    }
    redact_headers(&map)
}

/// Validates the folder chosen by request/rule/category/default precedence.
///
/// User-configured rule or category folders outside the download root are contained for
/// untrusted callers: they fall back to the root and are logged instead of failing the add.
fn validate_resolved_save_dir(
    chosen_dir: &Path,
    dir_source: SaveDirSource,
    default_root: &Path,
    enforce_under_root: bool,
) -> Result<PathBuf, ProbeError> {
    match dir_source {
        SaveDirSource::Default => validate_save_dir(None, default_root, enforce_under_root),
        SaveDirSource::Request => validate_save_dir(Some(chosen_dir), default_root, enforce_under_root),
        SaveDirSource::Rule | SaveDirSource::Category => {
            match validate_save_dir(Some(chosen_dir), default_root, enforce_under_root) {
                Ok(path) => Ok(path),
                Err(err) if enforce_under_root => {
                    tracing::warn!(
                        folder = %chosen_dir.display(),
                        root = %default_root.display(),
                        source = ?dir_source,
                        error = %err,
                        "configured save folder outside download root; falling back to root"
                    );
                    validate_save_dir(None, default_root, enforce_under_root)
                }
                Err(err) => Err(err),
            }
        }
    }
}

fn host_from_url(raw: &str) -> Option<String> {
    url::Url::parse(raw)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

fn compute_file_sha256(path: &std::path::Path) -> Result<String, std::io::Error> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn build_http_client_fallback_client() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .pool_idle_timeout(Duration::from_secs(30))
        .build()
        .expect("build fallback reqwest client")
}

fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

struct ProfileProbe {
    result: UrlProbeResult,
    same_origin: bool,
    profile: ClientProfile,
    client: Client,
    auth: AuthContext,
}

/// Probes with the selected profile, retrying exactly once with a different browser family on
/// 403/429. Callers decide whether to remember the winning profile per host.
async fn probe_with_profile_retry(
    factory: &HttpClientFactory,
    url: &str,
    auth: &AuthContext,
    filename_hint: Option<&str>,
    allow_local: bool,
    start: ClientProfile,
) -> Result<ProfileProbe, ProbeError> {
    probe_with_profile_retry_with_rules(
        factory,
        url,
        auth,
        filename_hint,
        allow_local,
        start,
        &[],
    )
    .await
}

async fn probe_with_profile_retry_with_rules(
    factory: &HttpClientFactory,
    url: &str,
    auth: &AuthContext,
    filename_hint: Option<&str>,
    allow_local: bool,
    start: ClientProfile,
    category_rules: &[CategoryRule],
) -> Result<ProfileProbe, ProbeError> {
    let mut profile = start;
    let mut attempts = 0;
    loop {
        attempts += 1;
        let client = factory
            .client_for(&profile)
            .await
            .unwrap_or_else(|_| build_http_client_fallback_client());
        let effective = apply_profile_to_auth(auth, &profile);
        match probe_url_with_rules(
            &client,
            url,
            &effective,
            filename_hint,
            allow_local,
            category_rules,
        )
        .await
        {
            Ok((result, same_origin)) => {
                return Ok(ProfileProbe {
                    result,
                    same_origin,
                    profile,
                    client,
                    auth: effective,
                });
            }
            Err(err) => {
                let retryable = matches!(
                    err,
                    ProbeError::HttpStatus(403) | ProbeError::HttpStatus(429)
                );
                // Phase-03 contract: exactly one profile retry, never a loop.
                if retryable
                    && attempts < 2
                    && let Some(next) = next_profile(&profile)
                {
                    profile = next;
                    continue;
                }
                return Err(err);
            }
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use magicdown_protocol::DownloadCategory;

    /// Merge-safe base request: new protocol fields (e.g. `client_profile`) must not break
    /// this test, so callers only override the fields they care about.
    fn test_add_request(url: &str, filename: &str) -> AddDownloadRequest {
        AddDownloadRequest {
            url: url.to_string(),
            filename_hint: Some(filename.to_string()),
            start_immediately: false,
            ..Default::default()
        }
    }

    #[test]
    fn synced_progress_persists_only_durable_offsets() {
        let c = Arc::new(SegmentCounters::new(
            0,
            0,
            999,
            0,
            magicdown_protocol::SegmentState::Pending,
        ));
        c.downloaded.store(900, Ordering::Release);
        c.publish_synced(400);
        let (total, segs) = synced_progress(&[Arc::clone(&c)]);
        assert_eq!(total, 400);
        assert_eq!(segs[0].downloaded, 400);
        // Live UI progress still reflects the unsynced written bytes.
        assert_eq!(c.snapshot().downloaded, 900);
        assert!(segs[0].downloaded <= c.get_synced());
    }

    fn sample_host_cap(max_connections: u8, supports_range: Option<bool>, updated_at_ms: i64) -> HostCapability {
        HostCapability {
            host: "cdn.example.com".into(),
            max_connections,
            supports_range,
            client_profile: None,
            updated_at_ms,
        }
    }

    #[test]
    fn host_cap_expires_after_ttl_and_completed_ranged_transfer_upgrades_it() {
        let ttl = crate::db::HOST_CAPABILITY_TTL_MS;
        let cap = sample_host_cap(2, Some(true), 1_000);

        let fresh = decide_host_connections(8, Some(&cap), true, 1_000 + ttl - 1);
        assert_eq!(fresh.effective, 2);
        assert!(fresh.clamped_by_host_cap);

        let expired = decide_host_connections(8, Some(&cap), true, 1_000 + ttl + 1);
        assert_eq!(expired.effective, 8, "an expired cap must be re-validated");
        assert!(!expired.clamped_by_host_cap);

        assert_eq!(
            cap_upgrade_after_completed_transfer(&cap, 8, true),
            Some(8),
            "a completed ranged transfer at 8 connections must raise the stored cap"
        );
        assert_eq!(
            cap_upgrade_after_completed_transfer(&cap, 1, false),
            None,
            "a single-connection transfer proves nothing about ranges"
        );
    }

    #[test]
    fn tail_race_requires_spare_connection_budget_and_multiple_connections() {
        // User asked for one connection: never open a second speculative connection.
        assert!(!tail_race_allowed(1, 1, false, 1));
        // Learned host cap clamped the attempt to one connection.
        assert!(!tail_race_allowed(8, 1, true, 1));
        // Clamped attempts must not race on top of the learned cap.
        assert!(!tail_race_allowed(8, 2, true, 1));
        // All effective connection slots are already used by planned segment workers.
        assert!(!tail_race_allowed(2, 2, false, 2));
        assert!(!tail_race_allowed(8, 8, false, 8));
        // Spare budget: one planned worker under an effective limit of two fits one racer.
        assert!(tail_race_allowed(2, 2, false, 1));
        assert!(tail_race_allowed(8, 8, false, 4));
    }

    #[test]
    fn clamped_single_connection_attempt_never_rewrites_the_host_cap() {
        assert_eq!(
            learned_cap_after_rate_limit(1),
            None,
            "a 429 on our own clamped 1-connection attempt must not re-learn cap 1"
        );
        assert_eq!(learned_cap_after_rate_limit(8), Some(4));
        assert_eq!(learned_cap_after_rate_limit(2), Some(1));
    }

    #[test]
    fn host_with_stale_unsupported_range_row_recovers_after_ranged_probe() {
        let cap = sample_host_cap(1, Some(false), 1_000);

        // Fresh probe reports range support and a total size: the row is contradicted.
        let probed = decide_host_connections(8, Some(&cap), true, 1_001);
        assert_eq!(
            probed.effective, 8,
            "a stale supports_range=0 row must not clamp a range-proving probe"
        );
        assert!(!probed.clamped_by_host_cap);
        assert!(
            probed.contradicts_stored_cap,
            "a contradicted verdict must be invalidated, not re-armed at this attempt's width"
        );

        // No range proof from the probe yet: the stored (fresh) verdict still applies.
        let unproven = decide_host_connections(8, Some(&cap), false, 1_001);
        assert_eq!(unproven.effective, 1);
        assert!(unproven.clamped_by_host_cap);

        // Successful ranged completion overwrites the stale verdict and the cap.
        assert_eq!(cap_upgrade_after_completed_transfer(&cap, 8, true), Some(8));
    }

    #[test]
    fn plan_segments_handles_64mib_multiples_and_large_files() {
        // 64 MiB exact (256 * 256 KiB) previously truncated to 0 as u8 -> 1 connection!
        let (segs_64m, ranged_64m) = plan_segments(Some(64 * 1024 * 1024), true, 16);
        assert!(ranged_64m);
        assert_eq!(segs_64m.len(), 16);

        // 64.5 MiB (258 * 256 KiB) previously truncated to 2 as u8!
        let (segs_64_5m, ranged_64_5m) =
            plan_segments(Some(64 * 1024 * 1024 + 512 * 1024), true, 16);
        assert!(ranged_64_5m);
        assert_eq!(segs_64_5m.len(), 16);

        // 1 GiB (4096 * 256 KiB) with 32 connections
        let (segs_1g, ranged_1g) = plan_segments(Some(1024 * 1024 * 1024), true, 32);
        assert!(ranged_1g);
        assert_eq!(segs_1g.len(), 32);
        assert_eq!(segs_1g.first().unwrap().start, 0);
        assert_eq!(segs_1g.last().unwrap().end, 1024 * 1024 * 1024 - 1);
    }

    #[tokio::test]
    async fn delete_queue_removes_orphaned_schedules() {
        let dir = std::env::temp_dir().join(format!("magicdown-mgr-qdel-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = DownloadManager::new(dir.join("test.db"), None).await.unwrap();

        mgr.upsert_queue(DownloadQueue {
            id: "night".into(),
            name: "Night".into(),
            max_concurrent: 2,
            post_action: PostQueueAction::None,
        })
        .await
        .unwrap();
        mgr.upsert_schedule(ScheduleRule {
            id: "sched-night".into(),
            queue_id: "night".into(),
            start_hhmm: Some("01:00".into()),
            stop_hhmm: Some("05:00".into()),
            days_mask: 0b0111_1111,
            enabled: true,
        })
        .await
        .unwrap();
        assert_eq!(mgr.get_schedules().await.len(), 1);

        mgr.delete_queue("night").await.unwrap();
        assert!(
            mgr.get_schedules().await.is_empty(),
            "deleting a queue must remove orphaned schedules targeting it"
        );

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn post_queue_action_does_not_fire_on_pause_cancel_or_fail() {
        struct RecordingPower(Arc<std::sync::Mutex<Vec<PostQueueAction>>>);
        impl PowerActionExecutor for RecordingPower {
            fn execute(&self, action: PostQueueAction) -> Result<(), String> {
                self.0.lock().unwrap().push(action);
                Ok(())
            }
        }

        let dir = std::env::temp_dir().join(format!("magicdown-mgr-post-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = Arc::new(std::sync::Mutex::new(Vec::new()));
        let mgr = DownloadManager::new_with_power_executor(
            dir.join("test.db"),
            None,
            Arc::new(RecordingPower(Arc::clone(&log))),
        )
        .await
        .unwrap();

        // Configure queue with Shutdown post_action and enable local network for dead loopback port
        let mut settings = mgr.settings().await;
        settings.allow_local_network_downloads = true;
        settings.default_download_dir = dir.clone();
        mgr.update_settings(settings).await.unwrap();

        mgr.upsert_queue(DownloadQueue {
            id: "shutdown_q".into(),
            name: "ShutdownQ".into(),
            max_concurrent: 1,
            post_action: PostQueueAction::Shutdown,
        })
        .await
        .unwrap();

        let mut events = mgr.subscribe();
        // Bind then drop listener so connection immediately fails (Failed status)
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_port = l.local_addr().unwrap().port();
        drop(l);

        let dl_id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://127.0.0.1:{dead_port}/fail.bin"),
                    filename_hint: None,
                    save_dir: Some(dir.clone()),
                    capture: None,
                    note: None,
                    headers: Default::default(),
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
                    queue_id: Some("shutdown_q".into()),
                    client_profile: None,
                },
                false,
            )
            .await
            .unwrap();

        // Wait until download transitions to Failed
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_countdown = false;
        let mut saw_failed = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(300), events.recv()).await {
                Ok(Ok(DaemonEvent::PostQueueCountdown { action, .. }))
                    if action != PostQueueAction::None =>
                {
                    saw_countdown = true;
                }
                Ok(Ok(DaemonEvent::StatusChanged {
                    id,
                    status: DownloadStatus::Failed,
                    ..
                })) if id == dl_id => {
                    saw_failed = true;
                    // Give a short window to verify no countdown event follows
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    while let Ok(ev) = events.try_recv() {
                        if let DaemonEvent::PostQueueCountdown { action, .. } = ev
                            && action != PostQueueAction::None
                        {
                            saw_countdown = true;
                        }
                    }
                    break;
                }
                _ => {}
            }
        }

        assert!(saw_failed, "download should have failed");
        assert!(
            !saw_countdown,
            "post-queue countdown must NOT trigger when download ends in Failed"
        );
        assert!(log.lock().unwrap().is_empty());

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn status_notify_hook_receives_terminal_outcomes_with_preferences() {
        let dir = std::env::temp_dir().join(format!("magicdown-mgr-notify-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = DownloadManager::new(dir.join("test.db"), None).await.unwrap();

        let mut settings = mgr.settings().await;
        settings.allow_local_network_downloads = true;
        settings.toast_notifications_enabled = true;
        settings.sound_notifications_enabled = false;
        settings.locale = LocaleMode::Vi;
        mgr.update_settings(settings).await.unwrap();

        let seen = Arc::new(std::sync::Mutex::new(Vec::<TerminalNotification>::new()));
        let sink = Arc::clone(&seen);
        mgr.set_status_notify_hook(Arc::new(move |n| sink.lock().unwrap().push(n)));

        let id = mgr
            .add_download(test_add_request("http://127.0.0.1:9/payload.zip", "payload.zip"), false)
            .await
            .unwrap();

        // Non-terminal transition must not notify.
        mgr.set_status(&id, DownloadStatus::Probing, None, None, false)
            .await;
        assert!(seen.lock().unwrap().is_empty());

        mgr.set_status(&id, DownloadStatus::Completed, None, None, false)
            .await;
        mgr.set_status(&id, DownloadStatus::Failed, Some("boom".into()), None, false)
            .await;

        let events = seen.lock().unwrap().clone();
        assert_eq!(events.len(), 2);
        assert!(!events[0].failed);
        assert_eq!(events[0].filename, "payload.zip");
        assert!(events[0].toast_enabled);
        assert!(!events[0].sound_enabled);
        assert_eq!(events[0].locale, LocaleMode::Vi);
        assert!(events[1].failed);
        assert_eq!(events[1].error.as_deref(), Some("boom"));

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn status_notify_hook_is_optional_and_replaceable() {
        let dir = std::env::temp_dir().join(format!("magicdown-mgr-hook-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let mut settings = mgr.settings().await;
        settings.allow_local_network_downloads = true;
        mgr.update_settings(settings).await.unwrap();

        let id = mgr
            .add_download(
                test_add_request("http://127.0.0.1:9/hook.zip", "hook.zip"),
                false,
            )
            .await
            .unwrap();

        // No hook installed: a terminal transition must not panic or block.
        mgr.set_status(&id, DownloadStatus::Completed, None, None, false)
            .await;

        let first = Arc::new(std::sync::Mutex::new(0usize));
        let sink = Arc::clone(&first);
        mgr.set_status_notify_hook(Arc::new(move |_| {
            *sink.lock().unwrap() += 1;
        }));
        mgr.set_status(&id, DownloadStatus::Failed, Some("boom".into()), None, false)
            .await;
        assert_eq!(*first.lock().unwrap(), 1);

        let second = Arc::new(std::sync::Mutex::new(0usize));
        let sink = Arc::clone(&second);
        mgr.set_status_notify_hook(Arc::new(move |_| {
            *sink.lock().unwrap() += 1;
        }));
        mgr.set_status(&id, DownloadStatus::Completed, None, None, false)
            .await;
        assert_eq!(
            *first.lock().unwrap(),
            1,
            "a replaced hook must not receive later notifications"
        );
        assert_eq!(*second.lock().unwrap(), 1);

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn wait_snapshot_status(
        mgr: &DownloadManager,
        id: &str,
        target: DownloadStatus,
        timeout: Duration,
    ) -> DownloadSnapshot {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let snap = mgr.get_snapshot().await;
            if let Some(d) = snap.downloads.iter().find(|d| d.id == id) {
                if d.status == target {
                    return d.clone();
                }
                if matches!(d.status, DownloadStatus::Failed | DownloadStatus::Cancelled)
                    && target != d.status
                {
                    panic!("unexpected status {:?}: {:?}", d.status, d.error);
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {target:?}"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn setup_nonsparse_manager(dir: &std::path::Path) -> Arc<DownloadManager> {
        std::fs::create_dir_all(dir).unwrap();
        let mgr = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let mut settings = AppSettings::default();
        settings.default_download_dir = dir.join("downloads");
        settings.allow_local_network_downloads = true;
        settings.default_connections = 2;
        mgr.update_settings(settings).await.unwrap();
        mgr.force_non_sparse.store(true, Ordering::Relaxed);
        mgr.allocation_step_override
            .store(1024 * 1024, Ordering::Relaxed);
        mgr
    }

    #[tokio::test]
    async fn non_sparse_allocation_pauses_promptly_and_resumes_to_exact_sha256() {
        use magicdown_testserver::{TestServerConfig, start_http_test_server};

        let payload: Arc<Vec<u8>> = Arc::new(
            (0..6 * 1024 * 1024u32)
                .map(|i| (i.wrapping_mul(31) ^ (i >> 8)) as u8)
                .collect(),
        );
        let expected_sha = {
            let mut h = Sha256::new();
            h.update(payload.as_slice());
            hex::encode(h.finalize())
        };
        let (addr, _stats, srv) = start_http_test_server(TestServerConfig {
            payload: Arc::clone(&payload),
            supports_range: true,
            ..Default::default()
        })
        .await;

        let dir = std::env::temp_dir().join(format!(
            "magicdown-alloc-pause-{}",
            Uuid::now_v7()
        ));
        let mgr = setup_nonsparse_manager(&dir).await;
        mgr.allocation_step_delay_ms
            .store(40, Ordering::Relaxed);

        let id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://{addr}/file.bin"),
                    filename_hint: Some("n.bin".into()),
                    connections: Some(2),
                    start_immediately: true,
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let part_path = magicpart_path(&dir.join("downloads"), &id);

        // Wait until bounded allocation has made partial progress.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let snap = mgr.get_snapshot().await;
            let d = snap.downloads.iter().find(|d| d.id == id).unwrap();
            if d.allocating_bytes.is_some_and(|b| b >= 2 * 1024 * 1024) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "allocation did not make bounded progress (status={:?}, alloc={:?})",
                d.status,
                d.allocating_bytes
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        let paused_at = std::time::Instant::now();
        mgr.pause(&id).await.unwrap();
        let paused_snap = wait_snapshot_status(
            &mgr,
            &id,
            DownloadStatus::Paused,
            Duration::from_secs(2),
        )
        .await;
        assert!(
            paused_at.elapsed() < Duration::from_secs(2),
            "pause during allocation took too long"
        );
        assert_eq!(paused_snap.allocating_bytes, None);

        let len_paused = std::fs::metadata(&part_path).unwrap().len();
        assert!(len_paused >= 2 * 1024 * 1024);
        assert!(len_paused < payload.len() as u64);
        // Allocation must actually stop while paused.
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(std::fs::metadata(&part_path).unwrap().len(), len_paused);

        mgr.resume(&id).await.unwrap();
        let done = wait_snapshot_status(
            &mgr,
            &id,
            DownloadStatus::Completed,
            Duration::from_secs(30),
        )
        .await;
        assert_eq!(done.allocating_bytes, None);
        assert_eq!(done.downloaded_bytes, payload.len() as u64);
        assert_eq!(
            compute_file_sha256(&dir.join("downloads").join("n.bin")).unwrap(),
            expected_sha
        );

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
        srv.abort();
    }

    #[tokio::test]
    async fn non_sparse_allocation_cancel_removes_part_file() {
        use magicdown_testserver::{TestServerConfig, start_http_test_server};

        let payload: Arc<Vec<u8>> = Arc::new(vec![7u8; 6 * 1024 * 1024]);
        let (addr, _stats, srv) = start_http_test_server(TestServerConfig {
            payload,
            supports_range: true,
            ..Default::default()
        })
        .await;
        let dir = std::env::temp_dir().join(format!(
            "magicdown-alloc-cancel-{}",
            Uuid::now_v7()
        ));
        let mgr = setup_nonsparse_manager(&dir).await;
        mgr.allocation_step_delay_ms
            .store(50, Ordering::Relaxed);

        let id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://{addr}/file.bin"),
                    filename_hint: Some("c.bin".into()),
                    connections: Some(2),
                    start_immediately: true,
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let part_path = magicpart_path(&dir.join("downloads"), &id);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let snap = mgr.get_snapshot().await;
            let d = snap.downloads.iter().find(|d| d.id == id).unwrap();
            if d.allocating_bytes.is_some_and(|b| b >= 1024 * 1024) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "allocation did not start"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        mgr.cancel(&id).await.unwrap();
        wait_snapshot_status(&mgr, &id, DownloadStatus::Cancelled, Duration::from_secs(2))
            .await;
        // The delete-pending handle closes when allocation notices the cancel.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while part_path.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "cancelled allocation left part file behind"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
        srv.abort();
    }

    #[tokio::test]
    async fn tail_racer_never_opens_extra_connection_when_user_connections_is_one() {
        use magicdown_testserver::{TestServerConfig, start_http_test_server};

        // 512 KiB at 100 ms per 64 KiB chunk keeps the single primary GET alive for ~800 ms,
        // well past TAIL_RACE_GRACE (400 ms). With connections=1 the racer must never open a
        // second connection even though the tail is small and the primary is slow.
        let total = 512 * 1024u64;
        let payload: Arc<Vec<u8>> = Arc::new(
            (0..total as u32)
                .map(|i| (i.wrapping_mul(131) ^ (i >> 7)) as u8)
                .collect(),
        );
        let expected_sha = {
            let mut h = Sha256::new();
            h.update(payload.as_slice());
            hex::encode(h.finalize())
        };
        let (addr, stats, srv) = start_http_test_server(TestServerConfig {
            payload: Arc::clone(&payload),
            supports_range: true,
            slow_first_connection_delay_ms: 100,
            ..Default::default()
        })
        .await;

        let dir = std::env::temp_dir().join(format!("magicdown-tailrace-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = DownloadManager::new(dir.join("test.db"), None).await.unwrap();
        let mut settings = AppSettings::default();
        settings.default_download_dir = dir.join("downloads");
        settings.allow_local_network_downloads = true;
        settings.default_connections = 1;
        mgr.update_settings(settings).await.unwrap();

        let id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://{addr}/file.bin"),
                    filename_hint: Some("tail.bin".into()),
                    connections: Some(1),
                    start_immediately: true,
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let done = wait_snapshot_status(
            &mgr,
            &id,
            DownloadStatus::Completed,
            Duration::from_secs(15),
        )
        .await;

        assert_eq!(
            stats.get_requests.load(Ordering::SeqCst),
            1,
            "connections=1 downloads must not open a speculative tail racer GET"
        );
        assert_eq!(done.downloaded_bytes, total);
        assert_eq!(done.allocating_bytes, None);
        assert_eq!(done.segments.len(), 1);
        let seg = &done.segments[0];
        assert_eq!((seg.start, seg.end), (0, total - 1));
        assert_eq!(seg.downloaded, total);
        assert_eq!(seg.state, SegmentState::Done);
        assert_eq!(
            compute_file_sha256(&dir.join("downloads").join("tail.bin")).unwrap(),
            expected_sha
        );

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&dir);
        srv.abort();
    }

    fn category_rule(
        id: &str,
        category: DownloadCategory,
        field: magicdown_protocol::CategoryPatternField,
        pattern: &str,
        folder: Option<PathBuf>,
    ) -> CategoryRule {
        CategoryRule {
            id: id.into(),
            name: id.into(),
            patterns: vec![magicdown_protocol::CategoryPattern {
                field,
                pattern: pattern.into(),
            }],
            match_all: false,
            category,
            folder,
            enabled: true,
        }
    }

    #[tokio::test]
    async fn add_download_rule_folder_precedence_and_changed_category_discards_rule_folder() {
        let base = std::env::temp_dir().join(format!("magicdown-mgr-rules-{}", Uuid::now_v7()));
        let root = base.join("root");
        let rule_folder = base.join("RuleVideos");
        let remembered_docs = base.join("RememberedDocs");
        let explicit_dir = base.join("Explicit");
        std::fs::create_dir_all(&rule_folder).unwrap();
        std::fs::create_dir_all(&remembered_docs).unwrap();
        let mgr = DownloadManager::new(base.join("test.db"), None).await.unwrap();
        let mut settings = AppSettings::default();
        settings.default_download_dir = root.clone();
        settings.allow_local_network_downloads = true;
        settings
            .category_rules
            .push(category_rule(
                "media",
                DownloadCategory::Videos,
                magicdown_protocol::CategoryPatternField::Url,
                "*127.0.0.1*/media/*",
                Some(rule_folder.clone()),
            ));
        settings.category_dirs.insert(
            DownloadCategory::Documents.as_str().into(),
            remembered_docs.clone(),
        );
        mgr.update_settings(settings).await.unwrap();

        let media_url = "http://127.0.0.1:9/media/clip.bin";
        let rule_dir = std::fs::canonicalize(&rule_folder).unwrap();
        let docs_dir = std::fs::canonicalize(&remembered_docs).unwrap();

        // No request category/folder: the matching rule controls both.
        let id = mgr
            .add_download(test_add_request(media_url, "clip.bin"), false)
            .await
            .unwrap();
        let snap = mgr.get_snapshot().await;
        let dl = snap.downloads.iter().find(|d| d.id == id).unwrap();
        assert_eq!(dl.category, DownloadCategory::Videos);
        assert_eq!(dl.save_dir, rule_dir);

        // Explicit folder wins over the rule folder.
        let id = mgr
            .add_download(
                AddDownloadRequest {
                    save_dir: Some(explicit_dir.clone()),
                    ..test_add_request(media_url, "clip.bin")
                },
                false,
            )
            .await
            .unwrap();
        let snap = mgr.get_snapshot().await;
        let dl = snap.downloads.iter().find(|d| d.id == id).unwrap();
        assert_eq!(
            dl.save_dir,
            std::fs::canonicalize(&explicit_dir).unwrap(),
            "request save_dir must outrank a rule folder"
        );

        // Changing category discards the old rule's folder and uses the remembered category dir.
        let id = mgr
            .add_download(
                AddDownloadRequest {
                    category: Some(DownloadCategory::Documents),
                    ..test_add_request(media_url, "clip.bin")
                },
                false,
            )
            .await
            .unwrap();
        let snap = mgr.get_snapshot().await;
        let dl = snap.downloads.iter().find(|d| d.id == id).unwrap();
        assert_eq!(dl.category, DownloadCategory::Documents);
        assert_eq!(
            dl.save_dir, docs_dir,
            "changing category must discard the rule folder that belonged to Videos"
        );

        // Remembered category folders apply to batch adds without an explicit folder.
        let (ids, failed) = mgr
            .add_batch_downloads(
                BatchAddRequest {
                    urls: vec!["http://127.0.0.1:9/docs/readme.pdf".into()],
                    save_dir: None,
                    category: None,
                    connections: None,
                    start_immediately: false,
                    queue_id: None,
                },
                false,
            )
            .await;
        assert!(failed.is_empty(), "batch add failed: {failed:?}");
        let snap = mgr.get_snapshot().await;
        let dl = snap
            .downloads
            .iter()
            .find(|d| d.id == ids[0])
            .unwrap();
        assert_eq!(dl.category, DownloadCategory::Documents);
        assert_eq!(dl.save_dir, docs_dir);

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn add_download_reevaluates_extension_rule_after_probe_and_respects_pins() {
        use magicdown_testserver::{TestServerConfig, start_http_test_server};

        let base = std::env::temp_dir().join(format!("magicdown-mgr-reeval-{}", Uuid::now_v7()));
        let root = base.join("root");
        let rule_docs = base.join("RuleDocs");
        let explicit_dir = base.join("Explicit");
        std::fs::create_dir_all(&rule_docs).unwrap();
        let (addr, _stats, srv) = start_http_test_server(TestServerConfig {
            payload: Arc::new(vec![42u8; 32]),
            supports_range: true,
            content_disposition: Some("attachment; filename=\"report.pdf\"".into()),
            ..Default::default()
        })
        .await;
        let mgr = DownloadManager::new(base.join("test.db"), None).await.unwrap();
        let mut settings = AppSettings::default();
        settings.default_download_dir = root.clone();
        settings.allow_local_network_downloads = true;
        settings.default_connections = 1;
        settings
            .category_rules
            .push(category_rule(
                "pdf-by-extension",
                DownloadCategory::Documents,
                magicdown_protocol::CategoryPatternField::Extension,
                "pdf",
                Some(rule_docs.clone()),
            ));
        mgr.update_settings(settings).await.unwrap();
        let rule_dir = std::fs::canonicalize(&rule_docs).unwrap();

        // URL has no `.pdf`; the probe's Content-Disposition filename triggers the rule.
        let id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://{addr}/file.bin"),
                    filename_hint: None,
                    start_immediately: true,
                    connections: Some(1),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let done = wait_snapshot_status(
            &mgr,
            &id,
            DownloadStatus::Completed,
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(done.filename, "report.pdf");
        assert_eq!(done.category, DownloadCategory::Documents);
        assert_eq!(done.save_dir, rule_dir);
        assert!(rule_dir.join("report.pdf").exists());

        // Probe-time rule still selects the category, but an explicit save folder wins.
        let id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://{addr}/file.bin"),
                    filename_hint: None,
                    save_dir: Some(explicit_dir.clone()),
                    start_immediately: true,
                    connections: Some(1),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let done = wait_snapshot_status(
            &mgr,
            &id,
            DownloadStatus::Completed,
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(done.category, DownloadCategory::Documents);
        assert_eq!(
            done.save_dir,
            std::fs::canonicalize(&explicit_dir).unwrap()
        );
        assert!(done.save_dir.join("report.pdf").exists());

        // An explicitly chosen category is pinned and is not overridden by the probed rule.
        let id = mgr
            .add_download(
                AddDownloadRequest {
                    url: format!("http://{addr}/file.bin"),
                    filename_hint: None,
                    category: Some(DownloadCategory::Videos),
                    start_immediately: true,
                    connections: Some(1),
                    ..Default::default()
                },
                false,
            )
            .await
            .unwrap();
        let done = wait_snapshot_status(
            &mgr,
            &id,
            DownloadStatus::Completed,
            Duration::from_secs(10),
        )
        .await;
        assert_eq!(done.category, DownloadCategory::Videos);
        assert_eq!(done.save_dir, std::fs::canonicalize(&root).unwrap());

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
        srv.abort();
    }

    #[tokio::test]
    async fn untrusted_add_contains_rule_folder_outside_root_while_trusted_allows_it() {
        let base = std::env::temp_dir().join(format!("magicdown-mgr-c-{}", Uuid::now_v7()));
        let root = base.join("root");
        let outside = base.join("outside");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let mgr = DownloadManager::new(base.join("test.db"), None).await.unwrap();
        let mut settings = AppSettings::default();
        settings.default_download_dir = root.clone();
        settings.allow_local_network_downloads = true;
        settings
            .category_rules
            .push(category_rule(
                "media",
                DownloadCategory::Videos,
                magicdown_protocol::CategoryPatternField::Url,
                "*127.0.0.1*/media/*",
                Some(outside.clone()),
            ));
        mgr.update_settings(settings).await.unwrap();
        let media_url = "http://127.0.0.1:9/media/clip.bin";

        let id = mgr
            .add_download(test_add_request(media_url, "clip.bin"), true)
            .await
            .unwrap();
        let snap = mgr.get_snapshot().await;
        let dl = snap.downloads.iter().find(|d| d.id == id).unwrap();
        assert_eq!(
            dl.save_dir,
            std::fs::canonicalize(&root).unwrap(),
            "untrusted rule folder outside root must fall back to the root"
        );

        let id = mgr
            .add_download(test_add_request(media_url, "clip.bin"), false)
            .await
            .unwrap();
        let snap = mgr.get_snapshot().await;
        let dl = snap.downloads.iter().find(|d| d.id == id).unwrap();
        assert_eq!(
            dl.save_dir,
            std::fs::canonicalize(&outside).unwrap(),
            "trusted CLI/desktop add may use a configured rule folder outside root"
        );

        mgr.shutdown().await;
        let _ = std::fs::remove_dir_all(&base);
    }
}

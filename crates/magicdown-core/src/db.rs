use crate::probe::AuthContext;
use magicdown_protocol::{
    AppSettings, DownloadCategory, DownloadDetails, DownloadQueue, DownloadSnapshot,
    DownloadStatus, DownloadTaskKind, PostQueueAction, RetryLogEntry, ScheduleRule,
    SegmentProgress, SegmentState, redact_headers,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

#[derive(Debug, Error)]
pub enum DbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("dpapi error: {0}")]
    Dpapi(String),
    #[error("db actor closed")]
    ActorClosed,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAuthPayload {
    headers: BTreeMap<String, String>,
    cookies: Option<String>,
    referrer: Option<String>,
    user_agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiteCredential {
    pub username: String,
    pub password: String,
}

/// Lifetime of a learned connection cap. A stale row is advisory only: the next
/// download re-validates the host instead of staying clamped forever.
pub const HOST_CAPABILITY_TTL_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct HostCapability {
    pub host: String,
    pub max_connections: u8,
    pub supports_range: Option<bool>,
    pub client_profile: Option<String>,
    pub updated_at_ms: i64,
}

impl HostCapability {
    /// True while the learned cap is still trusted; false once it expired.
    pub fn is_fresh(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.updated_at_ms) < HOST_CAPABILITY_TTL_MS
    }
}

/// Full internal download record stored in SQLite.
#[derive(Debug, Clone)]
pub struct DownloadRecord {
    pub snapshot: DownloadSnapshot,
    pub final_url: String,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub metadata_json: Option<String>,
    pub retry_log: Vec<RetryLogEntry>,
    pub redacted_headers: BTreeMap<String, String>,
    /// Rule re-evaluation state for probe-time filename/category matching (internal, persisted).
    pub rule_eval: Option<crate::category::RuleReEvalState>,
}

impl DownloadRecord {
    pub fn into_details(self) -> DownloadDetails {
        DownloadDetails {
            snapshot: self.snapshot,
            redacted_headers: self.redacted_headers,
            user_agent: None,
            referrer: None,
            has_cookies: false,
            retry_log: self.retry_log,
            etag: self.etag,
            last_modified: self.last_modified,
            content_type: self.content_type,
            metadata_json: self.metadata_json,
        }
    }
}

enum DbCmd {
    InsertDownload {
        record: Box<DownloadRecord>,
        auth: Option<AuthContext>,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    UpdateDownloadMeta {
        id: String,
        final_url: String,
        filename: String,
        total_bytes: Option<u64>,
        supports_range: bool,
        connections: u8,
        connections_effective: u8,
        connections_clamped_by_host_cap: bool,
        etag: Option<String>,
        last_modified: Option<String>,
        content_type: Option<String>,
        segments: Vec<SegmentProgress>,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    UpdateRequest {
        id: String,
        url: String,
        final_url: String,
        auth: Option<Box<AuthContext>>,
        redacted_headers: BTreeMap<String, String>,
        client_profile: Option<String>,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    SetDownloadProfile {
        id: String,
        client_profile: String,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    UpdateDownloadDestination {
        id: String,
        save_dir: String,
        category: DownloadCategory,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    ResetProgress {
        id: String,
        segments: Vec<SegmentProgress>,
        total_bytes: Option<u64>,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    UpdateStatus {
        id: String,
        status: DownloadStatus,
        error: Option<String>,
        filename: Option<String>,
        updated_at_ms: i64,
        purge_auth: bool,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    FlushProgress {
        updates: Vec<ProgressFlushItem>,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    StealSegment {
        download_id: String,
        donor_index: u8,
        donor_new_end: u64,
        new_segment: SegmentProgress,
        connections: u8,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    SetActualSha256 {
        id: String,
        actual_sha256: String,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    UpsertHostCapability {
        host: String,
        max_connections: u8,
        supports_range: Option<bool>,
        client_profile: Option<String>,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadHostCapability {
        host: String,
        reply: oneshot::Sender<Result<Option<HostCapability>, DbError>>,
    },
    SaveSiteCredential {
        host: String,
        cred: SiteCredential,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadSiteCredential {
        host: String,
        reply: oneshot::Sender<Result<Option<SiteCredential>, DbError>>,
    },
    AppendRetryLog {
        id: String,
        entry: RetryLogEntry,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadAllDownloads {
        reply: oneshot::Sender<Result<Vec<DownloadRecord>, DbError>>,
    },
    LoadDownload {
        id: String,
        reply: oneshot::Sender<Result<Option<DownloadRecord>, DbError>>,
    },
    LoadAuth {
        id: String,
        reply: oneshot::Sender<Result<Option<AuthContext>, DbError>>,
    },
    DeleteDownload {
        id: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadSettings {
        reply: oneshot::Sender<Result<AppSettings, DbError>>,
    },
    SaveSettings {
        settings: AppSettings,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadQueues {
        reply: oneshot::Sender<Result<Vec<DownloadQueue>, DbError>>,
    },
    UpsertQueue {
        queue: DownloadQueue,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    DeleteQueue {
        id: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadSchedules {
        reply: oneshot::Sender<Result<Vec<ScheduleRule>, DbError>>,
    },
    UpsertSchedule {
        schedule: ScheduleRule,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    DeleteSchedule {
        id: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    Aria2GetOrAssignGid {
        download_id: String,
        candidate: String,
        updated_at_ms: i64,
        reply: oneshot::Sender<Result<Option<String>, DbError>>,
    },
    Aria2LookupGid {
        gid: String,
        reply: oneshot::Sender<Result<Option<String>, DbError>>,
    },
    Aria2GidFor {
        download_id: String,
        reply: oneshot::Sender<Result<Option<String>, DbError>>,
    },
    Aria2DeleteGid {
        gid: String,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    LoadSecret {
        key: String,
        reply: oneshot::Sender<Result<Option<String>, DbError>>,
    },
    SaveSecret {
        key: String,
        value: Option<String>,
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    ShrinkMemory {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
    CheckpointAndClose {
        reply: oneshot::Sender<Result<(), DbError>>,
    },
}

#[derive(Debug, Clone)]
pub struct ProgressFlushItem {
    pub id: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub updated_at_ms: i64,
    pub segments: Vec<SegmentProgress>,
    /// Periodic progress flushes must never overwrite rows that already transitioned out of `Downloading`.
    pub only_if_downloading: bool,
}

/// Handle to the dedicated SQLite WAL actor thread.
#[derive(Clone)]
pub struct DbActor {
    tx: mpsc::UnboundedSender<DbCmd>,
}

impl DbActor {
    /// Opens (or creates) the SQLite database in a dedicated OS thread with WAL enabled.
    pub fn open(db_path: PathBuf) -> Result<Self, DbError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let (tx, mut rx) = mpsc::unbounded_channel::<DbCmd>();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<(), DbError>>();

        std::thread::Builder::new()
            .name("magicdown-db-actor".into())
            .spawn(move || {
                let conn = match open_and_migrate(&db_path) {
                    Ok(c) => {
                        let _ = init_tx.send(Ok(()));
                        c
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        DbCmd::InsertDownload {
                            record,
                            auth,
                            reply,
                        } => {
                            let _ = reply.send(db_insert_download(&conn, &record, auth.as_ref()));
                        }
                        DbCmd::UpdateDownloadMeta {
                            id,
                            final_url,
                            filename,
                            total_bytes,
                            supports_range,
                            connections,
                            connections_effective,
                            connections_clamped_by_host_cap,
                            etag,
                            last_modified,
                            content_type,
                            segments,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_update_meta(
                                &conn,
                                &id,
                                &final_url,
                                &filename,
                                total_bytes,
                                supports_range,
                                connections,
                                connections_effective,
                                connections_clamped_by_host_cap,
                                etag.as_deref(),
                                last_modified.as_deref(),
                                content_type.as_deref(),
                                &segments,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::UpdateRequest {
                            id,
                            url,
                            final_url,
                            auth,
                            redacted_headers,
                            client_profile,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_update_request(
                                &conn,
                                &id,
                                &url,
                                &final_url,
                                auth.as_deref(),
                                &redacted_headers,
                                client_profile.as_deref(),
                                updated_at_ms,
                            ));
                        }
                        DbCmd::SetDownloadProfile {
                            id,
                            client_profile,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_set_download_profile(
                                &conn,
                                &id,
                                &client_profile,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::UpdateDownloadDestination {
                            id,
                            save_dir,
                            category,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_update_destination(
                                &conn,
                                &id,
                                &save_dir,
                                category,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::ResetProgress {
                            id,
                            segments,
                            total_bytes,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_reset_progress(
                                &conn,
                                &id,
                                &segments,
                                total_bytes,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::UpdateStatus {
                            id,
                            status,
                            error,
                            filename,
                            updated_at_ms,
                            purge_auth,
                            reply,
                        } => {
                            let _ = reply.send(db_update_status(
                                &conn,
                                &id,
                                status,
                                error.as_deref(),
                                filename.as_deref(),
                                updated_at_ms,
                                purge_auth,
                            ));
                        }
                        DbCmd::FlushProgress { updates, reply } => {
                            let _ = reply.send(db_flush_progress(&conn, &updates));
                        }
                        DbCmd::StealSegment {
                            download_id,
                            donor_index,
                            donor_new_end,
                            new_segment,
                            connections,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_steal_segment(
                                &conn,
                                &download_id,
                                donor_index,
                                donor_new_end,
                                &new_segment,
                                connections,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::SetActualSha256 {
                            id,
                            actual_sha256,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_set_actual_sha256(
                                &conn,
                                &id,
                                &actual_sha256,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::UpsertHostCapability {
                            host,
                            max_connections,
                            supports_range,
                            client_profile,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_upsert_host_capability(
                                &conn,
                                &host,
                                max_connections,
                                supports_range,
                                client_profile.as_deref(),
                                updated_at_ms,
                            ));
                        }
                        DbCmd::LoadHostCapability { host, reply } => {
                            let _ = reply.send(db_load_host_capability(&conn, &host));
                        }
                        DbCmd::SaveSiteCredential {
                            host,
                            cred,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_save_site_credential(
                                &conn,
                                &host,
                                &cred,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::LoadSiteCredential { host, reply } => {
                            let _ = reply.send(db_load_site_credential(&conn, &host));
                        }
                        DbCmd::AppendRetryLog { id, entry, reply } => {
                            let _ = reply.send(db_append_retry_log(&conn, &id, entry));
                        }
                        DbCmd::LoadAllDownloads { reply } => {
                            let _ = reply.send(db_load_all(&conn));
                        }
                        DbCmd::LoadDownload { id, reply } => {
                            let _ = reply.send(db_load_one(&conn, &id));
                        }
                        DbCmd::LoadAuth { id, reply } => {
                            let _ = reply.send(db_load_auth(&conn, &id));
                        }
                        DbCmd::DeleteDownload { id, reply } => {
                            let _ = reply.send(db_delete(&conn, &id));
                        }
                        DbCmd::LoadSettings { reply } => {
                            let _ = reply.send(db_load_settings(&conn));
                        }
                        DbCmd::SaveSettings { settings, reply } => {
                            let _ = reply.send(db_save_settings(&conn, &settings));
                        }
                        DbCmd::LoadQueues { reply } => {
                            let _ = reply.send(db_load_queues(&conn));
                        }
                        DbCmd::UpsertQueue { queue, reply } => {
                            let _ = reply.send(db_upsert_queue(&conn, &queue));
                        }
                        DbCmd::DeleteQueue { id, reply } => {
                            let _ = reply.send(db_delete_queue(&conn, &id));
                        }
                        DbCmd::LoadSchedules { reply } => {
                            let _ = reply.send(db_load_schedules(&conn));
                        }
                        DbCmd::UpsertSchedule { schedule, reply } => {
                            let _ = reply.send(db_upsert_schedule(&conn, &schedule));
                        }
                        DbCmd::DeleteSchedule { id, reply } => {
                            let _ = reply.send(db_delete_schedule(&conn, &id));
                        }
                        DbCmd::Aria2GetOrAssignGid {
                            download_id,
                            candidate,
                            updated_at_ms,
                            reply,
                        } => {
                            let _ = reply.send(db_aria2_get_or_assign_gid(
                                &conn,
                                &download_id,
                                &candidate,
                                updated_at_ms,
                            ));
                        }
                        DbCmd::Aria2LookupGid { gid, reply } => {
                            let _ = reply.send(db_aria2_lookup_gid(&conn, &gid));
                        }
                        DbCmd::Aria2GidFor {
                            download_id,
                            reply,
                        } => {
                            let _ = reply.send(db_aria2_gid_for(&conn, &download_id));
                        }
                        DbCmd::Aria2DeleteGid { gid, reply } => {
                            let _ = reply.send(db_aria2_delete_gid(&conn, &gid));
                        }
                        DbCmd::LoadSecret { key, reply } => {
                            let _ = reply.send(db_load_secret(&conn, &key));
                        }
                        DbCmd::SaveSecret { key, value, reply } => {
                            let _ = reply.send(db_save_secret(&conn, &key, value.as_deref()));
                        }
                        DbCmd::ShrinkMemory { reply } => {
                            let res = conn
                                .execute_batch("PRAGMA shrink_memory;")
                                .map_err(DbError::from);
                            let _ = reply.send(res);
                        }
                        DbCmd::CheckpointAndClose { reply } => {
                            let res = conn
                                .execute_batch(
                                    "PRAGMA wal_checkpoint(TRUNCATE); PRAGMA shrink_memory;",
                                )
                                .map_err(DbError::from);
                            let _ = reply.send(res);
                            break;
                        }
                    }
                }
            })?;

        init_rx.recv().map_err(|_| DbError::ActorClosed)??;
        Ok(Self { tx })
    }

    pub async fn insert_download(
        &self,
        record: DownloadRecord,
        auth: Option<AuthContext>,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::InsertDownload {
                record: Box::new(record),
                auth,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn update_download_meta(
        &self,
        id: String,
        final_url: String,
        filename: String,
        total_bytes: Option<u64>,
        supports_range: bool,
        connections: u8,
        connections_effective: u8,
        connections_clamped_by_host_cap: bool,
        etag: Option<String>,
        last_modified: Option<String>,
        content_type: Option<String>,
        segments: Vec<SegmentProgress>,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateDownloadMeta {
                id,
                final_url,
                filename,
                total_bytes,
                supports_range,
                connections,
                connections_effective,
                connections_clamped_by_host_cap,
                etag,
                last_modified,
                content_type,
                segments,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// Persists edited URL/header metadata (auth is re-encrypted with DPAPI when provided).
    pub async fn update_request(
        &self,
        id: String,
        url: String,
        final_url: String,
        auth: Option<AuthContext>,
        redacted_headers: BTreeMap<String, String>,
        client_profile: Option<String>,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateRequest {
                id,
                url,
                final_url,
                auth: auth.map(Box::new),
                redacted_headers,
                client_profile,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// Persists destination changes resolved after the probe (category/filename rules).
    pub async fn update_download_destination(
        &self,
        id: String,
        save_dir: String,
        category: DownloadCategory,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateDownloadDestination {
                id,
                save_dir,
                category,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// Persists the resolved fingerprint profile after a successful retry.
    pub async fn set_download_profile(
        &self,
        id: String,
        client_profile: String,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetDownloadProfile {
                id,
                client_profile,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// Zeroes progress, replaces the segment plan, and updates the total size atomically.
    pub async fn reset_progress(
        &self,
        id: String,
        segments: Vec<SegmentProgress>,
        total_bytes: Option<u64>,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ResetProgress {
                id,
                segments,
                total_bytes,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn update_status(
        &self,
        id: String,
        status: DownloadStatus,
        error: Option<String>,
        filename: Option<String>,
        updated_at_ms: i64,
        purge_auth: bool,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpdateStatus {
                id,
                status,
                error,
                filename,
                updated_at_ms,
                purge_auth,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn flush_progress(&self, updates: Vec<ProgressFlushItem>) -> Result<(), DbError> {
        if updates.is_empty() {
            return Ok(());
        }
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::FlushProgress { updates, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn steal_segment(
        &self,
        download_id: String,
        donor_index: u8,
        donor_new_end: u64,
        new_segment: SegmentProgress,
        connections: u8,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::StealSegment {
                download_id,
                donor_index,
                donor_new_end,
                new_segment,
                connections,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn set_actual_sha256(
        &self,
        id: String,
        actual_sha256: String,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SetActualSha256 {
                id,
                actual_sha256,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn upsert_host_capability(
        &self,
        host: String,
        max_connections: u8,
        supports_range: Option<bool>,
        client_profile: Option<String>,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertHostCapability {
                host,
                max_connections,
                supports_range,
                client_profile,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_host_capability(
        &self,
        host: String,
    ) -> Result<Option<HostCapability>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadHostCapability { host, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn save_site_credential(
        &self,
        host: String,
        cred: SiteCredential,
        updated_at_ms: i64,
    ) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SaveSiteCredential {
                host,
                cred,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_site_credential(
        &self,
        host: String,
    ) -> Result<Option<SiteCredential>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadSiteCredential { host, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn append_retry_log(&self, id: String, entry: RetryLogEntry) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::AppendRetryLog { id, entry, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_all_downloads(&self) -> Result<Vec<DownloadRecord>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadAllDownloads { reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_download(&self, id: String) -> Result<Option<DownloadRecord>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadDownload { id, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_auth(&self, id: String) -> Result<Option<AuthContext>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadAuth { id, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn delete_download(&self, id: String) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteDownload { id, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_settings(&self) -> Result<AppSettings, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadSettings { reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn save_settings(&self, settings: AppSettings) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SaveSettings { settings, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_queues(&self) -> Result<Vec<DownloadQueue>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadQueues { reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn upsert_queue(&self, queue: DownloadQueue) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertQueue { queue, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn delete_queue(&self, id: String) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteQueue { id, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn load_schedules(&self) -> Result<Vec<ScheduleRule>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadSchedules { reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn upsert_schedule(&self, schedule: ScheduleRule) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::UpsertSchedule { schedule, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn delete_schedule(&self, id: String) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::DeleteSchedule { id, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// Returns the stable aria2 GID for `download_id`, assigning `candidate` when none exists.
    /// Returns `Ok(None)` when `candidate` collides with another download's GID (caller retries).
    pub async fn aria2_get_or_assign_gid(
        &self,
        download_id: String,
        candidate: String,
        updated_at_ms: i64,
    ) -> Result<Option<String>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Aria2GetOrAssignGid {
                download_id,
                candidate,
                updated_at_ms,
                reply,
            })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn aria2_lookup_gid(&self, gid: String) -> Result<Option<String>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Aria2LookupGid { gid, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn aria2_gid_for(&self, download_id: String) -> Result<Option<String>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Aria2GidFor { download_id, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn aria2_delete_gid(&self, gid: String) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::Aria2DeleteGid { gid, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// Loads and DPAPI-decrypts a named secret from the settings table.
    pub async fn load_secret(&self, key: String) -> Result<Option<String>, DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::LoadSecret { key, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    /// DPAPI-encrypts and stores a named secret; `None` deletes it.
    pub async fn save_secret(&self, key: String, value: Option<String>) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::SaveSecret { key, value, reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn shrink_memory(&self) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::ShrinkMemory { reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }

    pub async fn checkpoint_and_close(&self) -> Result<(), DbError> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(DbCmd::CheckpointAndClose { reply })
            .map_err(|_| DbError::ActorClosed)?;
        rx.await.map_err(|_| DbError::ActorClosed)?
    }
}

/// Default database path `%LOCALAPPDATA%\MagicDown\magicdown.db`.
pub fn default_db_path() -> PathBuf {
    default_app_data_dir().join("magicdown.db")
}

/// Default app data directory `%LOCALAPPDATA%\MagicDown`.
pub fn default_app_data_dir() -> PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(|p| PathBuf::from(p).join("MagicDown"))
        .unwrap_or_else(|| PathBuf::from(".magicdown"))
}

fn open_and_migrate(path: &Path) -> Result<Connection, DbError> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA busy_timeout = 5000;
        PRAGMA cache_size = -2000;
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS downloads (
            id TEXT PRIMARY KEY,
            url TEXT NOT NULL,
            final_url TEXT NOT NULL,
            filename TEXT NOT NULL,
            save_dir TEXT NOT NULL,
            category TEXT NOT NULL,
            task_kind_json TEXT NOT NULL,
            status TEXT NOT NULL,
            total_bytes INTEGER,
            downloaded_bytes INTEGER NOT NULL DEFAULT 0,
            supports_range INTEGER NOT NULL DEFAULT 0,
            connections INTEGER NOT NULL DEFAULT 1,
            etag TEXT,
            last_modified TEXT,
            content_type TEXT,
            error TEXT,
            metadata_json TEXT,
            retry_log_json TEXT NOT NULL DEFAULT '[]',
            redacted_headers_json TEXT NOT NULL DEFAULT '{}',
            auth_blob BLOB,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS segments (
            download_id TEXT NOT NULL,
            seg_index INTEGER NOT NULL,
            start_byte INTEGER NOT NULL,
            end_byte INTEGER NOT NULL,
            downloaded_bytes INTEGER NOT NULL DEFAULT 0,
            state TEXT NOT NULL,
            PRIMARY KEY (download_id, seg_index),
            FOREIGN KEY (download_id) REFERENCES downloads(id) ON DELETE CASCADE
        );

        CREATE TABLE IF NOT EXISTS settings (
            key TEXT PRIMARY KEY,
            value_json TEXT NOT NULL
        );
        ",
    )?;

    migrate_schema(&conn)?;
    Ok(conn)
}

fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool, DbError> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for col in rows {
        if col? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

fn migrate_schema(conn: &Connection) -> Result<(), DbError> {
    let user_version: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
    if user_version < 1 {
        let tx = conn.unchecked_transaction()?;
        if !column_exists(&tx, "downloads", "expected_sha256")? {
            tx.execute("ALTER TABLE downloads ADD COLUMN expected_sha256 TEXT;", [])?;
        }
        if !column_exists(&tx, "downloads", "actual_sha256")? {
            tx.execute("ALTER TABLE downloads ADD COLUMN actual_sha256 TEXT;", [])?;
        }
        if !column_exists(&tx, "downloads", "queue_id")? {
            tx.execute(
                "ALTER TABLE downloads ADD COLUMN queue_id TEXT NOT NULL DEFAULT 'main';",
                [],
            )?;
        }
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS host_capabilities (
                host TEXT PRIMARY KEY,
                max_connections INTEGER NOT NULL,
                supports_range INTEGER,
                updated_at_ms INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS site_credentials (
                host TEXT PRIMARY KEY,
                auth_blob BLOB NOT NULL,
                updated_at_ms INTEGER NOT NULL
            );

            PRAGMA user_version = 1;
            ",
        )?;
        tx.commit()?;
    }
    if user_version < 2 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS queues (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                max_concurrent INTEGER NOT NULL,
                post_action TEXT NOT NULL DEFAULT 'none'
            );

            CREATE TABLE IF NOT EXISTS schedules (
                id TEXT PRIMARY KEY,
                queue_id TEXT NOT NULL,
                start_hhmm TEXT,
                stop_hhmm TEXT,
                days_mask INTEGER NOT NULL,
                enabled INTEGER NOT NULL
            );

            INSERT OR IGNORE INTO queues (id, name, max_concurrent, post_action)
            VALUES ('main', 'Main', 3, 'none');

            INSERT OR IGNORE INTO queues (id, name, max_concurrent, post_action)
            VALUES ('media', 'Media', 2, 'none');

            PRAGMA user_version = 2;
            ",
        )?;
        tx.commit()?;
    }
    if user_version < 3 {
        let tx = conn.unchecked_transaction()?;
        tx.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS aria2_gid (
                gid TEXT PRIMARY KEY,
                download_id TEXT NOT NULL UNIQUE,
                created_at_ms INTEGER NOT NULL
            );

            PRAGMA user_version = 3;
            ",
        )?;
        tx.commit()?;
    }
    if user_version < 4 {
        let tx = conn.unchecked_transaction()?;
        if !column_exists(&tx, "downloads", "request_headers_json")? {
            tx.execute(
                "ALTER TABLE downloads ADD COLUMN request_headers_json TEXT NOT NULL DEFAULT '{}';",
                [],
            )?;
        }
        tx.execute_batch("PRAGMA user_version = 4;")?;
        tx.commit()?;
    }
    if user_version < 5 {
        let tx = conn.unchecked_transaction()?;
        if !column_exists(&tx, "downloads", "client_profile")? {
            tx.execute("ALTER TABLE downloads ADD COLUMN client_profile TEXT;", [])?;
        }
        if !column_exists(&tx, "host_capabilities", "client_profile")? {
            tx.execute(
                "ALTER TABLE host_capabilities ADD COLUMN client_profile TEXT;",
                [],
            )?;
        }
        tx.execute_batch("PRAGMA user_version = 5;")?;
        tx.commit()?;
    }
    if user_version < 6 {
        let tx = conn.unchecked_transaction()?;
        if !column_exists(&tx, "downloads", "note")? {
            tx.execute("ALTER TABLE downloads ADD COLUMN note TEXT;", [])?;
        }
        tx.execute_batch("PRAGMA user_version = 6;")?;
        tx.commit()?;
    }
    if user_version < 7 {
        let tx = conn.unchecked_transaction()?;
        if !column_exists(&tx, "downloads", "connections_effective")? {
            tx.execute(
                "ALTER TABLE downloads ADD COLUMN connections_effective INTEGER NOT NULL DEFAULT 1;",
                [],
            )?;
        }
        if !column_exists(&tx, "downloads", "connections_clamped_by_host_cap")? {
            tx.execute(
                "ALTER TABLE downloads ADD COLUMN connections_clamped_by_host_cap INTEGER NOT NULL DEFAULT 0;",
                [],
            )?;
        }
        tx.execute_batch("PRAGMA user_version = 7;")?;
        tx.commit()?;
    }
    if user_version < 8 {
        let tx = conn.unchecked_transaction()?;
        if !column_exists(&tx, "downloads", "rule_eval_json")? {
            tx.execute(
                "ALTER TABLE downloads ADD COLUMN rule_eval_json TEXT;",
                [],
            )?;
        }
        tx.execute_batch("PRAGMA user_version = 8;")?;
        tx.commit()?;
    }
    Ok(())
}

fn db_insert_download(
    conn: &Connection,
    rec: &DownloadRecord,
    auth: Option<&AuthContext>,
) -> Result<(), DbError> {
    let auth_blob = match auth {
        Some(a) => {
            let payload = StoredAuthPayload {
                headers: a.headers.clone(),
                cookies: a.cookies.clone(),
                referrer: a.referrer.clone(),
                user_agent: a.user_agent.clone(),
            };
            let plain = serde_json::to_vec(&payload)?;
            Some(dpapi_encrypt(&plain)?)
        }
        None => None,
    };

    let redacted_map = match auth {
        Some(a) => {
            let mut m = a.headers.clone();
            if let Some(c) = &a.cookies {
                m.insert("Cookie".into(), c.clone());
            }
            if let Some(r) = &a.referrer {
                m.insert("Referer".into(), r.clone());
            }
            if let Some(ua) = &a.user_agent {
                m.insert("User-Agent".into(), ua.clone());
            }
            redact_headers(&m)
        }
        None => rec.redacted_headers.clone(),
    };

    let s = &rec.snapshot;
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO downloads (
            id, url, final_url, filename, save_dir, category, task_kind_json, status,
            total_bytes, downloaded_bytes, supports_range, connections,
            connections_effective, connections_clamped_by_host_cap,
            etag, last_modified, content_type, error, metadata_json,
            retry_log_json, redacted_headers_json, auth_blob,
            expected_sha256, actual_sha256, queue_id, created_at_ms, updated_at_ms,
            request_headers_json, client_profile, note, rule_eval_json
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31)",
        params![
            s.id,
            s.url,
            rec.final_url,
            s.filename,
            s.save_dir.to_string_lossy().to_string(),
            serde_json::to_string(&s.category)?,
            serde_json::to_string(&s.task_kind)?,
            serde_json::to_string(&s.status)?,
            s.total_bytes.map(|v| v as i64),
            s.downloaded_bytes as i64,
            s.supports_range as i64,
            s.connections as i64,
            s.connections_effective as i64,
            s.connections_clamped_by_host_cap as i64,
            rec.etag,
            rec.last_modified,
            rec.content_type,
            s.error,
            rec.metadata_json,
            serde_json::to_string(&rec.retry_log)?,
            serde_json::to_string(&redacted_map)?,
            auth_blob,
            s.expected_sha256,
            s.actual_sha256,
            s.queue_id,
            s.created_at_ms,
            s.updated_at_ms,
            serde_json::to_string(&redacted_map)?,
            s.client_profile,
            s.note,
            rec.rule_eval
                .map(|state| serde_json::to_string(&state))
                .transpose()?,
        ],
    )?;

    for seg in &s.segments {
        tx.execute(
            "INSERT INTO segments (download_id, seg_index, start_byte, end_byte, downloaded_bytes, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                s.id,
                seg.index as i64,
                seg.start as i64,
                seg.end as i64,
                seg.downloaded as i64,
                serde_json::to_string(&seg.state)?,
            ],
        )?;
    }

    tx.commit()?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn db_update_meta(
    conn: &Connection,
    id: &str,
    final_url: &str,
    filename: &str,
    total_bytes: Option<u64>,
    supports_range: bool,
    connections: u8,
    connections_effective: u8,
    connections_clamped_by_host_cap: bool,
    etag: Option<&str>,
    last_modified: Option<&str>,
    content_type: Option<&str>,
    segments: &[SegmentProgress],
    updated_at_ms: i64,
) -> Result<(), DbError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE downloads SET
            final_url = ?2, filename = ?3, total_bytes = ?4, supports_range = ?5,
            connections = ?6, connections_effective = ?7, connections_clamped_by_host_cap = ?8,
            etag = ?9, last_modified = ?10, content_type = ?11, updated_at_ms = ?12
         WHERE id = ?1",
        params![
            id,
            final_url,
            filename,
            total_bytes.map(|v| v as i64),
            supports_range as i64,
            connections as i64,
            connections_effective as i64,
            connections_clamped_by_host_cap as i64,
            etag,
            last_modified,
            content_type,
            updated_at_ms,
        ],
    )?;
    tx.execute("DELETE FROM segments WHERE download_id = ?1", params![id])?;
    for seg in segments {
        tx.execute(
            "INSERT INTO segments (download_id, seg_index, start_byte, end_byte, downloaded_bytes, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                seg.index as i64,
                seg.start as i64,
                seg.end as i64,
                seg.downloaded as i64,
                serde_json::to_string(&seg.state)?,
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn db_update_request(
    conn: &Connection,
    id: &str,
    url: &str,
    final_url: &str,
    auth: Option<&AuthContext>,
    redacted_headers: &BTreeMap<String, String>,
    client_profile: Option<&str>,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    let redacted_json = serde_json::to_string(redacted_headers)?;
    let auth_blob = match auth {
        Some(a) => {
            let payload = StoredAuthPayload {
                headers: a.headers.clone(),
                cookies: a.cookies.clone(),
                referrer: a.referrer.clone(),
                user_agent: a.user_agent.clone(),
            };
            Some(dpapi_encrypt(&serde_json::to_vec(&payload)?)?)
        }
        None => None,
    };
    conn.execute(
        "UPDATE downloads SET
            url = ?2, final_url = ?3,
            auth_blob = COALESCE(?4, auth_blob),
            redacted_headers_json = ?5, request_headers_json = ?5,
            client_profile = COALESCE(?6, client_profile),
            updated_at_ms = ?7
         WHERE id = ?1",
        params![id, url, final_url, auth_blob, redacted_json, client_profile, updated_at_ms],
    )?;
    Ok(())
}

fn db_set_download_profile(
    conn: &Connection,
    id: &str,
    client_profile: &str,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE downloads SET client_profile = ?2, updated_at_ms = ?3 WHERE id = ?1",
        params![id, client_profile, updated_at_ms],
    )?;
    Ok(())
}

fn db_update_destination(
    conn: &Connection,
    id: &str,
    save_dir: &str,
    category: DownloadCategory,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE downloads SET save_dir = ?2, category = ?3, updated_at_ms = ?4 WHERE id = ?1",
        params![id, save_dir, serde_json::to_string(&category)?, updated_at_ms],
    )?;
    Ok(())
}

fn db_reset_progress(
    conn: &Connection,
    id: &str,
    segments: &[SegmentProgress],
    total_bytes: Option<u64>,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE downloads SET downloaded_bytes = 0, total_bytes = ?2, updated_at_ms = ?3
         WHERE id = ?1",
        params![id, total_bytes.map(|v| v as i64), updated_at_ms],
    )?;
    tx.execute("DELETE FROM segments WHERE download_id = ?1", params![id])?;
    for seg in segments {
        tx.execute(
            "INSERT INTO segments (download_id, seg_index, start_byte, end_byte, downloaded_bytes, state)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                seg.index as i64,
                seg.start as i64,
                seg.end as i64,
                seg.downloaded as i64,
                serde_json::to_string(&seg.state)?,
            ],
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn db_update_status(
    conn: &Connection,
    id: &str,
    status: DownloadStatus,
    error: Option<&str>,
    filename: Option<&str>,
    updated_at_ms: i64,
    purge_auth: bool,
) -> Result<(), DbError> {
    let status_json = serde_json::to_string(&status)?;
    if purge_auth {
        conn.execute(
            "UPDATE downloads
             SET status = ?2, error = ?3, filename = COALESCE(?4, filename),
                 updated_at_ms = ?5, auth_blob = NULL
             WHERE id = ?1",
            params![id, status_json, error, filename, updated_at_ms],
        )?;
    } else {
        conn.execute(
            "UPDATE downloads
             SET status = ?2, error = ?3, filename = COALESCE(?4, filename),
                 updated_at_ms = ?5
             WHERE id = ?1",
            params![id, status_json, error, filename, updated_at_ms],
        )?;
    }
    Ok(())
}

fn db_flush_progress(conn: &Connection, updates: &[ProgressFlushItem]) -> Result<(), DbError> {
    let tx = conn.unchecked_transaction()?;
    for item in updates {
        let changed = if item.only_if_downloading {
            tx.execute(
                "UPDATE downloads
                 SET downloaded_bytes = ?2, total_bytes = COALESCE(?3, total_bytes), updated_at_ms = ?4
                 WHERE id = ?1 AND status = '\"downloading\"'",
                params![
                    item.id,
                    item.downloaded_bytes as i64,
                    item.total_bytes.map(|v| v as i64),
                    item.updated_at_ms
                ],
            )?
        } else {
            tx.execute(
                "UPDATE downloads
                 SET downloaded_bytes = ?2, total_bytes = COALESCE(?3, total_bytes), updated_at_ms = ?4
                 WHERE id = ?1",
                params![
                    item.id,
                    item.downloaded_bytes as i64,
                    item.total_bytes.map(|v| v as i64),
                    item.updated_at_ms
                ],
            )?
        };
        if item.only_if_downloading && changed == 0 {
            continue;
        }
        for seg in &item.segments {
            tx.execute(
                "INSERT INTO segments (download_id, seg_index, start_byte, end_byte, downloaded_bytes, state)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(download_id, seg_index) DO UPDATE SET
                   end_byte = excluded.end_byte,
                   downloaded_bytes = excluded.downloaded_bytes,
                   state = excluded.state",
                params![
                    item.id,
                    seg.index as i64,
                    seg.start as i64,
                    seg.end as i64,
                    seg.downloaded as i64,
                    serde_json::to_string(&seg.state)?,
                ],
            )?;
        }
    }
    tx.commit()?;
    Ok(())
}

fn db_append_retry_log(
    conn: &Connection,
    id: &str,
    entry: RetryLogEntry,
) -> Result<(), DbError> {
    let existing: Option<String> = conn
        .query_row(
            "SELECT retry_log_json FROM downloads WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    let mut entries: Vec<RetryLogEntry> = existing
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
        .unwrap_or_default();
    entries.push(entry);
    if entries.len() > 50 {
        let excess = entries.len() - 50;
        entries.drain(0..excess);
    }
    conn.execute(
        "UPDATE downloads SET retry_log_json = ?2 WHERE id = ?1",
        params![id, serde_json::to_string(&entries)?],
    )?;
    Ok(())
}

fn db_steal_segment(
    conn: &Connection,
    download_id: &str,
    donor_index: u8,
    donor_new_end: u64,
    new_segment: &SegmentProgress,
    _connections: u8,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE segments SET end_byte = ?3 WHERE download_id = ?1 AND seg_index = ?2",
        params![download_id, donor_index as i64, donor_new_end as i64],
    )?;
    tx.execute(
        "INSERT INTO segments (download_id, seg_index, start_byte, end_byte, downloaded_bytes, state)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(download_id, seg_index) DO UPDATE SET
           start_byte = excluded.start_byte,
           end_byte = excluded.end_byte,
           downloaded_bytes = excluded.downloaded_bytes,
           state = excluded.state",
        params![
            download_id,
            new_segment.index as i64,
            new_segment.start as i64,
            new_segment.end as i64,
            new_segment.downloaded as i64,
            serde_json::to_string(&new_segment.state)?,
        ],
    )?;
    tx.execute(
        "UPDATE downloads SET updated_at_ms = ?2 WHERE id = ?1",
        params![download_id, updated_at_ms],
    )?;
    tx.commit()?;
    Ok(())
}

fn db_set_actual_sha256(
    conn: &Connection,
    id: &str,
    actual_sha256: &str,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    conn.execute(
        "UPDATE downloads SET actual_sha256 = ?2, updated_at_ms = ?3 WHERE id = ?1",
        params![id, actual_sha256, updated_at_ms],
    )?;
    Ok(())
}

fn db_upsert_host_capability(
    conn: &Connection,
    host: &str,
    max_connections: u8,
    supports_range: Option<bool>,
    client_profile: Option<&str>,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    let host_key = host.to_ascii_lowercase();
    conn.execute(
        "INSERT INTO host_capabilities (host, max_connections, supports_range, client_profile, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(host) DO UPDATE SET
           max_connections = excluded.max_connections,
           supports_range = COALESCE(excluded.supports_range, host_capabilities.supports_range),
           client_profile = COALESCE(excluded.client_profile, host_capabilities.client_profile),
           updated_at_ms = excluded.updated_at_ms",
        params![
            host_key,
            max_connections.clamp(1, 32) as i64,
            supports_range.map(|b| b as i64),
            client_profile,
            updated_at_ms,
        ],
    )?;
    Ok(())
}

fn db_load_host_capability(
    conn: &Connection,
    host: &str,
) -> Result<Option<HostCapability>, DbError> {
    let host_key = host.to_ascii_lowercase();
    let row = conn
        .query_row(
            "SELECT host, max_connections, supports_range, client_profile, updated_at_ms
             FROM host_capabilities WHERE host = ?1",
            params![host_key],
            |r| {
                let max_c: i64 = r.get(1)?;
                let sr: Option<i64> = r.get(2)?;
                Ok(HostCapability {
                    host: r.get(0)?,
                    max_connections: max_c.clamp(1, 32) as u8,
                    supports_range: sr.map(|v| v != 0),
                    client_profile: r.get(3)?,
                    updated_at_ms: r.get(4)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn db_save_site_credential(
    conn: &Connection,
    host: &str,
    cred: &SiteCredential,
    updated_at_ms: i64,
) -> Result<(), DbError> {
    let host_key = host.to_ascii_lowercase();
    let plain = serde_json::to_vec(cred)?;
    let blob = dpapi_encrypt(&plain)?;
    conn.execute(
        "INSERT INTO site_credentials (host, auth_blob, updated_at_ms)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(host) DO UPDATE SET
           auth_blob = excluded.auth_blob,
           updated_at_ms = excluded.updated_at_ms",
        params![host_key, blob, updated_at_ms],
    )?;
    Ok(())
}

fn db_load_site_credential(
    conn: &Connection,
    host: &str,
) -> Result<Option<SiteCredential>, DbError> {
    let host_key = host.to_ascii_lowercase();
    let blob: Option<Vec<u8>> = conn
        .query_row(
            "SELECT auth_blob FROM site_credentials WHERE host = ?1",
            params![host_key],
            |r| r.get(0),
        )
        .optional()?;
    let Some(cipher) = blob else {
        return Ok(None);
    };
    let plain = dpapi_decrypt(&cipher)?;
    let cred: SiteCredential = serde_json::from_slice(&plain)?;
    Ok(Some(cred))
}

fn db_load_all(conn: &Connection) -> Result<Vec<DownloadRecord>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, url, final_url, filename, save_dir, category, task_kind_json, status,
                total_bytes, downloaded_bytes, supports_range, connections,
                etag, last_modified, content_type, error, metadata_json,
                retry_log_json, redacted_headers_json, expected_sha256, actual_sha256,
                 queue_id, created_at_ms, updated_at_ms, request_headers_json, client_profile, note,
                connections_effective, connections_clamped_by_host_cap, rule_eval_json
         FROM downloads ORDER BY created_at_ms DESC",
    )?;
    let rows = stmt.query_map([], map_download_row)?;
    let mut out = Vec::new();
    for row in rows {
        let mut rec = row?;
        rec.snapshot.segments = load_segments(conn, &rec.snapshot.id)?;
        out.push(rec);
    }
    Ok(out)
}

fn db_load_one(conn: &Connection, id: &str) -> Result<Option<DownloadRecord>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, url, final_url, filename, save_dir, category, task_kind_json, status,
                total_bytes, downloaded_bytes, supports_range, connections,
                etag, last_modified, content_type, error, metadata_json,
                retry_log_json, redacted_headers_json, expected_sha256, actual_sha256,
                 queue_id, created_at_ms, updated_at_ms, request_headers_json, client_profile, note,
                connections_effective, connections_clamped_by_host_cap, rule_eval_json
         FROM downloads WHERE id = ?1",
    )?;
    let rec = stmt.query_row(params![id], map_download_row).optional()?;
    match rec {
        Some(mut r) => {
            r.snapshot.segments = load_segments(conn, &r.snapshot.id)?;
            Ok(Some(r))
        }
        None => Ok(None),
    }
}

fn map_download_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<DownloadRecord> {
    let category_s: String = row.get(5)?;
    let task_kind_s: String = row.get(6)?;
    let status_s: String = row.get(7)?;
    let retry_log_s: String = row.get(17)?;
    let redacted_s: String = row.get(18)?;
    let request_headers_s: String = row.get(24)?;

    let category: DownloadCategory =
        serde_json::from_str(&category_s).unwrap_or(DownloadCategory::Other);
    let task_kind: DownloadTaskKind =
        serde_json::from_str(&task_kind_s).unwrap_or(DownloadTaskKind::Http);
    let status: DownloadStatus =
        serde_json::from_str(&status_s).unwrap_or(DownloadStatus::Paused);
    let retry_log: Vec<RetryLogEntry> = serde_json::from_str(&retry_log_s).unwrap_or_default();
    let legacy_redacted: BTreeMap<String, String> =
        serde_json::from_str(&redacted_s).unwrap_or_default();
    let persisted_request_headers: BTreeMap<String, String> =
        serde_json::from_str(&request_headers_s).unwrap_or_default();
    // `request_headers_json` is authoritative once written; older rows only have the legacy column.
    let redacted_headers = if persisted_request_headers.is_empty() {
        legacy_redacted
    } else {
        persisted_request_headers
    };

    let rule_eval_s: Option<String> = row.get(29)?;
    let rule_eval = rule_eval_s
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok());

    let total_bytes: Option<i64> = row.get(8)?;
    let downloaded_bytes: i64 = row.get(9)?;
    let supports_range: i64 = row.get(10)?;
    let connections: i64 = row.get(11)?;

    Ok(DownloadRecord {
        snapshot: DownloadSnapshot {
            id: row.get(0)?,
            url: row.get(1)?,
            filename: row.get(3)?,
            save_dir: PathBuf::from(row.get::<_, String>(4)?),
            category,
            task_kind,
            status,
            total_bytes: total_bytes.map(|v| v.max(0) as u64),
            downloaded_bytes: downloaded_bytes.max(0) as u64,
            allocating_bytes: None,
            speed_bps: 0,
            eta_secs: None,
            supports_range: supports_range != 0,
            connections: connections.clamp(1, 32) as u8,
            connections_effective: row
                .get::<_, Option<i64>>(27)?
                .map(|v| v.clamp(1, 32) as u8)
                .unwrap_or_else(|| connections.clamp(1, 32) as u8),
            connections_clamped_by_host_cap: row.get::<_, Option<i64>>(28)?.unwrap_or(0) != 0,
            segments: Vec::new(),
            error: row.get(15)?,
            expected_sha256: row.get(19)?,
            actual_sha256: row.get(20)?,
            queue_id: row.get::<_, Option<String>>(21)?.unwrap_or_else(|| "main".to_string()),
            client_profile: row.get(25)?,
            note: row.get(26)?,
            created_at_ms: row.get(22)?,
            updated_at_ms: row.get(23)?,
        },
        final_url: row.get(2)?,
        etag: row.get(12)?,
        last_modified: row.get(13)?,
        content_type: row.get(14)?,
        metadata_json: row.get(16)?,
        retry_log,
        redacted_headers,
        rule_eval,
    })
}

fn load_segments(conn: &Connection, download_id: &str) -> Result<Vec<SegmentProgress>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT seg_index, start_byte, end_byte, downloaded_bytes, state
         FROM segments WHERE download_id = ?1 ORDER BY seg_index ASC",
    )?;
    let rows = stmt.query_map(params![download_id], |row| {
        let state_s: String = row.get(4)?;
        let state: SegmentState =
            serde_json::from_str(&state_s).unwrap_or(SegmentState::Pending);
        Ok(SegmentProgress {
            index: row.get::<_, i64>(0)? as u8,
            start: row.get::<_, i64>(1)?.max(0) as u64,
            end: row.get::<_, i64>(2)?.max(0) as u64,
            downloaded: row.get::<_, i64>(3)?.max(0) as u64,
            state,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn db_load_auth(conn: &Connection, id: &str) -> Result<Option<AuthContext>, DbError> {
    let blob: Option<Option<Vec<u8>>> = conn
        .query_row(
            "SELECT auth_blob FROM downloads WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(Some(cipher)) = blob else {
        return Ok(None);
    };
    let plain = dpapi_decrypt(&cipher)?;
    let stored: StoredAuthPayload = serde_json::from_slice(&plain)?;
    Ok(Some(AuthContext {
        headers: stored.headers,
        cookies: stored.cookies,
        referrer: stored.referrer,
        user_agent: stored.user_agent,
    }))
}

fn db_delete(conn: &Connection, id: &str) -> Result<(), DbError> {
    conn.execute("DELETE FROM downloads WHERE id = ?1", params![id])?;
    Ok(())
}

fn db_load_settings(conn: &Connection) -> Result<AppSettings, DbError> {
    let json: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'app_settings'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match json {
        Some(s) => Ok(serde_json::from_str(&s).unwrap_or_default()),
        None => Ok(AppSettings::default()),
    }
}

fn db_save_settings(conn: &Connection, settings: &AppSettings) -> Result<(), DbError> {
    let json = serde_json::to_string(settings)?;
    conn.execute(
        "INSERT INTO settings (key, value_json) VALUES ('app_settings', ?1)
         ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
        params![json],
    )?;
    Ok(())
}

fn db_load_queues(conn: &Connection) -> Result<Vec<DownloadQueue>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, max_concurrent, post_action
         FROM queues
         ORDER BY CASE id WHEN 'main' THEN 0 WHEN 'media' THEN 1 ELSE 2 END, name ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let post_str: String = row.get(3)?;
        let max_conc: i64 = row.get(2)?;
        Ok(DownloadQueue {
            id: row.get(0)?,
            name: row.get(1)?,
            max_concurrent: max_conc.clamp(1, 32) as u8,
            post_action: PostQueueAction::from_db_str(&post_str),
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn db_upsert_queue(conn: &Connection, queue: &DownloadQueue) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO queues (id, name, max_concurrent, post_action)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(id) DO UPDATE SET
           name = excluded.name,
           max_concurrent = excluded.max_concurrent,
           post_action = excluded.post_action",
        params![
            queue.id,
            queue.name,
            queue.max_concurrent.clamp(1, 32) as i64,
            queue.post_action.as_str(),
        ],
    )?;
    Ok(())
}

fn db_delete_queue(conn: &Connection, id: &str) -> Result<(), DbError> {
    if id == "main" || id == "media" {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE downloads SET queue_id = 'main' WHERE queue_id = ?1",
        params![id],
    )?;
    tx.execute("DELETE FROM schedules WHERE queue_id = ?1", params![id])?;
    tx.execute("DELETE FROM queues WHERE id = ?1", params![id])?;
    tx.commit()?;
    Ok(())
}

fn db_load_schedules(conn: &Connection) -> Result<Vec<ScheduleRule>, DbError> {
    let mut stmt = conn.prepare(
        "SELECT id, queue_id, start_hhmm, stop_hhmm, days_mask, enabled
         FROM schedules
         ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], |row| {
        let mask: i64 = row.get(4)?;
        let enabled: i64 = row.get(5)?;
        Ok(ScheduleRule {
            id: row.get(0)?,
            queue_id: row.get(1)?,
            start_hhmm: row.get(2)?,
            stop_hhmm: row.get(3)?,
            days_mask: (mask & 0x7f) as u8,
            enabled: enabled != 0,
        })
    })?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r?);
    }
    Ok(out)
}

fn db_upsert_schedule(conn: &Connection, schedule: &ScheduleRule) -> Result<(), DbError> {
    conn.execute(
        "INSERT INTO schedules (id, queue_id, start_hhmm, stop_hhmm, days_mask, enabled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
           queue_id = excluded.queue_id,
           start_hhmm = excluded.start_hhmm,
           stop_hhmm = excluded.stop_hhmm,
           days_mask = excluded.days_mask,
           enabled = excluded.enabled",
        params![
            schedule.id,
            schedule.queue_id,
            schedule.start_hhmm,
            schedule.stop_hhmm,
            schedule.days_mask as i64,
            if schedule.enabled { 1i64 } else { 0i64 },
        ],
    )?;
    Ok(())
}

fn db_delete_schedule(conn: &Connection, id: &str) -> Result<(), DbError> {
    conn.execute("DELETE FROM schedules WHERE id = ?1", params![id])?;
    Ok(())
}

fn db_aria2_get_or_assign_gid(
    conn: &Connection,
    download_id: &str,
    candidate: &str,
    created_at_ms: i64,
) -> Result<Option<String>, DbError> {
    let tx = conn.unchecked_transaction()?;
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO aria2_gid (gid, download_id, created_at_ms)
         VALUES (?1, ?2, ?3)",
        params![candidate, download_id, created_at_ms],
    )?;
    let existing: Option<String> = tx
        .query_row(
            "SELECT gid FROM aria2_gid WHERE download_id = ?1",
            params![download_id],
            |r| r.get(0),
        )
        .optional()?;
    tx.commit()?;
    if inserted == 0 && existing.is_none() {
        // The candidate GID already belongs to another download.
        return Ok(None);
    }
    Ok(existing)
}

fn db_aria2_lookup_gid(conn: &Connection, gid: &str) -> Result<Option<String>, DbError> {
    Ok(conn
        .query_row(
            "SELECT download_id FROM aria2_gid WHERE gid = ?1",
            params![gid],
            |r| r.get(0),
        )
        .optional()?)
}

fn db_aria2_gid_for(conn: &Connection, download_id: &str) -> Result<Option<String>, DbError> {
    Ok(conn
        .query_row(
            "SELECT gid FROM aria2_gid WHERE download_id = ?1",
            params![download_id],
            |r| r.get(0),
        )
        .optional()?)
}

fn db_aria2_delete_gid(conn: &Connection, gid: &str) -> Result<(), DbError> {
    conn.execute("DELETE FROM aria2_gid WHERE gid = ?1", params![gid])?;
    Ok(())
}

fn db_load_secret(conn: &Connection, key: &str) -> Result<Option<String>, DbError> {
    let row: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            params![format!("secret:{key}")],
            |r| r.get(0),
        )
        .optional()?;
    match row {
        Some(cipher) if !cipher.is_empty() => Ok(Some(dpapi_decrypt_hex(&cipher)?)),
        _ => Ok(None),
    }
}

fn db_save_secret(conn: &Connection, key: &str, value: Option<&str>) -> Result<(), DbError> {
    let storage_key = format!("secret:{key}");
    match value.filter(|v| !v.is_empty()) {
        Some(secret) => {
            let cipher = dpapi_encrypt_hex(secret)?;
            conn.execute(
                "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json",
                params![storage_key, cipher],
            )?;
        }
        None => {
            conn.execute(
                "DELETE FROM settings WHERE key = ?1",
                params![storage_key],
            )?;
        }
    }
    Ok(())
}

/// Encrypts bytes using Windows DPAPI (`CryptProtectData`) scoped to the current Windows user.
pub fn dpapi_encrypt(plaintext: &[u8]) -> Result<Vec<u8>, DbError> {
    if plaintext.is_empty() {
        return Ok(Vec::new());
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    let ok = unsafe {
        CryptProtectData(
            &in_blob,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(DbError::Dpapi(format!(
            "CryptProtectData failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let result = slice.to_vec();
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    Ok(result)
}

/// Decrypts bytes previously protected by `dpapi_encrypt`.
pub fn dpapi_decrypt(ciphertext: &[u8]) -> Result<Vec<u8>, DbError> {
    if ciphertext.is_empty() {
        return Ok(Vec::new());
    }
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: ciphertext.len() as u32,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let mut out_blob = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };

    let ok = unsafe {
        CryptUnprotectData(
            &in_blob,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
    };
    if ok == 0 {
        return Err(DbError::Dpapi(format!(
            "CryptUnprotectData failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    let slice = unsafe { std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize) };
    let result = slice.to_vec();
    unsafe {
        LocalFree(out_blob.pbData as _);
    }
    Ok(result)
}

/// Encrypts a UTF-8 string using DPAPI and encodes the ciphertext as lowercase hex.
pub fn dpapi_encrypt_hex(plaintext: &str) -> Result<String, DbError> {
    let bytes = dpapi_encrypt(plaintext.as_bytes())?;
    Ok(hex::encode(bytes))
}

/// Decodes hex DPAPI ciphertext and decrypts it back to a UTF-8 string.
pub fn dpapi_decrypt_hex(hex_cipher: &str) -> Result<String, DbError> {
    let bytes = hex::decode(hex_cipher).map_err(|e| DbError::Dpapi(format!("invalid hex: {e}")))?;
    let plain = dpapi_decrypt(&bytes)?;
    String::from_utf8(plain).map_err(|e| DbError::Dpapi(format!("invalid utf-8: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_v0_to_v1_migration_preserves_data_and_is_idempotent() {
        let dir = std::env::temp_dir().join(format!("magicdown_db_mig_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");

        // Create a v0 database manually without Phase 1 columns or tables.
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                PRAGMA user_version = 0;
                CREATE TABLE downloads (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    final_url TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    save_dir TEXT NOT NULL,
                    category TEXT NOT NULL,
                    task_kind_json TEXT NOT NULL,
                    status TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 1,
                    etag TEXT,
                    last_modified TEXT,
                    content_type TEXT,
                    error TEXT,
                    metadata_json TEXT,
                    retry_log_json TEXT NOT NULL DEFAULT '[]',
                    redacted_headers_json TEXT NOT NULL DEFAULT '{}',
                    auth_blob BLOB,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE segments (
                    download_id TEXT NOT NULL,
                    seg_index INTEGER NOT NULL,
                    start_byte INTEGER NOT NULL,
                    end_byte INTEGER NOT NULL,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL,
                    PRIMARY KEY (download_id, seg_index)
                );
                CREATE TABLE settings (
                    key TEXT PRIMARY KEY,
                    value_json TEXT NOT NULL
                );
                INSERT INTO downloads (
                    id, url, final_url, filename, save_dir, category, task_kind_json, status,
                    total_bytes, downloaded_bytes, supports_range, connections,
                    created_at_ms, updated_at_ms
                ) VALUES (
                    'dl-v0', 'https://example.com/a.zip', 'https://example.com/a.zip', 'a.zip',
                    'C:\\Downloads', '\"archives\"', '{\"kind\":\"http\"}', '\"paused\"',
                    1024, 512, 1, 4, 1000, 2000
                );
                INSERT INTO settings (key, value_json) VALUES (
                    'app_settings',
                    '{\"default_download_dir\":\"C:\\\\Downloads\",\"max_concurrent_downloads\":5,\"default_connections\":12,\"global_speed_limit_bps\":null,\"autostart_with_windows\":false,\"confirm_in_ui\":false,\"allow_local_network_downloads\":false,\"clipboard_prefill\":false,\"theme\":\"dark\"}'
                );
                ",
            )
            .unwrap();
        }

        // Open via open_and_migrate -> upgrades v0 -> v1 -> v2
        {
            let conn = open_and_migrate(&db_path).unwrap();
            let ver: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0)).unwrap();
            assert_eq!(ver, 8);

            let recs = db_load_all(&conn).unwrap();
            assert_eq!(recs.len(), 1);
            assert_eq!(recs[0].snapshot.id, "dl-v0");
            assert_eq!(recs[0].snapshot.queue_id, "main");
            assert_eq!(recs[0].snapshot.expected_sha256, None);

            let settings = db_load_settings(&conn).unwrap();
            assert_eq!(settings.max_concurrent_downloads, 5);
            assert_eq!(settings.default_connections, 12);
            assert!(settings.enable_dynamic_stealing);
        }

        // Re-open (idempotency check)
        {
            let conn = open_and_migrate(&db_path).unwrap();
            let ver: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0)).unwrap();
            assert_eq!(ver, 8);

            db_upsert_host_capability(&conn, "cdn.example.com", 2, Some(true), None, 1234).unwrap();
            let cap = db_load_host_capability(&conn, "CDN.EXAMPLE.COM").unwrap().unwrap();
            assert_eq!(cap.max_connections, 2);
            assert_eq!(cap.supports_range, Some(true));

            db_save_site_credential(
                &conn,
                "ftp.example.com",
                &SiteCredential {
                    username: "alice".into(),
                    password: "secret-password".into(),
                },
                1234,
            )
            .unwrap();
            let cred = db_load_site_credential(&conn, "ftp.example.com").unwrap().unwrap();
            assert_eq!(cred.username, "alice");
            assert_eq!(cred.password, "secret-password");

            // aria2 token secret round-trips through DPAPI and clears on empty.
            assert_eq!(db_load_secret(&conn, "aria2_rpc_token").unwrap(), None);
            db_save_secret(&conn, "aria2_rpc_token", Some("s3cret")).unwrap();
            assert_eq!(
                db_load_secret(&conn, "aria2_rpc_token").unwrap().as_deref(),
                Some("s3cret")
            );
            db_save_secret(&conn, "aria2_rpc_token", None).unwrap();
            assert_eq!(db_load_secret(&conn, "aria2_rpc_token").unwrap(), None);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn aria2_gid_collision_returns_none_and_keeps_mapping_stable() {
        let dir = std::env::temp_dir().join(format!("magicdown_gid_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let conn = open_and_migrate(&dir.join("gid.db")).unwrap();

        let first =
            db_aria2_get_or_assign_gid(&conn, "dl-1", "0123456789abcdef", 100).unwrap();
        assert_eq!(first.as_deref(), Some("0123456789abcdef"));

        // Same candidate for another download: collision -> caller retries with a new GID.
        let collided =
            db_aria2_get_or_assign_gid(&conn, "dl-2", "0123456789abcdef", 101).unwrap();
        assert_eq!(collided, None);
        let retried =
            db_aria2_get_or_assign_gid(&conn, "dl-2", "fedcba9876543210", 102).unwrap();
        assert_eq!(retried.as_deref(), Some("fedcba9876543210"));

        // Stable across repeated exposure and lookup is bidirectional.
        let again =
            db_aria2_get_or_assign_gid(&conn, "dl-1", "ffffffffffffffff", 103).unwrap();
        assert_eq!(again.as_deref(), Some("0123456789abcdef"));
        assert_eq!(
            db_aria2_lookup_gid(&conn, "fedcba9876543210").unwrap().as_deref(),
            Some("dl-2")
        );
        assert_eq!(db_aria2_gid_for(&conn, "dl-1").unwrap().as_deref(), Some("0123456789abcdef"));

        db_aria2_delete_gid(&conn, "fedcba9876543210").unwrap();
        assert_eq!(db_aria2_lookup_gid(&conn, "fedcba9876543210").unwrap(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dpapi_hex_round_trip() {
        let secret = "p@ssw0rd-proxy-123!";
        let cipher = dpapi_encrypt_hex(secret).unwrap();
        assert_ne!(cipher, secret);
        assert!(!cipher.contains("p@ssw0rd"));
        let plain = dpapi_decrypt_hex(&cipher).unwrap();
        assert_eq!(plain, secret);
    }

    #[test]
    fn sqlite_v1_to_v2_migration_preserves_data_and_seeds_queues() {
        let dir = std::env::temp_dir().join(format!("magicdown_db_v2_{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test_v1.db");

        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(
                "
                PRAGMA user_version = 1;
                CREATE TABLE downloads (
                    id TEXT PRIMARY KEY,
                    url TEXT NOT NULL,
                    final_url TEXT NOT NULL,
                    filename TEXT NOT NULL,
                    save_dir TEXT NOT NULL,
                    category TEXT NOT NULL,
                    task_kind_json TEXT NOT NULL,
                    status TEXT NOT NULL,
                    total_bytes INTEGER,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    supports_range INTEGER NOT NULL DEFAULT 0,
                    connections INTEGER NOT NULL DEFAULT 1,
                    etag TEXT,
                    last_modified TEXT,
                    content_type TEXT,
                    error TEXT,
                    metadata_json TEXT,
                    retry_log_json TEXT NOT NULL DEFAULT '[]',
                    redacted_headers_json TEXT NOT NULL DEFAULT '{}',
                    auth_blob BLOB,
                    created_at_ms INTEGER NOT NULL,
                    updated_at_ms INTEGER NOT NULL,
                    expected_sha256 TEXT,
                    actual_sha256 TEXT,
                    queue_id TEXT NOT NULL DEFAULT 'main'
                );
                CREATE TABLE segments (
                    download_id TEXT NOT NULL,
                    seg_index INTEGER NOT NULL,
                    start_byte INTEGER NOT NULL,
                    end_byte INTEGER NOT NULL,
                    downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                    state TEXT NOT NULL,
                    PRIMARY KEY (download_id, seg_index)
                );
                CREATE TABLE settings (
                    key TEXT PRIMARY KEY,
                    value_json TEXT NOT NULL
                );
                CREATE TABLE host_capabilities (
                    host TEXT PRIMARY KEY,
                    max_connections INTEGER NOT NULL,
                    supports_range INTEGER,
                    updated_at_ms INTEGER NOT NULL
                );
                CREATE TABLE site_credentials (
                    host TEXT PRIMARY KEY,
                    auth_blob BLOB NOT NULL,
                    updated_at_ms INTEGER NOT NULL
                );
                INSERT INTO downloads (
                    id, url, final_url, filename, save_dir, category, task_kind_json, status,
                    total_bytes, downloaded_bytes, supports_range, connections,
                    created_at_ms, updated_at_ms, queue_id
                ) VALUES (
                    'dl-v1', 'https://example.com/b.zip', 'https://example.com/b.zip', 'b.zip',
                    'C:\\Downloads', '\"archives\"', '{\"kind\":\"http\"}', '\"completed\"',
                    2048, 2048, 1, 8, 3000, 4000, 'main'
                );
                ",
            )
            .unwrap();
        }

        let conn = open_and_migrate(&db_path).unwrap();
        let ver: i64 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0)).unwrap();
        assert_eq!(ver, 8);

        let recs = db_load_all(&conn).unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].snapshot.id, "dl-v1");
        assert_eq!(recs[0].snapshot.status, DownloadStatus::Completed);

        let queues = db_load_queues(&conn).unwrap();
        assert_eq!(queues.len(), 2);
        assert_eq!(queues[0].id, "main");
        assert_eq!(queues[1].id, "media");

        let custom = DownloadQueue {
            id: "night".into(),
            name: "Nightly".into(),
            max_concurrent: 1,
            post_action: PostQueueAction::Sleep,
        };
        db_upsert_queue(&conn, &custom).unwrap();
        assert_eq!(db_load_queues(&conn).unwrap().len(), 3);

        let sched = ScheduleRule {
            id: "s1".into(),
            queue_id: "night".into(),
            start_hhmm: Some("23:30".into()),
            stop_hhmm: Some("06:00".into()),
            days_mask: 0b0111_1111,
            enabled: true,
        };
        db_upsert_schedule(&conn, &sched).unwrap();
        assert_eq!(db_load_schedules(&conn).unwrap(), vec![sched]);

        db_delete_queue(&conn, "night").unwrap();
        assert_eq!(db_load_queues(&conn).unwrap().len(), 2);
        db_delete_queue(&conn, "main").unwrap();
        assert_eq!(db_load_queues(&conn).unwrap().len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn periodic_progress_flush_cannot_overwrite_completed_row() {
        let dir = std::env::temp_dir().join(format!("magicdown-db-guard-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("guard.db");
        let conn = open_and_migrate(&db_path).unwrap();

        let total = 10_000u64;
        let rec = DownloadRecord {
            snapshot: DownloadSnapshot {
                id: "dl-guard".into(),
                url: "https://example.com/v.mp4".into(),
                filename: "v.mp4".into(),
                save_dir: dir.clone(),
                category: DownloadCategory::Videos,
                task_kind: DownloadTaskKind::Http,
                status: DownloadStatus::Downloading,
                total_bytes: Some(total),
                downloaded_bytes: 0,
                allocating_bytes: None,
                speed_bps: 0,
                eta_secs: None,
                supports_range: true,
                connections: 2,
                connections_effective: 2,
                connections_clamped_by_host_cap: false,
                segments: vec![
                    SegmentProgress {
                        index: 0,
                        start: 0,
                        end: 4999,
                        downloaded: 0,
                        state: SegmentState::Active,
                    },
                    SegmentProgress {
                        index: 1,
                        start: 5000,
                        end: 9999,
                        downloaded: 0,
                        state: SegmentState::Active,
                    },
                ],
                error: None,
                expected_sha256: None,
                actual_sha256: None,
                queue_id: "main".into(),
                client_profile: None,
                note: None,
                created_at_ms: 1000,
                updated_at_ms: 1000,
            },
            final_url: "https://example.com/v.mp4".into(),
            etag: None,
            last_modified: None,
            content_type: Some("video/mp4".into()),
            metadata_json: None,
            retry_log: Vec::new(),
            redacted_headers: Default::default(),
            rule_eval: None,
        };
        db_insert_download(&conn, &rec, None).unwrap();

        // Final 100% flush + Completed transition
        db_flush_progress(
            &conn,
            &[ProgressFlushItem {
                id: "dl-guard".into(),
                downloaded_bytes: total,
                total_bytes: Some(total),
                updated_at_ms: 2000,
                segments: vec![
                    SegmentProgress {
                        index: 0,
                        start: 0,
                        end: 4999,
                        downloaded: 5000,
                        state: SegmentState::Done,
                    },
                    SegmentProgress {
                        index: 1,
                        start: 5000,
                        end: 9999,
                        downloaded: 5000,
                        state: SegmentState::Done,
                    },
                ],
                only_if_downloading: false,
            }],
        )
        .unwrap();
        db_update_status(&conn, "dl-guard", DownloadStatus::Completed, None, None, 2001, true)
            .unwrap();

        // Delayed periodic progress_loop flush at 69.5% must be ignored!
        db_flush_progress(
            &conn,
            &[ProgressFlushItem {
                id: "dl-guard".into(),
                downloaded_bytes: 6950,
                total_bytes: Some(total),
                updated_at_ms: 2002,
                segments: vec![
                    SegmentProgress {
                        index: 0,
                        start: 0,
                        end: 4999,
                        downloaded: 3300,
                        state: SegmentState::Active,
                    },
                    SegmentProgress {
                        index: 1,
                        start: 5000,
                        end: 9999,
                        downloaded: 3650,
                        state: SegmentState::Active,
                    },
                ],
                only_if_downloading: true,
            }],
        )
        .unwrap();

        let loaded = db_load_one(&conn, "dl-guard").unwrap().unwrap();
        assert_eq!(loaded.snapshot.status, DownloadStatus::Completed);
        assert_eq!(loaded.snapshot.downloaded_bytes, total);
        assert_eq!(loaded.snapshot.segments.len(), 2);
        assert!(loaded.snapshot.segments.iter().all(|s| s.state == SegmentState::Done && s.downloaded == 5000));

        let _ = std::fs::remove_dir_all(&dir);
    }
}

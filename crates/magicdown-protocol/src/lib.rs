use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

/// Current JSON-only IPC/WebSocket wire protocol version.
pub const PROTOCOL_VERSION: u32 = 1;

/// Maximum JSON line frame size (1 MiB) enforced by Named Pipe & WS servers.
pub const MAX_IPC_FRAME_BYTES: usize = 1024 * 1024;

/// Default loopback HTTP/WS bridge port and fallback range.
pub const DEFAULT_BRIDGE_PORT: u16 = 41920;
pub const BRIDGE_PORT_RANGE_END: u16 = 41930;

/// Default loopback aria2-compatible JSON-RPC port (aria2's own default).
pub const DEFAULT_ARIA2_RPC_PORT: u16 = 6800;

/// Browser family for TLS/header fingerprint profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientBrowser {
    Chrome,
    Firefox,
    Safari,
}

/// Platform segment of a fingerprint profile id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientPlatform {
    Windows,
    Macos,
    Linux,
}

/// Per-site browser fingerprint profile, serialized as `chrome-131-windows`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClientProfile {
    pub browser: ClientBrowser,
    pub platform: ClientPlatform,
    pub version: String,
}

impl Default for ClientProfile {
    fn default() -> Self {
        Self {
            browser: ClientBrowser::Chrome,
            platform: ClientPlatform::Windows,
            version: "131".to_string(),
        }
    }
}

impl FromStr for ClientProfile {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let mut parts = raw.trim().split('-');
        let browser = match parts.next().unwrap_or_default() {
            "chrome" => ClientBrowser::Chrome,
            "firefox" => ClientBrowser::Firefox,
            "safari" => ClientBrowser::Safari,
            other => return Err(format!("unknown browser '{other}'")),
        };
        let version = parts.next().unwrap_or_default();
        if version.is_empty() || !version.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("invalid profile version in '{raw}'"));
        }
        let platform = match parts.next().unwrap_or_default() {
            "windows" => ClientPlatform::Windows,
            "macos" => ClientPlatform::Macos,
            "linux" => ClientPlatform::Linux,
            other => return Err(format!("unknown platform '{other}'")),
        };
        if parts.next().is_some() {
            return Err(format!("invalid profile id '{raw}'"));
        }
        Ok(Self {
            browser,
            platform,
            version: version.to_string(),
        })
    }
}

impl fmt::Display for ClientProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let browser = match self.browser {
            ClientBrowser::Chrome => "chrome",
            ClientBrowser::Firefox => "firefox",
            ClientBrowser::Safari => "safari",
        };
        let platform = match self.platform {
            ClientPlatform::Windows => "windows",
            ClientPlatform::Macos => "macos",
            ClientPlatform::Linux => "linux",
        };
        write!(f, "{browser}-{}-{platform}", self.version)
    }
}

impl Serialize for ClientProfile {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ClientProfile {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Profiles offered by the UI/CLI. The first entry is the global default.
pub const SUPPORTED_CLIENT_PROFILES: &[&str] = &[
    "chrome-131-windows",
    "chrome-131-macos",
    "firefox-133-windows",
    "safari-18-macos",
];

pub fn default_client_profile() -> String {
    SUPPORTED_CLIENT_PROFILES[0].to_string()
}

/// Deterministic browser extension IDs for pinned Origin verification.
pub const CHROME_EXTENSION_ID: &str = "knnclaplcclbgmjinbpailnghchngjgk";
pub const FIREFOX_EXTENSION_ID: &str = "magicdown@magicdown.app";

/// Native Messaging Host identifier registered in Windows Registry.
pub const NMH_HOST_NAME: &str = "com.magicdown.host";

/// Versioned JSON-only RPC request envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcRequest {
    pub id: String,
    pub command: DaemonCommand,
}

/// Versioned JSON-only RPC response envelope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcResponse {
    pub id: String,
    pub result: RpcResult,
}

/// Client identity declared via `DaemonCommand::ClientHello` on Named Pipe connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClientKind {
    Ui,
    Nmh,
    Cli,
    Mcp,
}

/// Proxy resolution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyMode {
    #[default]
    None,
    SystemWinHttp,
    PacScript,
    Custom,
}

/// Custom proxy protocol variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomProxyKind {
    #[default]
    Http,
    Https,
    Socks5,
}

/// Proxy configuration.
/// Security invariant: `password_dpapi` holds base64-encoded DPAPI-encrypted bytes (never plaintext)
/// and is stripped (`redacted()`) before leaving the daemon in snapshots or events.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub mode: ProxyMode,
    #[serde(default)]
    pub pac_url: Option<String>,
    #[serde(default)]
    pub custom_kind: CustomProxyKind,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub password_dpapi: Option<String>,
    #[serde(default)]
    pub has_password: bool,
}

impl ProxyConfig {
    /// Returns a copy safe for UI snapshots and events with encrypted/raw credential blobs stripped.
    pub fn redacted(&self) -> Self {
        let mut copy = self.clone();
        copy.has_password = self.has_password || self.password_dpapi.is_some();
        copy.password_dpapi = None;
        copy
    }
}

/// Unified daemon-to-client wire frame for Named Pipe and WebSocket streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DaemonMessage {
    Response(RpcResponse),
    Event(DaemonEvent),
    Pong,
}

/// WebSocket client-to-daemon frame with mandatory first-frame auth.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ClientWsMessage {
    Auth { token: String },
    Ping,
    Rpc(RpcRequest),
}

/// Optional media post-processing and transport flags for `yt-dlp` downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MediaDownloadOptions {
    #[serde(default)]
    pub subtitles: bool,
    #[serde(default)]
    pub chapters: bool,
    #[serde(default)]
    pub sponsorblock: bool,
    #[serde(default)]
    pub accelerate_http: bool,
}

/// Download execution engine variant.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DownloadTaskKind {
    #[default]
    Http,
    Media {
        format_id: Option<String>,
        #[serde(default)]
        audio_format: Option<String>,
        #[serde(default)]
        audio_bitrate: Option<String>,
        #[serde(default)]
        subtitles: bool,
        #[serde(default)]
        chapters: bool,
        #[serde(default)]
        sponsorblock: bool,
        #[serde(default)]
        accelerate_http: bool,
    },
}

impl DownloadTaskKind {
    /// Extracts `MediaDownloadOptions` if this task is a `Media` variant.
    pub fn media_options(&self) -> Option<MediaDownloadOptions> {
        match self {
            Self::Media {
                subtitles,
                chapters,
                sponsorblock,
                accelerate_http,
                ..
            } => Some(MediaDownloadOptions {
                subtitles: *subtitles,
                chapters: *chapters,
                sponsorblock: *sponsorblock,
                accelerate_http: *accelerate_http,
            }),
            Self::Http => None,
        }
    }
}

/// High-level file category for sidebar filtering and subfolder organization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadCategory {
    Videos,
    Music,
    Documents,
    Archives,
    Programs,
    #[default]
    Other,
}

impl DownloadCategory {
    /// Stable snake_case key used by settings maps and persisted JSON.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Videos => "videos",
            Self::Music => "music",
            Self::Documents => "documents",
            Self::Archives => "archives",
            Self::Programs => "programs",
            Self::Other => "other",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        match key {
            "videos" => Some(Self::Videos),
            "music" => Some(Self::Music),
            "documents" => Some(Self::Documents),
            "archives" => Some(Self::Archives),
            "programs" => Some(Self::Programs),
            "other" => Some(Self::Other),
            _ => None,
        }
    }

    /// All categories in sidebar order.
    pub const ALL: [Self; 6] = [
        Self::Videos,
        Self::Music,
        Self::Documents,
        Self::Archives,
        Self::Programs,
        Self::Other,
    ];
}

/// Lifecycle state of a download task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadStatus {
    Queued,
    Probing,
    Downloading,
    Paused,
    Merging,
    Completed,
    Failed,
    Cancelled,
}

/// Individual segment state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentState {
    Pending,
    Active,
    Done,
    Failed,
}

/// UI color theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    #[default]
    Dark,
    Light,
    System,
}

/// UI language preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocaleMode {
    #[default]
    System,
    En,
    Vi,
}

/// Hints a browser extension supplies about the download it is handing off.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CaptureHints {
    /// Size reported by the browser, shown before the daemon probes the file.
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// Range support reported by the browser (`chrome.downloads` `canResume`).
    #[serde(default)]
    pub resumable: Option<bool>,
    /// MIME type reported by the browser.
    #[serde(default)]
    pub mime: Option<String>,
    /// Page host the capture came from (referrer host).
    #[serde(default)]
    pub source_host: Option<String>,
    /// Capture source label, e.g. `Chrome` / `Firefox`.
    #[serde(default)]
    pub source_label: Option<String>,
}

/// Request payload to add a new download.
/// Note: `headers` and `cookies` are accepted on ingress only and NEVER broadcast in snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddDownloadRequest {
    pub url: String,
    #[serde(default)]
    pub filename_hint: Option<String>,
    #[serde(default)]
    pub save_dir: Option<PathBuf>,
    /// Browser capture metadata used by the confirmation dialog (never for transfer decisions).
    #[serde(default)]
    pub capture: Option<CaptureHints>,
    /// Optional user note persisted with the download and shown in the list.
    #[serde(default)]
    pub note: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub cookies: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub connections: Option<u8>,
    #[serde(default)]
    pub category: Option<DownloadCategory>,
    #[serde(default = "default_true")]
    pub start_immediately: bool,
    #[serde(default)]
    pub confirm_in_ui: bool,
    /// Explicit user-confirmed bulk submission from the browser extension's bulk picker.
    /// Skips the browser capture popup / `pending_add` confirmation path even when
    /// `capture_popup_enabled` (or `confirm_in_ui`) is enabled, so every item in the batch
    /// starts or queues directly. Single-item browser click captures leave this false;
    /// MCP and other trusted paths never need it.
    #[serde(default)]
    pub bulk_confirmed: bool,
    #[serde(default)]
    pub task_kind: DownloadTaskKind,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub queue_id: Option<String>,
    /// Optional browser fingerprint profile override (`chrome-131-windows`).
    #[serde(default)]
    pub client_profile: Option<String>,
}

/// In-place edit of a queued/downloading/paused/failed task.
///
/// Header fields are tri-state: `None` keeps the stored value, `Some("")` clears it, and a
/// non-empty string replaces it. `headers` replaces only the extra (non-synthetic) header set;
/// an empty map is treated as "keep" so an unloaded editor can never wipe credentials.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDownloadRequest {
    pub id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub headers: Option<BTreeMap<String, String>>,
    /// Explicitly remove every stored extra header (empty `headers` means "keep").
    #[serde(default)]
    pub clear_headers: bool,
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookies: Option<String>,
    /// Reserved: per-download proxy is not implemented; any value is rejected with a typed error.
    #[serde(default)]
    pub proxy: Option<String>,
    /// Explicitly truncate progress when the new resource size differs.
    #[serde(default)]
    pub reset_progress: bool,
    /// Replacement fingerprint profile; `Some("")` or `None` keeps the current choice.
    #[serde(default)]
    pub client_profile: Option<String>,
}

impl Default for AddDownloadRequest {
    /// Serde is the single source of truth for field defaults: `start_immediately` is `true`
    /// on the wire when omitted, so `Default` must agree. Deserializing a minimal payload also
    /// keeps this merge-safe when another branch adds a `#[serde(default)]` field.
    fn default() -> Self {
        serde_json::from_value(serde_json::json!({ "url": "" }))
            .expect("AddDownloadRequest defaults must deserialize")
    }
}

fn default_true() -> bool {
    true
}

fn default_main_queue() -> String {
    "main".to_string()
}

fn default_grab_depth() -> u8 {
    2
}

fn default_grab_pages() -> u16 {
    50
}

fn default_aria2_rpc_port() -> u16 {
    DEFAULT_ARIA2_RPC_PORT
}

pub fn default_clipboard_extensions() -> Vec<String> {
    [
        "zip", "rar", "7z", "tar", "gz", "xz", "iso", "exe", "msi", "mp4", "mkv", "webm", "mp3",
        "flac", "pdf", "epub", "apk",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

/// Post-completion action triggered when a download queue finishes all active and queued items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostQueueAction {
    #[default]
    None,
    ExitDaemon,
    Sleep,
    Hibernate,
    Shutdown,
}

impl PostQueueAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ExitDaemon => "exit_daemon",
            Self::Sleep => "sleep",
            Self::Hibernate => "hibernate",
            Self::Shutdown => "shutdown",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "exit_daemon" => Self::ExitDaemon,
            "sleep" => Self::Sleep,
            "hibernate" => Self::Hibernate,
            "shutdown" => Self::Shutdown,
            _ => Self::None,
        }
    }
}

/// Named download queue with independent concurrency limit and post-completion action.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadQueue {
    pub id: String,
    pub name: String,
    pub max_concurrent: u8,
    #[serde(default)]
    pub post_action: PostQueueAction,
}

/// Time-of-day + day-of-week schedule rule for starting/stopping a queue.
/// `days_mask` uses bit 0 = Monday .. bit 6 = Sunday (`0b0111_1111` = 127 = every day).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleRule {
    pub id: String,
    pub queue_id: String,
    #[serde(default)]
    pub start_hhmm: Option<String>,
    #[serde(default)]
    pub stop_hhmm: Option<String>,
    #[serde(default = "default_all_days_mask")]
    pub days_mask: u8,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_all_days_mask() -> u8 {
    0b0111_1111
}

/// Supported batch list import/export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadListFormat {
    Txt,
    Json,
    Ef2,
}

/// Portable download list entry used for JSON export/import round-tripping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportedDownloadItem {
    pub url: String,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub save_dir: Option<PathBuf>,
    #[serde(default)]
    pub category: Option<DownloadCategory>,
    #[serde(default)]
    pub queue_id: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
}

/// Request payload to enqueue multiple URLs at once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchAddRequest {
    pub urls: Vec<String>,
    #[serde(default)]
    pub save_dir: Option<PathBuf>,
    #[serde(default)]
    pub category: Option<DownloadCategory>,
    #[serde(default)]
    pub connections: Option<u8>,
    #[serde(default = "default_true")]
    pub start_immediately: bool,
    #[serde(default)]
    pub queue_id: Option<String>,
}

/// Request payload for the on-demand Site Grabber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteGrabRequest {
    pub url: String,
    #[serde(default = "default_grab_depth")]
    pub max_depth: u8,
    #[serde(default = "default_grab_pages")]
    pub max_pages: u16,
    #[serde(default = "default_true")]
    pub same_domain_only: bool,
    #[serde(default)]
    pub extensions: Vec<String>,
}

/// Single discovered link/asset from Site Grabber.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteGrabItem {
    pub url: String,
    pub filename: String,
    pub category: DownloadCategory,
    pub source_tag: String,
    pub depth: u8,
}

/// Result returned by Site Grabber after scanning and freeing buffers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteGrabResult {
    pub root_url: String,
    pub pages_scanned: u16,
    pub items: Vec<SiteGrabItem>,
    pub truncated: bool,
}

/// Safe URL candidate extracted from clipboard text without network probing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipboardUrlCandidate {
    pub url: String,
    pub filename: String,
    pub category: DownloadCategory,
}

/// All commands supported by `magicdown-daemon`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub enum DaemonCommand {
    ClientHello {
        kind: ClientKind,
    },
    AddDownload(AddDownloadRequest),
    ProbeUrl {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        cookies: Option<String>,
        #[serde(default)]
        referrer: Option<String>,
        #[serde(default)]
        user_agent: Option<String>,
    },
    ProbeMedia {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
        #[serde(default)]
        cookies: Option<String>,
        #[serde(default)]
        referrer: Option<String>,
        #[serde(default)]
        user_agent: Option<String>,
    },
    GetMediaToolsStatus,
    InstallMediaTool {
        tool: MediaToolKind,
    },
    Pause {
        id: String,
    },
    Resume {
        id: String,
    },
    /// Edits URL/headers of an existing task; progress is preserved when the size is unchanged.
    UpdateDownload(UpdateDownloadRequest),
    Cancel {
        id: String,
    },
    Remove {
        id: String,
        #[serde(default)]
        delete_file: bool,
    },
    PauseAll,
    ResumeAll,
    GetSnapshot,
    GetSettings,
    GetDownloadDetails {
        id: String,
    },
    GetBridgeInfo,
    GetPendingAdd {
        pending_add_id: String,
    },
    ConfirmPendingAdd {
        pending_add_id: String,
        /// Address the user sees in the capture dialog. `None` keeps the pending
        /// request's URL; an edited value replaces it and goes through the same
        /// validation as `AddDownload` before the pending slot is cleared.
        #[serde(default)]
        url: Option<String>,
        filename_override: Option<String>,
        save_dir: Option<PathBuf>,
        category: Option<DownloadCategory>,
        connections: Option<u8>,
        start_immediately: bool,
        task_kind: Option<DownloadTaskKind>,
        /// Optional user note typed in the capture dialog; `None` keeps the pending request value.
        #[serde(default)]
        note: Option<String>,
        /// Optional queue for the confirmed download; `None` keeps the pending request value.
        #[serde(default)]
        queue_id: Option<String>,
    },
    DiscardPendingAdd {
        pending_add_id: String,
    },
    UpdateSettings(AppSettings),
    SetProxyAuth {
        #[serde(default)]
        username: Option<String>,
        password: String,
    },
    /// Stores (or clears, when empty) the aria2 JSON-RPC token in the DPAPI vault.
    SetAria2RpcToken {
        #[serde(default)]
        token: String,
        /// Explicitly delete the stored token (never implied by an empty `token`).
        #[serde(default)]
        clear: bool,
    },
    /// Reports the aria2 JSON-RPC listener endpoint; `token` is only returned to trusted UI/CLI callers.
    GetAria2Status,
    SetSiteCredential {
        host: String,
        username: String,
        password: String,
    },
    ShowUi {
        #[serde(default)]
        pending_add_id: Option<String>,
    },
    RepairNativeMessaging,
    GetQueues,
    UpsertQueue(DownloadQueue),
    DeleteQueue {
        id: String,
    },
    StartQueue {
        id: String,
    },
    StopQueue {
        id: String,
    },
    GetSchedules,
    UpsertSchedule(ScheduleRule),
    DeleteSchedule {
        id: String,
    },
    ExpandBatchUrls {
        pattern: String,
    },
    AddBatchDownloads(BatchAddRequest),
    ImportDownloads {
        format: DownloadListFormat,
        content: String,
        #[serde(default)]
        save_dir: Option<PathBuf>,
        #[serde(default)]
        queue_id: Option<String>,
        #[serde(default = "default_true")]
        start_immediately: bool,
    },
    ExportDownloads {
        format: DownloadListFormat,
        #[serde(default)]
        ids: Option<Vec<String>>,
    },
    ScanSite(SiteGrabRequest),
    ConfirmPostQueueAction {
        action: PostQueueAction,
    },
    CancelPostQueueAction,
    CheckClipboardText {
        text: String,
    },
    CheckForUpdates {
        #[serde(default)]
        include_skipped: bool,
    },
    DownloadAndInstallUpdate {
        info: UpdateInfo,
    },
    SkipUpdateVersion {
        #[serde(default)]
        version: Option<String>,
    },
    ShutdownDaemon,
}

/// RPC result variants matched by `RpcResponse.id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RpcResult {
    Ok,
    AddDownloadAck {
        download_id: Option<String>,
        queued: bool,
        pending_add_id: Option<String>,
    },
    ProbeUrlResult(UrlProbeResult),
    ProbeMediaResult(MediaProbeResult),
    MediaToolsStatus(MediaToolsStatus),
    Snapshot(DaemonSnapshot),
    Settings(AppSettings),
    DownloadDetails(DownloadDetails),
    BridgeInfo(BridgeInfo),
    PendingAdd(PendingAddPayload),
    NativeMessagingRepaired {
        manifest_dir: PathBuf,
        browsers: Vec<String>,
    },
    Queues {
        queues: Vec<DownloadQueue>,
    },
    Schedules {
        schedules: Vec<ScheduleRule>,
    },
    BatchExpanded {
        urls: Vec<String>,
    },
    BatchAdded {
        download_ids: Vec<String>,
        failed: Vec<String>,
    },
    ExportedDownloads {
        format: DownloadListFormat,
        content: String,
        count: usize,
    },
    SiteGrabResult(SiteGrabResult),
    ClipboardMatch {
        candidate: Option<ClipboardUrlCandidate>,
    },
    UpdateCheck(UpdateInfo),
    UpdateInstallStarted(UpdateInstallResult),
    Error {
        code: String,
        message: String,
    },
    /// aria2 RPC listener metadata. `token` is populated only for trusted UI/CLI requests.
    Aria2Status {
        enabled: bool,
        port: u16,
        endpoint: String,
        token_configured: bool,
        /// True only when the listener is actually bound to `port`.
        #[serde(default)]
        listening: bool,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        token: Option<String>,
    },
}

/// Real-time events pushed from `magicdown-daemon` to UI and browser extensions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    Snapshot(DaemonSnapshot),
    ProgressBatch {
        items: Vec<DownloadProgressTick>,
        global_speed_bps: u64,
    },
    StatusChanged {
        id: String,
        status: DownloadStatus,
        error: Option<String>,
    },
    /// A download's URL/headers/size metadata was edited; clients should refresh.
    DownloadUpdated {
        id: String,
    },
    SettingsUpdated(AppSettings),
    FocusWindow {
        #[serde(default)]
        pending_add_id: Option<String>,
    },
    /// Bring the desktop UI forward on its Settings dialog (tray "Settings…").
    OpenSettings,
    ToastError {
        message: String,
    },
    PostQueueCountdown {
        action: PostQueueAction,
        seconds_remaining: u16,
    },
    QueuesUpdated {
        queues: Vec<DownloadQueue>,
    },
    SchedulesUpdated {
        schedules: Vec<ScheduleRule>,
    },
    ClipboardUrlDetected {
        candidate: ClipboardUrlCandidate,
    },
    UpdateAvailable(UpdateInfo),
}

/// Full daemon state snapshot sent on connect or `GetSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonSnapshot {
    pub protocol_version: u32,
    pub downloads: Vec<DownloadSnapshot>,
    pub settings: AppSettings,
    pub global_speed_bps: u64,
    pub active_count: u32,
    #[serde(default)]
    pub queues: Vec<DownloadQueue>,
    #[serde(default)]
    pub schedules: Vec<ScheduleRule>,
}

/// Public, credential-free representation of a download task.
/// Security invariant: NEVER includes raw `cookies`, `Authorization`, or sensitive headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadSnapshot {
    pub id: String,
    pub url: String,
    pub filename: String,
    pub save_dir: PathBuf,
    pub category: DownloadCategory,
    pub task_kind: DownloadTaskKind,
    pub status: DownloadStatus,
    pub total_bytes: Option<u64>,
    pub downloaded_bytes: u64,
    /// Bytes pre-allocated so far while extending a non-sparse part file (FAT32/exFAT);
    /// `None` when no allocation pass is active. While set, `downloaded_bytes` tracks
    /// allocation progress and the UI shows an "Allocating" label instead of 0% downloading.
    #[serde(default)]
    pub allocating_bytes: Option<u64>,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub supports_range: bool,
    /// Connections the user asked for (never lowered by a learned host cap).
    pub connections: u8,
    /// Connections actually used by the newest attempt.
    #[serde(default)]
    pub connections_effective: u8,
    /// True when the newest attempt used fewer connections than requested because of a learned host cap.
    #[serde(default)]
    pub connections_clamped_by_host_cap: bool,
    pub segments: Vec<SegmentProgress>,
    pub error: Option<String>,
    #[serde(default)]
    pub expected_sha256: Option<String>,
    #[serde(default)]
    pub actual_sha256: Option<String>,
    #[serde(default = "default_main_queue")]
    pub queue_id: String,
    /// Resolved browser fingerprint profile id, or `None` for the global default.
    #[serde(default)]
    pub client_profile: Option<String>,
    /// Optional user note captured in the confirmation dialog.
    #[serde(default)]
    pub note: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// Lightweight progress update sent at 5–10 Hz.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadProgressTick {
    pub id: String,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bps: u64,
    pub eta_secs: Option<u64>,
    pub segments: Vec<SegmentProgress>,
}

/// Progress of a single byte-range segment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SegmentProgress {
    pub index: u8,
    pub start: u64,
    pub end: u64,
    pub downloaded: u64,
    pub state: SegmentState,
}

/// Detailed inspector view returned by `GetDownloadDetails`.
/// All sensitive headers are redacted before leaving the daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadDetails {
    pub snapshot: DownloadSnapshot,
    pub redacted_headers: BTreeMap<String, String>,
    /// Non-secret request User-Agent for the editor (never the raw cookies).
    #[serde(default)]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub has_cookies: bool,
    pub retry_log: Vec<RetryLogEntry>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_type: Option<String>,
    pub metadata_json: Option<String>,
}

/// Single retry / error history entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryLogEntry {
    pub timestamp_ms: i64,
    pub segment_index: Option<u8>,
    pub message: String,
}

/// Result of probing an HTTP(S) URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UrlProbeResult {
    pub final_url: String,
    pub filename: String,
    pub total_bytes: Option<u64>,
    pub supports_range: bool,
    pub content_type: Option<String>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub suggested_category: DownloadCategory,
}

/// Result of probing a media URL with `yt-dlp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProbeResult {
    pub title: String,
    pub uploader: Option<String>,
    pub duration_secs: Option<u64>,
    #[serde(default)]
    pub thumbnail: Option<String>,
    pub formats: Vec<MediaFormatOption>,
}

/// Selectable media sidecar tool for inspection/installation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaToolKind {
    YtDlp,
    Ffmpeg,
    Deno,
}

/// Where a media binary (`yt-dlp.exe` / `ffmpeg.exe` / `deno.exe`) was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaToolSource {
    Managed,
    SystemPath,
    #[default]
    Missing,
}

/// Detection status for a single media binary.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MediaToolInfo {
    pub source: MediaToolSource,
    pub path: Option<String>,
}

/// Combined status of `yt-dlp.exe`, `ffmpeg.exe`, and `deno.exe` reported by daemon.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaToolsStatus {
    pub ytdlp: MediaToolInfo,
    pub ffmpeg: MediaToolInfo,
    #[serde(default)]
    pub deno: MediaToolInfo,
    pub tools_dir: PathBuf,
}

/// Single selectable media format from `yt-dlp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaFormatOption {
    pub format_id: String,
    pub ext: String,
    pub resolution: Option<String>,
    pub filesize_approx: Option<u64>,
    pub note: Option<String>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub fps: Option<u32>,
    #[serde(default)]
    pub has_video: bool,
    #[serde(default)]
    pub has_audio: bool,
    #[serde(default)]
    pub direct_url: Option<String>,
    #[serde(default)]
    pub protocol: Option<String>,
}

/// Pending confirmation payload stored in daemon memory and fetched via `--pending-add <uuid>`.
/// Security invariant: raw cookies/headers remain in daemon memory only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingAddPayload {
    pub pending_add_id: String,
    pub url: String,
    pub filename_hint: Option<String>,
    pub category: DownloadCategory,
    /// Folder the daemon will use when the dialog is confirmed untouched (rule, remembered
    /// category or default folder, already constrained for browser capture adds).
    #[serde(default)]
    pub save_dir: PathBuf,
    pub task_kind: DownloadTaskKind,
    pub has_auth_context: bool,
    /// Browser size hint, when the capture came from an extension.
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// Browser range support hint.
    #[serde(default)]
    pub resumable: Option<bool>,
    /// Browser MIME hint.
    #[serde(default)]
    pub mime: Option<String>,
    /// Page host the capture came from.
    #[serde(default)]
    pub source_host: Option<String>,
    /// Capture source label (browser name).
    #[serde(default)]
    pub source_label: Option<String>,
}

/// Local loopback HTTP/WS bridge connection metadata written to `bridge.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BridgeInfo {
    pub port: u16,
    pub token: String,
    pub pid: u32,
}

/// Metadata describing the latest GitHub Release check result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_url: String,
    #[serde(default)]
    pub release_notes: Option<String>,
    #[serde(default)]
    pub installer_url: Option<String>,
    #[serde(default)]
    pub installer_filename: Option<String>,
    #[serde(default)]
    pub checksums_url: Option<String>,
    #[serde(default)]
    pub published_at: Option<String>,
    #[serde(default)]
    pub skipped: bool,
}

/// Result returned once an update installer passes SHA-256 verification and is launched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateInstallResult {
    pub version: String,
    pub installer_path: PathBuf,
    pub sha256: String,
    pub launched: bool,
}

/// Input field a category rule pattern is matched against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CategoryPatternField {
    #[default]
    Url,
    PageUrl,
    Filename,
    Extension,
}

/// One glob pattern inside a [`CategoryRule`]. `*` matches any run of characters, `?` matches
/// one character, and `\` escapes the next wildcard. Matching is case-insensitive.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CategoryPattern {
    #[serde(default)]
    pub field: CategoryPatternField,
    #[serde(default)]
    pub pattern: String,
}

/// User-configured category rule. Rules are evaluated in list order; the first matching
/// enabled rule wins and may assign both a category and a dedicated save folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryRule {
    /// Stable rule identifier (UUID/timestamp string) used by the settings editor.
    #[serde(default)]
    pub id: String,
    /// Human-readable display name.
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub patterns: Vec<CategoryPattern>,
    /// `false` = Any pattern matches, `true` = All patterns must match.
    #[serde(default)]
    pub match_all: bool,
    #[serde(default)]
    pub category: DownloadCategory,
    /// Optional dedicated save folder for downloads matched by this rule.
    #[serde(default)]
    pub folder: Option<PathBuf>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for CategoryRule {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            patterns: Vec::new(),
            match_all: false,
            category: DownloadCategory::Other,
            folder: None,
            enabled: true,
        }
    }
}

/// Application settings synchronized across SQLite, tray menu, and desktop UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    pub default_download_dir: PathBuf,
    pub max_concurrent_downloads: u8,
    pub default_connections: u8,
    pub global_speed_limit_bps: Option<u64>,
    pub autostart_with_windows: bool,
    pub confirm_in_ui: bool,
    pub allow_local_network_downloads: bool,
    pub clipboard_prefill: bool,
    #[serde(default)]
    pub clipboard_monitor_enabled: bool,
    #[serde(default = "default_clipboard_extensions")]
    pub clipboard_extensions: Vec<String>,
    pub theme: ThemeMode,
    #[serde(default)]
    pub locale: LocaleMode,
    #[serde(default = "default_true")]
    pub toast_notifications_enabled: bool,
    #[serde(default = "default_true")]
    pub sound_notifications_enabled: bool,
    #[serde(default)]
    pub notification_sound: Option<String>,
    #[serde(default)]
    pub proxy: ProxyConfig,
    #[serde(default = "default_true")]
    pub enable_dynamic_stealing: bool,
    #[serde(default)]
    pub mcp_enabled: bool,
    /// Opt-in aria2-compatible JSON-RPC listener on loopback (default port 6800).
    #[serde(default)]
    pub aria2_rpc_enabled: bool,
    #[serde(default = "default_aria2_rpc_port")]
    pub aria2_rpc_port: u16,
    /// Global default browser fingerprint profile id.
    #[serde(default = "default_client_profile")]
    pub default_client_profile: String,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub skipped_update_version: Option<String>,
    /// Show the in-app capture dialog when the browser extension hands off a download.
    #[serde(default = "default_true")]
    pub capture_popup_enabled: bool,
    /// Show the floating progress popup while at least one download runs.
    #[serde(default = "default_true")]
    pub progress_popup_enabled: bool,
    /// Show the floating completion popup when a download finishes.
    #[serde(default = "default_true")]
    pub completion_popup_enabled: bool,
    /// Auto-hide the completion card after 15 seconds (pauses while the pointer is over it).
    #[serde(default = "default_true")]
    pub completion_popup_auto_hide: bool,
    /// Remembered save folder per category, keyed by `DownloadCategory::as_str`
    /// (capture dialog "Remember this folder"). Applies to every add without an explicit
    /// save folder or matching rule folder, including CLI, aria2 RPC and batch adds.
    #[serde(default)]
    pub category_dirs: BTreeMap<String, PathBuf>,
    /// Ordered glob rules for assigning categories and optional per-rule folders.
    #[serde(default)]
    pub category_rules: Vec<CategoryRule>,
}

impl Default for AppSettings {
    fn default() -> Self {
        let default_dir = std::env::var_os("USERPROFILE")
            .map(|p| PathBuf::from(p).join("Downloads").join("MagicDown"))
            .unwrap_or_else(|| PathBuf::from("Downloads"));
        Self {
            default_download_dir: default_dir,
            max_concurrent_downloads: 3,
            default_connections: 8,
            global_speed_limit_bps: None,
            autostart_with_windows: false,
            confirm_in_ui: false,
            allow_local_network_downloads: false,
            clipboard_prefill: false,
            clipboard_monitor_enabled: false,
            clipboard_extensions: default_clipboard_extensions(),
            theme: ThemeMode::Dark,
            locale: LocaleMode::System,
            toast_notifications_enabled: true,
            sound_notifications_enabled: true,
            notification_sound: None,
            proxy: ProxyConfig::default(),
            enable_dynamic_stealing: true,
            mcp_enabled: false,
            aria2_rpc_enabled: false,
            aria2_rpc_port: DEFAULT_ARIA2_RPC_PORT,
            default_client_profile: default_client_profile(),
            auto_check_updates: true,
            skipped_update_version: None,
            capture_popup_enabled: true,
            progress_popup_enabled: true,
            completion_popup_enabled: true,
            completion_popup_auto_hide: true,
            category_dirs: BTreeMap::new(),
            category_rules: Vec::new(),
        }
    }
}

/// Parses `Name: value; Name2: value2` while keeping values that contain `;`
/// (Cookie, `Accept-Language` q-values). A fragment starts a new header only when it
/// looks like `Name: ...` (a colon before any `=`).
pub fn parse_header_text(text: &str) -> BTreeMap<String, String> {
    let mut entries: Vec<String> = Vec::new();
    let mut current = String::new();
    for part in text.split(';') {
        let starts_header = part
            .find(':')
            .is_some_and(|colon| !part[..colon].contains('='));
        if current.is_empty() {
            current = part.to_string();
        } else if starts_header {
            entries.push(std::mem::take(&mut current));
            current = part.to_string();
        } else {
            current.push(';');
            current.push_str(part);
        }
    }
    if !current.trim().is_empty() {
        entries.push(current);
    }
    entries
        .into_iter()
        .filter_map(|entry| {
            let (k, v) = entry.split_once(':')?;
            let (k, v) = (k.trim(), v.trim());
            (!k.is_empty() && !v.is_empty()).then(|| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// Serializes a header map into the single-line editor format.
pub fn header_text_from_map(headers: &BTreeMap<String, String>) -> String {
    headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Redacts sensitive HTTP header values (`cookie`, `authorization`, `proxy-authorization`, `x-api-key`, etc.)
/// before returning metadata to the UI inspector.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            let sensitive = lower == "cookie"
                || lower == "set-cookie"
                || lower == "authorization"
                || lower == "proxy-authorization"
                || lower.contains("token")
                || lower.contains("secret")
                || lower.contains("api-key")
                || lower.contains("apikey");
            let val = if sensitive {
                "[REDACTED]".to_string()
            } else {
                v.clone()
            };
            (k.clone(), val)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_snapshot() -> DownloadSnapshot {
        DownloadSnapshot {
            id: "01950000-0000-7000-8000-000000000001".to_string(),
            url: "https://example.com/archive.zip".to_string(),
            filename: "archive.zip".to_string(),
            save_dir: PathBuf::from(r"C:\Users\demo\Downloads\MagicDown"),
            category: DownloadCategory::Archives,
            task_kind: DownloadTaskKind::Http,
            status: DownloadStatus::Downloading,
            total_bytes: Some(10_485_760),
            downloaded_bytes: 5_242_880,
            allocating_bytes: None,
            speed_bps: 1_048_576,
            eta_secs: Some(5),
            supports_range: true,
            connections: 8,
            connections_effective: 8,
            connections_clamped_by_host_cap: false,
            segments: vec![SegmentProgress {
                index: 0,
                start: 0,
                end: 1_310_719,
                downloaded: 655_360,
                state: SegmentState::Active,
            }],
            error: None,
            expected_sha256: None,
            actual_sha256: None,
            queue_id: "main".to_string(),
            client_profile: None,
            note: None,
            created_at_ms: 1_700_000_000_000,
            updated_at_ms: 1_700_000_005_000,
        }
    }

    #[test]
    fn round_trip_all_commands_and_responses() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".into(), "Bearer super-secret".into());
        headers.insert("Accept".into(), "*/*".into());

        let commands = vec![
            DaemonCommand::ClientHello {
                kind: ClientKind::Ui,
            },
            DaemonCommand::AddDownload(AddDownloadRequest {
                url: "https://example.com/file.bin".into(),
                filename_hint: Some("file.bin".into()),
                save_dir: Some(PathBuf::from(r"C:\Downloads")),
                capture: None,
                note: None,
                headers: headers.clone(),
                cookies: Some("session=abc123".into()),
                referrer: Some("https://example.com/".into()),
                user_agent: Some("MagicDown/0.1".into()),
                connections: Some(8),
                category: Some(DownloadCategory::Other),
                start_immediately: true,
                confirm_in_ui: false,
                bulk_confirmed: false,
                task_kind: DownloadTaskKind::Media {
                    format_id: Some("bestvideo+bestaudio".into()),
                    audio_format: None,
                    audio_bitrate: None,
                    subtitles: true,
                    chapters: true,
                    sponsorblock: true,
                    accelerate_http: false,
                },
                expected_sha256: Some("0".repeat(64)),
                queue_id: Some("main".into()),
                client_profile: Some("chrome-131-windows".into()),
            }),
            DaemonCommand::ProbeUrl {
                url: "https://example.com/file.bin".into(),
                headers,
                cookies: Some("sid=xyz".into()),
                referrer: None,
                user_agent: None,
            },
            DaemonCommand::ProbeMedia {
                url: "https://video.example.com/watch?v=1".into(),
                headers: BTreeMap::new(),
                cookies: None,
                referrer: None,
                user_agent: None,
            },
            DaemonCommand::GetMediaToolsStatus,
            DaemonCommand::InstallMediaTool {
                tool: MediaToolKind::Deno,
            },
            DaemonCommand::RepairNativeMessaging,
            DaemonCommand::Pause { id: "dl-1".into() },
            DaemonCommand::Resume { id: "dl-1".into() },
            DaemonCommand::Cancel { id: "dl-1".into() },
            DaemonCommand::Remove {
                id: "dl-1".into(),
                delete_file: true,
            },
            DaemonCommand::PauseAll,
            DaemonCommand::ResumeAll,
            DaemonCommand::GetSnapshot,
            DaemonCommand::GetSettings,
            DaemonCommand::GetDownloadDetails { id: "dl-1".into() },
            DaemonCommand::GetBridgeInfo,
            DaemonCommand::GetPendingAdd {
                pending_add_id: "pend-1".into(),
            },
            DaemonCommand::ConfirmPendingAdd {
                pending_add_id: "pend-1".into(),
                url: Some("https://example.com/edited.zip".into()),
                filename_override: Some("renamed.zip".into()),
                save_dir: None,
                category: Some(DownloadCategory::Archives),
                connections: Some(16),
                start_immediately: true,
                task_kind: Some(DownloadTaskKind::Http),
                note: Some("keep".into()),
                queue_id: Some("main".into()),
            },
            DaemonCommand::DiscardPendingAdd {
                pending_add_id: "pend-1".into(),
            },
            DaemonCommand::UpdateSettings(AppSettings::default()),
            DaemonCommand::ShowUi {
                pending_add_id: Some("pend-1".into()),
            },
        ];

        for (i, cmd) in commands.into_iter().enumerate() {
            let req = RpcRequest {
                id: format!("req-{i}"),
                command: cmd,
            };
            let json = serde_json::to_string(&req).expect("serialize RpcRequest");
            let parsed: RpcRequest = serde_json::from_str(&json).expect("deserialize RpcRequest");
            assert_eq!(req, parsed);
        }

        let results = vec![
            RpcResult::Ok,
            RpcResult::AddDownloadAck {
                download_id: Some("dl-1".into()),
                queued: true,
                pending_add_id: None,
            },
            RpcResult::ProbeUrlResult(UrlProbeResult {
                final_url: "https://cdn.example.com/file.bin".into(),
                filename: "file.bin".into(),
                total_bytes: Some(4096),
                supports_range: true,
                content_type: Some("application/octet-stream".into()),
                etag: Some("\"abc\"".into()),
                last_modified: None,
                suggested_category: DownloadCategory::Other,
            }),
            RpcResult::ProbeMediaResult(MediaProbeResult {
                title: "Demo Video".into(),
                uploader: Some("Channel".into()),
                duration_secs: Some(120),
                thumbnail: Some("https://img.example.com/thumb.jpg".into()),
                formats: vec![MediaFormatOption {
                    format_id: "22".into(),
                    ext: "mp4".into(),
                    resolution: Some("1280x720".into()),
                    filesize_approx: Some(15_000_000),
                    note: Some("720p".into()),
                    height: Some(720),
                    fps: Some(30),
                    has_video: true,
                    has_audio: true,
                    direct_url: Some("https://cdn.example.com/video.mp4".into()),
                    protocol: Some("https".into()),
                }],
            }),
            RpcResult::MediaToolsStatus(MediaToolsStatus {
                ytdlp: MediaToolInfo {
                    source: MediaToolSource::SystemPath,
                    path: Some(r"C:\Tools\yt-dlp.exe".into()),
                },
                ffmpeg: MediaToolInfo {
                    source: MediaToolSource::Managed,
                    path: Some(r"C:\Users\demo\AppData\Local\MagicDown\tools\ffmpeg.exe".into()),
                },
                deno: MediaToolInfo {
                    source: MediaToolSource::Managed,
                    path: Some(r"C:\Users\demo\AppData\Local\MagicDown\tools\deno.exe".into()),
                },
                tools_dir: PathBuf::from(r"C:\Users\demo\AppData\Local\MagicDown\tools"),
            }),
            RpcResult::NativeMessagingRepaired {
                manifest_dir: PathBuf::from(r"C:\Users\demo\AppData\Local\MagicDown\nmh"),
                browsers: vec!["Chrome".into(), "Firefox".into()],
            },
            RpcResult::Snapshot(DaemonSnapshot {
                protocol_version: PROTOCOL_VERSION,
                downloads: vec![sample_snapshot()],
                settings: AppSettings::default(),
                global_speed_bps: 1_048_576,
                active_count: 1,
                queues: vec![],
                schedules: vec![],
            }),
            RpcResult::Settings(AppSettings {
                mcp_enabled: true,
                ..AppSettings::default()
            }),
            RpcResult::DownloadDetails(DownloadDetails {
                snapshot: sample_snapshot(),
                redacted_headers: BTreeMap::from([("Cookie".into(), "[REDACTED]".into())]),
                user_agent: Some("UA/1".into()),
                referrer: Some("https://ref/".into()),
                has_cookies: true,
                retry_log: vec![RetryLogEntry {
                    timestamp_ms: 1_700_000_001_000,
                    segment_index: Some(0),
                    message: "429 backoff 1s".into(),
                }],
                etag: Some("\"v1\"".into()),
                last_modified: None,
                content_type: Some("application/zip".into()),
                metadata_json: None,
            }),
            RpcResult::BridgeInfo(BridgeInfo {
                port: DEFAULT_BRIDGE_PORT,
                token: "deadbeef".into(),
                pid: 4242,
            }),
            RpcResult::PendingAdd(PendingAddPayload {
                pending_add_id: "pend-1".into(),
                url: "https://example.com/file.zip".into(),
                filename_hint: Some("file.zip".into()),
                category: DownloadCategory::Archives,
                save_dir: PathBuf::from(r"C:\Downloads"),
                task_kind: DownloadTaskKind::Http,
                has_auth_context: true,
                total_bytes: None,
                resumable: None,
                mime: None,
                source_host: None,
                source_label: None,
            }),
            RpcResult::Error {
                code: "invalid_url".into(),
                message: "Blocked loopback host".into(),
            },
        ];

        for (i, res) in results.into_iter().enumerate() {
            let msg = DaemonMessage::Response(RpcResponse {
                id: format!("req-{i}"),
                result: res,
            });
            let json = serde_json::to_string(&msg).expect("serialize DaemonMessage");
            let parsed: DaemonMessage =
                serde_json::from_str(&json).expect("deserialize DaemonMessage");
            assert_eq!(msg, parsed);
        }
    }

    #[test]
    fn round_trip_all_events_and_ws_frames() {
        let events = vec![
            DaemonEvent::Snapshot(DaemonSnapshot {
                protocol_version: PROTOCOL_VERSION,
                downloads: vec![sample_snapshot()],
                settings: AppSettings::default(),
                global_speed_bps: 1024,
                active_count: 1,
                queues: vec![],
                schedules: vec![],
            }),
            DaemonEvent::ProgressBatch {
                items: vec![DownloadProgressTick {
                    id: "dl-1".into(),
                    downloaded_bytes: 1024,
                    total_bytes: Some(2048),
                    speed_bps: 512,
                    eta_secs: Some(2),
                    segments: vec![],
                }],
                global_speed_bps: 512,
            },
            DaemonEvent::StatusChanged {
                id: "dl-1".into(),
                status: DownloadStatus::Completed,
                error: None,
            },
            DaemonEvent::SettingsUpdated(AppSettings::default()),
            DaemonEvent::FocusWindow {
                pending_add_id: Some("pend-9".into()),
            },
            DaemonEvent::ToastError {
                message: "Disk full".into(),
            },
        ];

        for ev in events {
            let msg = DaemonMessage::Event(ev);
            let json = serde_json::to_string(&msg).expect("serialize event");
            let parsed: DaemonMessage = serde_json::from_str(&json).expect("deserialize event");
            assert_eq!(msg, parsed);
        }

        let ws_auth = ClientWsMessage::Auth {
            token: "0123456789abcdef".into(),
        };
        let auth_json = serde_json::to_string(&ws_auth).unwrap();
        assert!(auth_json.contains("\"type\":\"Auth\""));
        assert_eq!(
            serde_json::from_str::<ClientWsMessage>(&auth_json).unwrap(),
            ws_auth
        );
    }

    #[test]
    fn header_text_round_trips_semicolon_values_and_first_colon() {
        let map = parse_header_text("Cookie: a=b; c=d; Accept-Language: en-US,en;q=0.9");
        assert_eq!(map.get("Cookie").map(String::as_str), Some("a=b; c=d"));
        assert_eq!(
            map.get("Accept-Language").map(String::as_str),
            Some("en-US,en;q=0.9")
        );
        let rendered = header_text_from_map(&map);
        assert_eq!(parse_header_text(&rendered), map);

        let url_value = parse_header_text("Referer: https://x.test/a?b=1;c=2");
        assert_eq!(
            url_value.get("Referer").map(String::as_str),
            Some("https://x.test/a?b=1;c=2")
        );
        assert!(parse_header_text("broken; : x; y: ").is_empty());
    }

    #[test]
    fn snapshot_never_exposes_credentials_and_redaction_works() {
        let snap_json = serde_json::to_string(&sample_snapshot()).unwrap();
        let lower = snap_json.to_ascii_lowercase();
        assert!(!lower.contains("cookie"));
        assert!(!lower.contains("authorization"));
        assert!(!lower.contains("headers"));

        let mut raw = BTreeMap::new();
        raw.insert("Cookie".into(), "sid=secret".into());
        raw.insert("Authorization".into(), "Bearer xyz".into());
        raw.insert("X-Api-Key".into(), "key-123".into());
        raw.insert("User-Agent".into(), "MagicDown/0.1".into());

        let redacted = redact_headers(&raw);
        assert_eq!(redacted.get("Cookie").map(String::as_str), Some("[REDACTED]"));
        assert_eq!(
            redacted.get("Authorization").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted.get("X-Api-Key").map(String::as_str),
            Some("[REDACTED]")
        );
        assert_eq!(
            redacted.get("User-Agent").map(String::as_str),
            Some("MagicDown/0.1")
        );
    }

    #[test]
    fn legacy_media_json_deserializes_with_defaults() {
        let legacy_kind = r#"{"kind":"media","format_id":"22"}"#;
        let parsed_kind: DownloadTaskKind = serde_json::from_str(legacy_kind).unwrap();
        assert_eq!(
            parsed_kind,
            DownloadTaskKind::Media {
                format_id: Some("22".into()),
                audio_format: None,
                audio_bitrate: None,
                subtitles: false,
                chapters: false,
                sponsorblock: false,
                accelerate_http: false,
            }
        );

        let legacy_probe = r#"{"title":"Old","uploader":null,"duration_secs":10,"formats":[{"format_id":"18","ext":"mp4","resolution":"640x360","filesize_approx":null,"note":null}]}"#;
        let parsed_probe: MediaProbeResult = serde_json::from_str(legacy_probe).unwrap();
        assert_eq!(parsed_probe.thumbnail, None);
        assert_eq!(parsed_probe.formats[0].height, None);
        assert!(!parsed_probe.formats[0].has_video);
    }

    #[test]
    fn legacy_settings_and_requests_deserialize_with_phase1_defaults() {
        let legacy_req = r#"{"url":"https://example.com/a.zip"}"#;
        let parsed_req: AddDownloadRequest = serde_json::from_str(legacy_req).unwrap();
        assert_eq!(parsed_req.expected_sha256, None);
        assert_eq!(parsed_req.queue_id, None);
        assert!(parsed_req.start_immediately);

        let proxy = ProxyConfig {
            mode: ProxyMode::Custom,
            custom_kind: CustomProxyKind::Socks5,
            host: Some("127.0.0.1".into()),
            port: Some(1080),
            username: Some("u".into()),
            password_dpapi: Some("encrypted-blob".into()),
            has_password: false,
            pac_url: None,
        };
        let redacted = proxy.redacted();
        assert_eq!(redacted.password_dpapi, None);
        assert!(redacted.has_password);
    }

    #[test]
    fn add_download_request_default_matches_serde_wire_defaults() {
        let defaults = AddDownloadRequest::default();
        assert!(
            defaults.start_immediately,
            "Default must agree with serde's default_true"
        );
        assert_eq!(defaults.task_kind, DownloadTaskKind::Http);

        let wire = serde_json::to_value(&defaults).unwrap();
        let round_tripped: AddDownloadRequest = serde_json::from_value(wire).unwrap();
        assert_eq!(round_tripped, defaults);

        // A minimal integration payload (only `url`) must produce the same defaults.
        let minimal: AddDownloadRequest =
            serde_json::from_value(serde_json::json!({ "url": "https://example.com/a.zip" }))
                .unwrap();
        assert!(minimal.start_immediately);
        assert_eq!(minimal.url, "https://example.com/a.zip");
        assert_eq!(minimal.task_kind, DownloadTaskKind::Http);
        // Legacy/minimal payloads default the explicit bulk confirmation flag to false.
        assert!(!minimal.bulk_confirmed);

        let bulk: AddDownloadRequest = serde_json::from_value(serde_json::json!({
            "url": "https://example.com/a.zip",
            "bulk_confirmed": true
        }))
        .unwrap();
        assert!(bulk.bulk_confirmed);
        let wire = serde_json::to_value(&bulk).unwrap();
        assert_eq!(
            wire.get("bulk_confirmed").and_then(|v| v.as_bool()),
            Some(true)
        );
        let round_tripped: AddDownloadRequest = serde_json::from_value(wire).unwrap();
        assert!(round_tripped.bulk_confirmed);
    }

    #[test]
    fn confirm_pending_add_edited_url_round_trips_and_is_optional() {
        let edited = DaemonCommand::ConfirmPendingAdd {
            pending_add_id: "pend-1".into(),
            url: Some("https://example.com/edited.zip".into()),
            filename_override: None,
            save_dir: None,
            category: None,
            connections: None,
            start_immediately: true,
            task_kind: None,
            note: None,
            queue_id: None,
        };
        let wire = serde_json::to_value(&edited).unwrap();
        assert_eq!(
            wire.get("url").and_then(|v| v.as_str()),
            Some("https://example.com/edited.zip")
        );
        let parsed: DaemonCommand = serde_json::from_value(wire).unwrap();
        assert_eq!(parsed, edited);

        // An older client that omits `url` must still deserialize; the daemon then keeps
        // the pending request's own address instead of inventing one.
        let legacy = serde_json::json!({
            "command": "confirm_pending_add",
            "pending_add_id": "pend-1",
            "filename_override": null,
            "save_dir": null,
            "category": null,
            "connections": null,
            "start_immediately": true,
            "task_kind": null,
        });
        match serde_json::from_value::<DaemonCommand>(legacy).unwrap() {
            DaemonCommand::ConfirmPendingAdd { url, .. } => assert_eq!(url, None),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn phase3_types_round_trip_and_legacy_defaults() {
        let legacy_snap = r#"{
            "protocol_version": 1,
            "downloads": [],
            "settings": {
                "default_download_dir": "C:\\Downloads",
                "max_concurrent_downloads": 3,
                "default_connections": 8,
                "global_speed_limit_bps": null,
                "autostart_with_windows": false,
                "confirm_in_ui": false,
                "allow_local_network_downloads": false,
                "clipboard_prefill": false,
                "theme": "dark"
            },
            "global_speed_bps": 0,
            "active_count": 0
        }"#;
        let parsed_snap: DaemonSnapshot = serde_json::from_str(legacy_snap).unwrap();
        assert!(parsed_snap.queues.is_empty());
        assert!(parsed_snap.schedules.is_empty());
        assert!(!parsed_snap.settings.mcp_enabled);
        assert!(!parsed_snap.settings.clipboard_monitor_enabled);
        assert!(!parsed_snap.settings.clipboard_extensions.is_empty());

        let phase3_cmds = vec![
            DaemonCommand::GetQueues,
            DaemonCommand::UpsertQueue(DownloadQueue {
                id: "custom".into(),
                name: "Custom".into(),
                max_concurrent: 2,
                post_action: PostQueueAction::Sleep,
            }),
            DaemonCommand::DeleteQueue { id: "custom".into() },
            DaemonCommand::StartQueue { id: "main".into() },
            DaemonCommand::StopQueue { id: "main".into() },
            DaemonCommand::GetSchedules,
            DaemonCommand::UpsertSchedule(ScheduleRule {
                id: "sch-1".into(),
                queue_id: "main".into(),
                start_hhmm: Some("23:00".into()),
                stop_hhmm: Some("06:00".into()),
                days_mask: 0b0111_1111,
                enabled: true,
            }),
            DaemonCommand::DeleteSchedule { id: "sch-1".into() },
            DaemonCommand::ExpandBatchUrls {
                pattern: "https://example.com/f_[01..05].zip".into(),
            },
            DaemonCommand::AddBatchDownloads(BatchAddRequest {
                urls: vec!["https://example.com/a.zip".into()],
                save_dir: None,
                category: None,
                connections: Some(4),
                start_immediately: true,
                queue_id: Some("main".into()),
            }),
            DaemonCommand::ImportDownloads {
                format: DownloadListFormat::Json,
                content: "[]".into(),
                save_dir: None,
                queue_id: None,
                start_immediately: false,
            },
            DaemonCommand::ExportDownloads {
                format: DownloadListFormat::Ef2,
                ids: None,
            },
            DaemonCommand::ScanSite(SiteGrabRequest {
                url: "https://example.com".into(),
                max_depth: 2,
                max_pages: 20,
                same_domain_only: true,
                extensions: vec!["zip".into()],
            }),
            DaemonCommand::ConfirmPostQueueAction {
                action: PostQueueAction::ExitDaemon,
            },
            DaemonCommand::CancelPostQueueAction,
            DaemonCommand::CheckClipboardText {
                text: "https://example.com/file.zip".into(),
            },
        ];

        for (i, cmd) in phase3_cmds.into_iter().enumerate() {
            let req = RpcRequest {
                id: format!("p3-{i}"),
                command: cmd,
            };
            let json = serde_json::to_string(&req).unwrap();
            let parsed: RpcRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(req, parsed);
        }

        let phase3_events = vec![
            DaemonEvent::PostQueueCountdown {
                action: PostQueueAction::Shutdown,
                seconds_remaining: 30,
            },
            DaemonEvent::QueuesUpdated { queues: vec![] },
            DaemonEvent::SchedulesUpdated { schedules: vec![] },
            DaemonEvent::ClipboardUrlDetected {
                candidate: ClipboardUrlCandidate {
                    url: "https://example.com/file.zip".into(),
                    filename: "file.zip".into(),
                    category: DownloadCategory::Archives,
                },
            },
        ];

        for ev in phase3_events {
            let msg = DaemonMessage::Event(ev);
            let json = serde_json::to_string(&msg).unwrap();
            let parsed: DaemonMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(msg, parsed);
        }
    }

    #[test]
    fn phase6_updater_types_round_trip_and_legacy_defaults() {
        let info = UpdateInfo {
            current_version: "0.1.0".into(),
            latest_version: "0.2.0".into(),
            update_available: true,
            release_url: "https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/tag/v0.2.0".into(),
            release_notes: Some("Installer + auto-updater".into()),
            installer_url: Some(
                "https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.2.0/MagicDown-Setup-x64.exe"
                    .into(),
            ),
            installer_filename: Some("MagicDown-Setup-x64.exe".into()),
            checksums_url: Some(
                "https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.2.0/SHA256SUMS.txt"
                    .into(),
            ),
            published_at: Some("2026-12-08T12:00:00Z".into()),
            skipped: false,
        };

        let cmds = vec![
            DaemonCommand::CheckForUpdates {
                include_skipped: true,
            },
            DaemonCommand::DownloadAndInstallUpdate { info: info.clone() },
            DaemonCommand::SkipUpdateVersion {
                version: Some("0.2.0".into()),
            },
            DaemonCommand::ShutdownDaemon,
        ];
        for (i, cmd) in cmds.into_iter().enumerate() {
            let req = RpcRequest {
                id: format!("p6-{i}"),
                command: cmd,
            };
            let json = serde_json::to_string(&req).unwrap();
            let parsed: RpcRequest = serde_json::from_str(&json).unwrap();
            assert_eq!(req, parsed);
        }

        let results = vec![
            RpcResult::UpdateCheck(info.clone()),
            RpcResult::UpdateInstallStarted(UpdateInstallResult {
                version: "0.2.0".into(),
                installer_path: PathBuf::from(r"C:\Users\demo\AppData\Local\MagicDown\updates\MagicDown-Setup-x64.exe"),
                sha256: "a".repeat(64),
                launched: true,
            }),
        ];
        for (i, res) in results.into_iter().enumerate() {
            let msg = DaemonMessage::Response(RpcResponse {
                id: format!("p6-r-{i}"),
                result: res,
            });
            let json = serde_json::to_string(&msg).unwrap();
            let parsed: DaemonMessage = serde_json::from_str(&json).unwrap();
            assert_eq!(msg, parsed);
        }

        let ev = DaemonMessage::Event(DaemonEvent::UpdateAvailable(info));
        let ev_json = serde_json::to_string(&ev).unwrap();
        assert_eq!(serde_json::from_str::<DaemonMessage>(&ev_json).unwrap(), ev);

        // Legacy settings without Phase 6 fields deserialize cleanly
        let legacy_settings = r#"{
            "default_download_dir": "C:\\Downloads",
            "max_concurrent_downloads": 3,
            "default_connections": 8,
            "global_speed_limit_bps": null,
            "autostart_with_windows": false,
            "confirm_in_ui": false,
            "allow_local_network_downloads": false,
            "clipboard_prefill": false,
            "theme": "dark"
        }"#;
        let parsed_settings: AppSettings = serde_json::from_str(legacy_settings).unwrap();
        assert!(parsed_settings.auto_check_updates);
        assert_eq!(parsed_settings.skipped_update_version, None);
        assert!(parsed_settings.category_rules.is_empty());
        assert!(parsed_settings.category_dirs.is_empty());
    }

    #[test]
    fn category_rules_round_trip_and_default_missing_fields() {
        let rule = CategoryRule {
            id: "r1".into(),
            name: "Work documents".into(),
            patterns: vec![
                CategoryPattern { field: CategoryPatternField::Url, pattern: "https://docs.example/*".into() },
                CategoryPattern { field: CategoryPatternField::Extension, pattern: "pdf".into() },
            ],
            match_all: true,
            category: DownloadCategory::Documents,
            folder: Some(PathBuf::from(r"C:\Docs")),
            enabled: false,
        };
        let mut settings = AppSettings::default();
        settings.category_rules.push(rule.clone());
        let json = serde_json::to_string(&settings).unwrap();
        let back: AppSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(back.category_rules, vec![rule]);

        // Minimal rule object (only category) deserializes with safe defaults.
        let minimal: CategoryRule = serde_json::from_str(r#"{"category":"music"}"#).unwrap();
        assert_eq!(minimal.category, DownloadCategory::Music);
        assert!(minimal.enabled);
        assert!(!minimal.match_all);
        assert!(minimal.patterns.is_empty());
        assert!(minimal.folder.is_none());
    }
}

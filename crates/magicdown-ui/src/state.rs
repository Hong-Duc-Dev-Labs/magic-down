use crate::i18n::{Locale, TextKey, resolve_locale, tr};
use crate::notifications::NotificationKind;
use magicdown_protocol::{
    AppSettings, BridgeInfo, CategoryPattern, CategoryPatternField, CategoryRule,
    ClipboardUrlCandidate, DaemonEvent, DaemonSnapshot, DownloadCategory, DownloadDetails,
    DownloadListFormat, DownloadQueue, DownloadSnapshot, DownloadStatus, DownloadTaskKind,
    MediaProbeResult, MediaToolKind, MediaToolsStatus, PendingAddPayload, PostQueueAction,
    RpcResult, ScheduleRule, SegmentState, SiteGrabResult, UpdateInfo, UrlProbeResult,
};
use std::sync::atomic::{AtomicU64, Ordering};

/// Follow-up RPC fetches requested by `AppState::apply_event` / `apply_rpc_result`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EventFollowUp {
    pub pending_add_id: Option<String>,
    pub refresh_details_id: Option<String>,
}

/// What a wire request was sent for. Encoded in the RPC request id (`ui-<kind>-<seq>-<n>`)
/// and echoed back by the daemon in `RpcResponse.id`, so a response is routed to the surface
/// that sent it instead of whichever dialog happens to be open when it arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestKind {
    #[default]
    Plain,
    AddDownload,
    CaptureConfirm,
    ProbeUrl,
    ProbeMedia,
    AddBatch,
    QueueSave,
    ScheduleSave,
    Grabber,
    MediaToolInstall,
    UpdateCheck,
    UpdateInstall,
    EditDownload,
}

/// Decoded origin of a response: which surface asked, plus the form generation for probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RequestOrigin {
    pub kind: RequestKind,
    pub seq: u64,
}

/// Per-field edit-modal dirty tracking, keyed by the last value written by a prefill.
///
/// GPUI defers `InputEvent::Change` effects until after the prefill loop returns, so a
/// synchronous "applying prefill" flag is already false when the change callbacks run.
/// Comparing the input's value with the prefilled baseline instead makes those deferred
/// events read as clean, while any real user edit differs and marks only that field dirty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditPrefillState {
    baseline: [Option<String>; 5],
    dirty: u8,
}

impl EditPrefillState {
    pub const URL: usize = 0;
    pub const HEADERS: usize = 1;
    pub const USER_AGENT: usize = 2;
    pub const REFERRER: usize = 3;
    pub const COOKIES: usize = 4;

    pub fn reset(&mut self) {
        self.baseline = [None, None, None, None, None];
        self.dirty = 0;
    }

    pub fn dirty_mask(&self) -> u8 {
        self.dirty
    }

    pub fn is_dirty(&self, field: usize) -> bool {
        self.dirty & (1u8 << field) != 0
    }

    /// Records the value a Change event carries for `field`. Equal to the last prefill
    /// baseline (including the deferred echo of our own `set_value`) stays clean; anything
    /// else is a user edit.
    pub fn note_change(&mut self, field: usize, value: &str) {
        let clean = self.baseline[field]
            .as_deref()
            .is_some_and(|baseline| baseline == value);
        if clean {
            self.dirty &= !(1u8 << field);
        } else {
            self.dirty |= 1u8 << field;
        }
    }

    /// Returns the value to write into `field` and records it as the new baseline, unless
    /// the user has edited the field (a late prefill must never overwrite user text).
    pub fn begin_prefill(&mut self, field: usize, value: String) -> Option<String> {
        if self.is_dirty(field) {
            return None;
        }
        self.baseline[field] = Some(value.clone());
        Some(value)
    }
}

fn kind_token(kind: RequestKind) -> &'static str {
    match kind {
        RequestKind::Plain => "req",
        RequestKind::AddDownload => "add",
        RequestKind::CaptureConfirm => "capture",
        RequestKind::ProbeUrl => "probe-url",
        RequestKind::ProbeMedia => "probe-media",
        RequestKind::AddBatch => "add-batch",
        RequestKind::QueueSave => "queue-save",
        RequestKind::ScheduleSave => "schedule-save",
        RequestKind::Grabber => "grabber",
        RequestKind::MediaToolInstall => "media-tool",
        RequestKind::UpdateCheck => "update-check",
        RequestKind::UpdateInstall => "update-install",
        RequestKind::EditDownload => "edit",
    }
}

/// Builds the wire id that carries a request's origin.
pub fn encode_request_id(kind: RequestKind, seq: u64, n: u64) -> String {
    format!("ui-{}-{seq}-{n}", kind_token(kind))
}

/// Lexical, case-insensitive containment check for UI display (core performs the real
/// canonical/symlink check). Relative paths are not considered inside an absolute root.
pub(crate) fn path_within_root(path: &std::path::Path, root: &std::path::Path) -> bool {
    use std::path::Component;

    fn components(path: &std::path::Path) -> Vec<String> {
        let mut out = Vec::new();
        for comp in path.components() {
            match comp {
                Component::Prefix(prefix) => {
                    out.push(prefix.as_os_str().to_string_lossy().to_lowercase());
                }
                Component::RootDir => out.push("\\".to_string()),
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                Component::Normal(segment) => {
                    out.push(segment.to_string_lossy().to_lowercase());
                }
            }
        }
        out
    }

    let target = components(path);
    let root = components(root);
    !root.is_empty() && target.len() >= root.len() && target[..root.len()] == root[..]
}

/// Decodes a wire id produced by `encode_request_id` (unknown ids read as an untagged request).
pub fn origin_of_request_id(id: &str) -> RequestOrigin {
    let Some(rest) = id.strip_prefix("ui-") else {
        return RequestOrigin::default();
    };
    for (kind, token) in [
        // Longer/more-specific tokens first: `add-batch` must not decode as `add`.
        (RequestKind::ProbeMedia, "probe-media"),
        (RequestKind::ProbeUrl, "probe-url"),
        (RequestKind::AddBatch, "add-batch"),
        (RequestKind::QueueSave, "queue-save"),
        (RequestKind::ScheduleSave, "schedule-save"),
        (RequestKind::UpdateCheck, "update-check"),
        (RequestKind::UpdateInstall, "update-install"),
        (RequestKind::MediaToolInstall, "media-tool"),
        (RequestKind::EditDownload, "edit"),
        (RequestKind::Grabber, "grabber"),
        (RequestKind::CaptureConfirm, "capture"),
        (RequestKind::AddDownload, "add"),
        (RequestKind::Plain, "req"),
    ] {
        if let Some(after) = rest.strip_prefix(token).and_then(|r| r.strip_prefix('-')) {
            let mut parts = after.split('-');
            let seq = parts.next().and_then(|s| s.parse::<u64>().ok()).unwrap_or(0);
            return RequestOrigin { kind, seq };
        }
    }
    RequestOrigin::default()
}
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

fn category_slot(category: DownloadCategory) -> usize {
    match category {
        DownloadCategory::Videos => 0,
        DownloadCategory::Music => 1,
        DownloadCategory::Documents => 2,
        DownloadCategory::Programs => 3,
        DownloadCategory::Archives => 4,
        DownloadCategory::Other => 5,
    }
}

fn status_filter_matches(status: DownloadStatus, filter: StatusFilter) -> bool {
    match filter {
        StatusFilter::All => true,
        StatusFilter::Downloading => {
            matches!(
                status,
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
            )
        }
        StatusFilter::Waiting => matches!(status, DownloadStatus::Queued | DownloadStatus::Paused),
        StatusFilter::Completed => status == DownloadStatus::Completed,
        StatusFilter::Failed => {
            matches!(status, DownloadStatus::Failed | DownloadStatus::Cancelled)
        }
    }
}

fn status_slot(status: DownloadStatus) -> usize {
    match status {
        DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging => 1,
        DownloadStatus::Queued | DownloadStatus::Paused => 2,
        DownloadStatus::Completed => 3,
        DownloadStatus::Failed | DownloadStatus::Cancelled => 4,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FilterKey {
    rev: u64,
    query: String,
    section: SidebarSection,
    category: Option<DownloadCategory>,
    queue: Option<String>,
}

/// Cached O(N) derivations of the download library, rebuilt only when the library revision
/// or active filters change (not on every 5 Hz progress render). The filtered list stores
/// indices into `AppState::downloads`; rows are cloned as `Arc` handles at render time.
#[derive(Default)]
struct ViewCache {
    global_rev: u64,
    global_len: usize,
    status_global: [usize; 5],
    category_counts: [usize; 6],
    queue_counts: HashMap<String, usize>,
    unfinished: usize,
    finished: usize,
    queued: usize,
    index_rev: u64,
    index_by_id: HashMap<String, usize>,
    base_key: Option<FilterKey>,
    base_indices: Vec<usize>,
    scoped_status: [usize; 5],
    list_key: Option<(FilterKey, StatusFilter)>,
    filtered_indices: Vec<usize>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

const SPEED_HISTORY_LEN: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SidebarSection {
    #[default]
    All,
    Unfinished,
    Finished,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StatusFilter {
    #[default]
    All,
    Downloading,
    Waiting,
    Completed,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InspectorTab {
    #[default]
    Connections,
    Speed,
    Info,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AddModalTab {
    #[default]
    Single,
    Batch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SettingsTab {
    #[default]
    General,
    Appearance,
    Downloads,
    CategoryRules,
    Connection,
    SpeedAndQueues,
    BrowserIntegration,
    VideoAndStreams,
    Security,
    KeyboardShortcuts,
    About,
}

/// Editable, unsaved state of one category rule in the Settings editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryRuleDraft {
    /// `Some` when editing an existing rule; `None` for a new rule.
    pub editing_id: Option<String>,
    pub name: String,
    pub patterns: Vec<CategoryPattern>,
    pub match_all: bool,
    pub category: DownloadCategory,
    pub folder: String,
    pub enabled: bool,
}

impl CategoryRuleDraft {
    pub fn new() -> Self {
        Self {
            editing_id: None,
            name: String::new(),
            patterns: vec![CategoryPattern {
                field: CategoryPatternField::Url,
                pattern: String::new(),
            }],
            match_all: false,
            category: DownloadCategory::Other,
            folder: String::new(),
            enabled: true,
        }
    }

    pub fn from_rule(rule: &CategoryRule) -> Self {
        Self {
            editing_id: Some(rule.id.clone()),
            name: rule.name.clone(),
            patterns: rule.patterns.clone(),
            match_all: rule.match_all,
            category: rule.category,
            folder: rule
                .folder
                .as_ref()
                .map(|p| p.to_string_lossy().to_string())
                .unwrap_or_default(),
            enabled: rule.enabled,
        }
    }
}

static NEXT_RULE_ID: AtomicU64 = AtomicU64::new(1);

/// Generates a stable, collision-resistant rule id without a UUID dependency in the UI.
pub fn generate_category_rule_id() -> String {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    let seq = NEXT_RULE_ID.fetch_add(1, Ordering::Relaxed);
    format!("rule-{millis}-{seq}")
}

/// Maximum number of finished downloads the completion popup keeps queued.
pub const COMPLETION_QUEUE_MAX: usize = 5;
/// How long an in-app toast stays on screen.
pub const TOAST_TTL_MS: i64 = 4_000;
/// Maximum number of toasts stacked at once; older ones drop off the top.
pub const TOAST_STACK_MAX: usize = 3;

/// Why a toast is on screen: success and failure must not share one colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Info,
    Error,
}

/// One in-app toast. The shell reaps expired entries and stacks the live ones. Error toasts
/// keep the untranslated daemon text so a click can copy it (the message is only a summary).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub id: u64,
    pub kind: ToastKind,
    pub message: String,
    pub raw: Option<String>,
    pub expires_at_ms: i64,
}

/// Destructive edit-modal switches that must be confirmed before they are armed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditDestructiveAction {
    ClearCookies,
    ClearHeaders,
    ResetProgress,
}

/// What a queue deletion destroys, named in the confirm step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QueueDeleteImpact {
    /// Downloads that fall back to the `main` queue.
    pub downloads_to_main: usize,
    /// Schedule rules that target the queue and are dropped with it.
    pub schedules_removed: usize,
}

/// Details shown by the floating completion popup for the download that just finished.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionPopupData {
    pub id: String,
    pub filename: String,
    pub save_dir: std::path::PathBuf,
    pub size_bytes: u64,
    pub duration_secs: u64,
    pub avg_speed_bps: u64,
}

/// Daemon-reported aria2 JSON-RPC endpoint metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Aria2StatusView {
    pub enabled: bool,
    pub port: u16,
    pub endpoint: String,
    pub token_configured: bool,
    pub listening: bool,
    pub error: Option<String>,
    pub token: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Sha256VerifyState {
    Verifying,
    Verified(String),
    Mismatch { expected: String, actual: String },
    Computed(String),
    Error(String),
}

/// Central reactive GPUI entity holding all live daemon state and UI selection/modal state.
pub struct AppState {
    pub connected: bool,
    /// True once the first daemon snapshot has been applied; distinguishes "still connecting"
    /// from a genuinely empty library.
    pub has_snapshot: bool,
    /// The IPC loop could not open (or lost) the daemon pipe; shows the offline pane instead of
    /// pretending the library is empty or still connecting.
    pub daemon_unreachable: bool,
    /// Private so every membership/status/content mutation goes through a helper that bumps
    /// [`Self::downloads_rev`]; the view/index caches rely on that invariant.
    downloads: Vec<Arc<DownloadSnapshot>>,
    /// Bumped whenever the library membership, status, category, queue or searchable text
    /// changes; progress-only ticks do not bump it.
    pub downloads_rev: u64,
    view_cache: RefCell<ViewCache>,
    pub settings: AppSettings,
    pub bridge_info: Option<BridgeInfo>,
    pub global_speed_bps: u64,
    pub peak_speed_bps: u64,
    pub active_count: u32,
    pub speed_history: Arc<Vec<u64>>,

    // Queues & Scheduler (Phase 3/4)
    pub queues: Vec<DownloadQueue>,
    pub schedules: Vec<ScheduleRule>,
    pub selected_queue_filter: Option<String>,
    pub post_queue_countdown: Option<(PostQueueAction, u16)>,

    // Clipboard Monitor candidate prompt
    pub clipboard_candidate: Option<ClipboardUrlCandidate>,

    // Filters & search
    pub sidebar_section: SidebarSection,
    pub status_filter: StatusFilter,
    pub category_filter: Option<DownloadCategory>,
    pub search_query: String,

    // Selection & tabbed inspector
    pub selected_id: Option<String>,
    /// True only after the user picked a row (click or a keyboard move onto it). Filter
    /// re-pointing keeps the inspector in step but never re-arms the destructive actions.
    pub selection_explicit: bool,
    pub selected_details: Option<Arc<DownloadDetails>>,
    /// Row whose details were just cleared by a selection change; the shell requests a fresh
    /// `GetDownloadDetails` for it on the next state tick.
    pub pending_details_refresh: Option<String>,
    pub show_inspector: bool,
    pub inspector_tab: InspectorTab,
    pub sha256_verify: HashMap<String, Sha256VerifyState>,

    // Add Download modal (zero-click safe: never auto-probes on open)
    pub show_add_modal: bool,
    pub add_modal_tab: AddModalTab,
    pub pending_add: Option<PendingAddPayload>,
    pub add_url: String,
    pub add_filename: String,
    /// Browser filename hint, kept apart from the user-edited `add_filename`.
    pub add_filename_hint: String,
    /// Save folder for this add; pre-filled from Settings, editable, pickable.
    pub add_save_dir: String,
    /// Auto-filled default folder, so an untouched field can let daemon rules choose.
    pub add_save_dir_default: String,
    /// True once the user edited/retyped the folder field, even if it matches the auto-fill.
    pub add_save_dir_dirty: bool,
    /// `None` keeps the daemon's detected category.
    pub add_category: Option<DownloadCategory>,
    pub add_note: String,
    pub add_category_menu_open: bool,
    pub add_note_open: bool,
    /// Address currently in the Add-modal URL field (kept in sync by the shell's subscription).
    pub add_form_url: String,
    /// Address a ProbeUrl/ProbeMedia request was sent for; `None` when nothing is in flight.
    pub add_probe_for_url: Option<String>,
    /// Monotonic form generation; a probe reply from an older generation is dropped.
    pub add_probe_seq: u64,
    /// Bumped on every `reset_add_form`; the shell clears the lazily created text entities
    /// (URL, folder, file name, note, checksum, batch/import text) when it changes.
    pub add_form_epoch: u64,
    pub add_expected_sha256: String,
    pub add_client_profile: Option<String>,
    pub add_queue_id: Option<String>,
    pub add_connections: u8,
    pub add_start_immediately: bool,
    pub add_probing: bool,
    pub add_probe_result: Option<UrlProbeResult>,
    pub add_media_result: Option<MediaProbeResult>,
    pub add_selected_format_id: Option<String>,
    pub add_media_subtitles: bool,
    pub add_media_chapters: bool,
    pub add_media_sponsorblock: bool,
    pub add_media_accelerate_http: bool,
    pub add_error: Option<String>,
    /// Daemon rejection for the capture dialog (`ConfirmPendingAdd`), shown inline there.
    /// The local URL check covers syntax; this carries SSRF/DNS/length verdicts only the
    /// daemon can make, so a bad edit is never silently dropped.
    pub capture_error: Option<String>,
    /// A `ConfirmPendingAdd` is awaiting its Ack/Error; repeated Enter/click is ignored.
    pub capture_confirming: bool,
    /// A single-url AddDownload is awaiting its Ack/Error; repeated submit is ignored.
    pub add_submitting: bool,
    /// A batch/import AddBatchDownloads/ImportDownloads request is in flight.
    pub add_batch_submitting: bool,

    // Batch URL & Import/Export state
    pub batch_expanded_urls: Vec<String>,
    pub batch_export_text: Option<String>,
    pub batch_import_format: DownloadListFormat,

    // In-place edit modal
    pub show_edit_modal: bool,
    pub edit_id: Option<String>,
    pub edit_url: String,
    pub edit_headers: String,
    pub edit_user_agent: String,
    pub edit_referrer: String,
    pub edit_cookies: String,
    pub edit_clear_cookies: bool,
    pub edit_clear_headers: bool,
    pub edit_details_ready: bool,
    pub edit_details_requested: bool,
    pub edit_reset_progress: bool,
    pub edit_error: Option<String>,
    /// Destructive switch waiting for its inline confirm click.
    pub edit_confirm: Option<EditDestructiveAction>,
    pub edit_prefill_pending: bool,
    /// Profile-only edits requested from the inspector; consumed by the app shell IPC bridge.
    pub pending_profile_update: Option<(String, String)>,

    // Site Grabber modal
    pub show_grabber_modal: bool,
    pub grabber_scanning: bool,
    pub grabber_result: Option<SiteGrabResult>,
    pub grabber_selected_urls: BTreeSet<String>,
    pub grabber_max_depth: u8,
    pub grabber_max_pages: u16,
    pub grabber_same_domain: bool,
    pub grabber_error: Option<String>,

    // Queue & Scheduler modal
    pub show_queue_modal: bool,
    /// Queue id whose Delete was clicked once and is awaiting the inline confirm.
    pub queue_delete_confirm: Option<String>,
    /// Schedule id whose Delete was clicked once and is awaiting the inline confirm.
    pub schedule_delete_confirm: Option<String>,
    pub queue_save_submitting: bool,
    pub schedule_submitting: bool,
    /// Bumped to clear the lazily created queue name input (open/save).
    pub queue_name_epoch: u64,
    /// Bumped to clear the lazily created schedule start/stop inputs (open/add).
    pub sched_input_epoch: u64,
    pub queue_edit_max_concurrent: u8,
    pub queue_edit_post_action: PostQueueAction,
    pub sched_queue_id: String,
    pub sched_days_mask: u8,

    // Settings modal & toast
    pub show_settings: bool,
    pub settings_tab: SettingsTab,
    /// Active category-rule editor draft; `None` when the list is not editing.
    pub rule_editor: Option<CategoryRuleDraft>,
    /// Bumped whenever the editor opens or changes shape so inputs rebuild.
    pub rule_editor_epoch: u64,
    pub media_tools: Option<MediaToolsStatus>,
    pub aria2_status: Option<Aria2StatusView>,
    pub aria2_clear_confirm: bool,
    pub installing_tool: Option<MediaToolKind>,
    pub updating_extension: bool,
    pub update_info: Option<UpdateInfo>,
    pub checking_updates: bool,
    pub installing_update: bool,
    pub update_error: Option<String>,
    /// Stacked in-app toasts, oldest first.
    pub toasts: VecDeque<Toast>,
    pub next_toast_id: u64,
    pub focus_requested: bool,
    pub pending_notification: Option<(NotificationKind, String, String)>,
    /// Chime for the last completion/failure. Independent of `pending_notification`, which the
    /// completion card suppresses: the card replaces the toast, never the sound.
    pub pending_sound: Option<NotificationKind>,

    // Floating popups (B: progress, C: completion)
    /// User closed the progress popup for the current run; cleared when downloads go idle.
    pub progress_popup_dismissed: bool,
    /// 5 Hz phase for row/popup indeterminate animations. Driven by the shell timer instead of
    /// per-frame `with_animation`, so the root view is never re-rendered at display refresh.
    pub animation_phase: u32,
    /// Finished downloads waiting to be shown, oldest first (FIFO).
    pub completion_queue: VecDeque<CompletionPopupData>,
    /// First time each download id was seen running, used for the completion duration line.
    pub download_started_ms: HashMap<String, i64>,

    /// High-contrast system colors sampled by the shell's timer, so a scheme change while the
    /// window is idle still re-applies the gpui-component theme.
    pub system_colors: Option<crate::theme::SystemColors>,
    /// Stable focus handles for keyboard-reachable controls (never rebuilt per frame).
    pub controls: crate::a11y::ControlHandles,
}

impl Default for AppState {
    fn default() -> Self {
        let speed_history = Arc::new(vec![0u64; SPEED_HISTORY_LEN]);
        Self {
            connected: false,
            has_snapshot: false,
            daemon_unreachable: false,
            downloads: Vec::new(),
            downloads_rev: 0,
            view_cache: RefCell::new(ViewCache::default()),
            settings: AppSettings::default(),
            bridge_info: None,
            global_speed_bps: 0,
            peak_speed_bps: 0,
            active_count: 0,
            speed_history,
            queues: Vec::new(),
            schedules: Vec::new(),
            selected_queue_filter: None,
            post_queue_countdown: None,
            clipboard_candidate: None,
            sidebar_section: SidebarSection::All,
            status_filter: StatusFilter::All,
            category_filter: None,
            search_query: String::new(),
            selected_id: None,
            selection_explicit: false,
            selected_details: None,
            pending_details_refresh: None,
            show_inspector: true,
            inspector_tab: InspectorTab::Connections,
            sha256_verify: HashMap::new(),
            show_add_modal: false,
            add_modal_tab: AddModalTab::Single,
            pending_add: None,
            add_url: String::new(),
            add_filename: String::new(),
            add_filename_hint: String::new(),
            add_save_dir: String::new(),
            add_save_dir_default: String::new(),
            add_save_dir_dirty: false,
            add_category: None,
            add_note: String::new(),
            add_category_menu_open: false,
            add_note_open: false,
            add_form_url: String::new(),
            add_probe_for_url: None,
            add_probe_seq: 0,
            add_form_epoch: 0,
            add_expected_sha256: String::new(),
            add_client_profile: None,
            add_queue_id: None,
            add_connections: 8,
            add_start_immediately: true,
            add_probing: false,
            add_probe_result: None,
            add_media_result: None,
            add_selected_format_id: None,
            add_media_subtitles: false,
            add_media_chapters: false,
            add_media_sponsorblock: false,
            add_media_accelerate_http: false,
            add_error: None,
            capture_error: None,
            capture_confirming: false,
            add_submitting: false,
            add_batch_submitting: false,
            batch_expanded_urls: Vec::new(),
            batch_export_text: None,
            batch_import_format: DownloadListFormat::Txt,
            show_edit_modal: false,
            edit_id: None,
            edit_url: String::new(),
            edit_headers: String::new(),
            edit_user_agent: String::new(),
            edit_referrer: String::new(),
            edit_cookies: String::new(),
            edit_clear_cookies: false,
            edit_clear_headers: false,
            edit_details_ready: false,
            edit_details_requested: false,
            edit_reset_progress: false,
            edit_error: None,
            edit_confirm: None,
            edit_prefill_pending: false,
            pending_profile_update: None,
            show_grabber_modal: false,
            grabber_scanning: false,
            grabber_result: None,
            grabber_selected_urls: BTreeSet::new(),
            grabber_max_depth: 2,
            grabber_max_pages: 50,
            grabber_same_domain: true,
            grabber_error: None,
            show_queue_modal: false,
            queue_delete_confirm: None,
            schedule_delete_confirm: None,
            queue_save_submitting: false,
            schedule_submitting: false,
            queue_name_epoch: 0,
            sched_input_epoch: 0,
            queue_edit_max_concurrent: 3,
            queue_edit_post_action: PostQueueAction::None,
            sched_queue_id: "main".to_string(),
            sched_days_mask: 0b0111_1111,
            show_settings: false,
            settings_tab: SettingsTab::General,
            rule_editor: None,
            rule_editor_epoch: 0,
            media_tools: None,
            aria2_status: None,
            aria2_clear_confirm: false,
            installing_tool: None,
            updating_extension: false,
            update_info: None,
            checking_updates: false,
            installing_update: false,
            update_error: None,
            toasts: VecDeque::new(),
            next_toast_id: 0,
            focus_requested: false,
            pending_notification: None,
            pending_sound: None,
            progress_popup_dismissed: false,
            animation_phase: 0,
            completion_queue: VecDeque::new(),
            download_started_ms: HashMap::new(),
            system_colors: None,
            controls: crate::a11y::ControlHandles::default(),
        }
    }
}

impl AppState {
    /// Records that the IPC loop lost (or could not open) the daemon pipe.
    pub fn mark_disconnected(&mut self) {
        self.connected = false;
        self.daemon_unreachable = true;
        // A request awaited across the disconnect will never be answered: release every
        // submit guard so the dialogs are usable again once the pipe returns.
        self.add_submitting = false;
        self.add_batch_submitting = false;
        self.queue_save_submitting = false;
        self.schedule_submitting = false;
    }

    /// Read-only view of the library rows.
    pub fn downloads(&self) -> &[Arc<DownloadSnapshot>] {
        &self.downloads
    }

    /// True while any row draws a spinner or indeterminate fill, so the shell timer wakes at
    /// 5 Hz to advance [`Self::animation_phase`]. Only active statuses animate: Paused,
    /// Failed, Queued and Cancelled unknown-size rows keep the shell idle.
    pub fn needs_animation_tick(&self) -> bool {
        self.downloads.iter().any(|dl| match dl.status {
            DownloadStatus::Probing | DownloadStatus::Merging => true,
            DownloadStatus::Downloading => {
                crate::theme::progress_fraction(dl.downloaded_bytes, dl.total_bytes).is_none()
            }
            _ => false,
        })
    }

    /// Adds a row and bumps the revision the index/view caches key on.
    pub fn push_download(&mut self, dl: DownloadSnapshot) {
        self.downloads.push(Arc::new(dl));
        self.downloads_rev = self.downloads_rev.wrapping_add(1);
    }

    /// Replaces one row's snapshot and bumps the revision the caches key on.
    pub fn replace_download(&mut self, index: usize, snapshot: DownloadSnapshot) {
        if let Some(slot) = self.downloads.get_mut(index) {
            *slot = Arc::new(snapshot);
            self.downloads_rev = self.downloads_rev.wrapping_add(1);
        }
    }

    /// Replaces the whole library and bumps the revision the caches key on.
    pub fn set_downloads(&mut self, downloads: Vec<DownloadSnapshot>) {
        self.downloads = downloads.into_iter().map(Arc::new).collect();
        self.downloads_rev = self.downloads_rev.wrapping_add(1);
    }

    fn show_daemon_error(&mut self, message: String) {
        let loc = self.locale();
        let explanation = crate::errors::explain_error(&message, loc);
        self.push_error_toast(explanation.summary, Some(explanation.raw));
    }

    /// Any dialog is open: the window's controls behind it leave the tab order.
    pub fn modal_open(&self) -> bool {
        self.show_add_modal
            || self.show_edit_modal
            || self.show_grabber_modal
            || self.show_queue_modal
            || self.show_settings
    }

    pub fn locale(&self) -> Locale {
        resolve_locale(self.settings.locale)
    }

    /// Opens the rule editor for a new rule.
    pub fn open_new_category_rule(&mut self) {
        self.rule_editor = Some(CategoryRuleDraft::new());
        self.rule_editor_epoch = self.rule_editor_epoch.wrapping_add(1);
    }

    /// Opens the rule editor for an existing rule.
    pub fn open_category_rule(&mut self, rule: &CategoryRule) {
        self.rule_editor = Some(CategoryRuleDraft::from_rule(rule));
        self.rule_editor_epoch = self.rule_editor_epoch.wrapping_add(1);
    }

    pub fn close_category_rule_editor(&mut self) {
        self.rule_editor = None;
        self.rule_editor_epoch = self.rule_editor_epoch.wrapping_add(1);
    }

    /// Appends a pattern row to the open draft and rebuilds its inputs.
    pub fn add_category_rule_pattern(&mut self) {
        if let Some(draft) = self.rule_editor.as_mut() {
            draft.patterns.push(CategoryPattern {
                field: CategoryPatternField::Url,
                pattern: String::new(),
            });
            self.rule_editor_epoch = self.rule_editor_epoch.wrapping_add(1);
        }
    }

    /// Removes a pattern row from the open draft and rebuilds its inputs.
    pub fn remove_category_rule_pattern(&mut self, index: usize) {
        if let Some(draft) = self.rule_editor.as_mut()
            && index < draft.patterns.len()
        {
            draft.patterns.remove(index);
            self.rule_editor_epoch = self.rule_editor_epoch.wrapping_add(1);
        }
    }

    /// Remembered save folder for `category`, falling back to the global default download dir.
    pub fn capture_dir_for(&self, category: DownloadCategory) -> String {
        self.settings
            .category_dirs
            .get(category.as_str())
            .cloned()
            .unwrap_or_else(|| self.settings.default_download_dir.clone())
            .to_string_lossy()
            .to_string()
    }

    /// Browser capture-pending default for `category`: remembered folder only when it stays
    /// inside the default download root, otherwise the root (matching daemon containment).
    pub fn capture_dir_for_pending(&self, category: DownloadCategory) -> String {
        let root = &self.settings.default_download_dir;
        self.settings
            .category_dirs
            .get(category.as_str())
            .filter(|dir| path_within_root(dir, root))
            .unwrap_or(root)
            .to_string_lossy()
            .to_string()
    }

    /// Folder field edit tracking: any value differing from the auto-filled baseline marks it
    /// dirty and it stays dirty, so retyping the displayed default is still sent explicitly.
    pub fn on_add_save_dir_changed(&mut self, value: &str) {
        if value.trim() != self.add_save_dir_default.trim() {
            self.add_save_dir_dirty = true;
        }
        self.add_save_dir = value.to_string();
    }

    /// Category selection in the Add modal. Returns the new auto-filled folder when the field
    /// was untouched so the shell can update its input entity.
    pub fn select_add_category(&mut self, category: DownloadCategory) -> Option<String> {
        self.add_category = Some(category);
        self.add_category_menu_open = false;
        if self.add_save_dir_dirty {
            return None;
        }
        let next = self.capture_dir_for(category);
        self.add_save_dir = next.clone();
        self.add_save_dir_default = next.clone();
        Some(next)
    }

    /// Normalized search text; lowercased once per filter pass, never per row.
    fn normalized_query(&self) -> String {
        self.search_query.trim().to_lowercase()
    }

    /// True while `dl` passes the sidebar, status, category, queue and search filters.
    pub fn is_visible(&self, dl: &DownloadSnapshot) -> bool {
        self.passes_filters(dl, &self.normalized_query())
    }

    /// Non-status filters: sidebar section, category, queue and search query. Used both by
    /// the cached filtered list and the status-pill counts scoped to the active filters.
    fn passes_base_filters(&self, dl: &DownloadSnapshot, query: &str) -> bool {
        let section_ok = match self.sidebar_section {
            SidebarSection::All => true,
            SidebarSection::Unfinished => dl.status != DownloadStatus::Completed,
            SidebarSection::Finished => dl.status == DownloadStatus::Completed,
        };
        if !section_ok {
            return false;
        }
        if self.category_filter.is_some_and(|cat| dl.category != cat) {
            return false;
        }
        if self
            .selected_queue_filter
            .as_ref()
            .is_some_and(|qid| &dl.queue_id != qid)
        {
            return false;
        }
        query.is_empty()
            || dl.filename.to_lowercase().contains(query)
            || dl.url.to_lowercase().contains(query)
    }

    /// Filter predicate with the search query already normalized.
    fn passes_filters(&self, dl: &DownloadSnapshot, query: &str) -> bool {
        self.passes_base_filters(dl, query)
            && status_filter_matches(dl.status, self.status_filter)
    }

    /// The selection the user can actually see. Actions must resolve through this, never
    /// through `selected_id` alone: a filtered-out row must not be paused or removed.
    pub fn visible_selected(&self) -> Option<&DownloadSnapshot> {
        let id = self.selected_id.as_deref()?;
        self.downloads
            .iter()
            .find(|dl| dl.id == id && self.is_visible(dl))
            .map(|dl| dl.as_ref())
    }

    /// The row Space/Delete and the toolbar delete may act on: the user's explicit pick,
    /// still visible. A selection moved by a filter change is never a destructive target.
    pub fn removable_selected(&self) -> Option<&DownloadSnapshot> {
        if !self.selection_explicit {
            return None;
        }
        self.visible_selected()
    }

    pub fn has_removable_selection(&self) -> bool {
        self.removable_selected().is_some()
    }

    /// A user gesture on a row (click, or a keyboard move onto it) selects it and arms the
    /// destructive actions for exactly that row.
    pub fn select_download(&mut self, id: impl Into<String>) {
        self.selected_id = Some(id.into());
        self.selection_explicit = true;
        self.selected_details = None;
    }

    /// Re-points the selection to the first visible row (or clears it) after a filter,
    /// search or library change hid the previously selected row. The re-pointed row is not
    /// the user's pick, so the destructive actions stay disarmed until they pick one.
    /// Returns the id of the row the inspector was re-pointed to, when the selection moved:
    /// the caller can request fresh details for it (the previous row's details were cleared).
    pub fn reconcile_selection(&mut self) -> Option<String> {
        let query = self.normalized_query();
        let still_visible = self
            .selected_id
            .as_deref()
            .and_then(|id| self.downloads.iter().find(|dl| dl.id == id))
            .is_some_and(|dl| self.passes_filters(dl, &query));
        if still_visible {
            return None;
        }
        let next = self
            .downloads
            .iter()
            .find(|dl| self.passes_filters(dl, &query))
            .map(|dl| dl.id.clone());
        if next != self.selected_id {
            self.selected_id = next.clone();
            self.selection_explicit = false;
            self.selected_details = None;
            return next;
        }
        None
    }

    /// UI-driven selection reconciliation: a re-pointed row also queues a details refresh for
    /// the shell's next state tick.
    fn reconcile_selection_from_ui(&mut self) {
        if let Some(id) = self.reconcile_selection() {
            self.pending_details_refresh = Some(id);
        }
    }

    /// Applies a new search query and keeps the selection on a visible row.
    pub fn set_search_query(&mut self, query: String) {
        self.search_query = query;
        self.reconcile_selection_from_ui();
    }

    /// Applies a status-filter pill and keeps the selection on a visible row.
    pub fn set_status_filter(&mut self, filter: StatusFilter) {
        self.status_filter = filter;
        self.reconcile_selection_from_ui();
    }

    /// Applies a sidebar section (and resets the narrowing filters, as the sidebar always has)
    /// and keeps the selection on a visible row.
    pub fn select_section(&mut self, section: SidebarSection) {
        self.sidebar_section = section;
        self.category_filter = None;
        self.selected_queue_filter = None;
        self.status_filter = StatusFilter::All;
        self.reconcile_selection_from_ui();
    }

    /// Toggles a category filter and keeps the selection on a visible row.
    pub fn toggle_category_filter(&mut self, category: DownloadCategory) {
        self.category_filter = if self.category_filter == Some(category) {
            None
        } else {
            Some(category)
        };
        self.reconcile_selection_from_ui();
    }

    /// Toggles a queue filter and keeps the selection on a visible row.
    pub fn toggle_queue_filter(&mut self, queue_id: &str) {
        self.selected_queue_filter = if self.selected_queue_filter.as_deref() == Some(queue_id) {
            None
        } else {
            Some(queue_id.to_string())
        };
        self.reconcile_selection_from_ui();
    }

    /// Downloads the pause-all bulk action can act on.
    pub fn pauseable_count(&self) -> usize {
        self.downloads
            .iter()
            .filter(|dl| {
                matches!(
                    dl.status,
                    DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
                )
            })
            .count()
    }

    /// Downloads the resume-all bulk action can act on.
    pub fn resumable_count(&self) -> usize {
        self.downloads
            .iter()
            .filter(|dl| matches!(dl.status, DownloadStatus::Paused | DownloadStatus::Failed))
            .count()
    }

    /// Pushes an informational toast, de-duplicating an identical message that is still on
    /// screen and dropping the oldest entry when the stack is full.
    pub fn push_toast(&mut self, message: String) {
        self.push_toast_kind(ToastKind::Info, message, None);
    }

    /// A toast for something that worked (resumed all, copied a path, …): never red.
    pub fn push_success_toast(&mut self, message: String) {
        self.push_toast_kind(ToastKind::Success, message, None);
    }

    /// A failure toast. `raw` is the daemon's original text, copied when the toast is clicked,
    /// because `message` is only the user-facing summary.
    pub fn push_error_toast(&mut self, message: String, raw: Option<String>) {
        self.push_toast_kind(ToastKind::Error, message, raw);
    }

    fn push_toast_kind(&mut self, kind: ToastKind, message: String, raw: Option<String>) {
        if message.trim().is_empty() {
            return;
        }
        let now = now_ms();
        self.toasts.retain(|toast| toast.expires_at_ms > now);
        if self.toasts.iter().any(|toast| toast.message == message) {
            return;
        }
        while self.toasts.len() >= TOAST_STACK_MAX {
            self.toasts.pop_front();
        }
        self.next_toast_id = self.next_toast_id.wrapping_add(1);
        self.toasts.push_back(Toast {
            id: self.next_toast_id,
            kind,
            message,
            raw,
            expires_at_ms: now + TOAST_TTL_MS,
        });
    }

    /// Reaps expired toasts. Returns whether anything was removed.
    pub fn expire_toasts(&mut self) -> bool {
        let now = now_ms();
        let before = self.toasts.len();
        self.toasts.retain(|toast| toast.expires_at_ms > now);
        before != self.toasts.len()
    }

    pub fn dismiss_toast(&mut self, id: u64) {
        self.toasts.retain(|toast| toast.id != id);
    }

    /// Queues a finished download for the completion popup, keeping only the newest five.
    /// When the queue is full the *oldest card behind the visible one* is dropped, not the
    /// card the user is reading: index 0 is on screen and must not swap underneath them.
    pub fn enqueue_completion(&mut self, data: CompletionPopupData) {
        if self.completion_queue.len() >= COMPLETION_QUEUE_MAX {
            self.completion_queue.remove(1);
        }
        self.completion_queue.push_back(data);
    }

    /// The card currently on screen (the oldest queued completion).
    pub fn current_completion(&self) -> Option<&CompletionPopupData> {
        self.completion_queue.front()
    }

    /// Dismisses the shown card and advances to the next queued one.
    pub fn dismiss_completion(&mut self) {
        self.completion_queue.pop_front();
    }

    pub fn completion_visible(&self) -> bool {
        self.settings.completion_popup_enabled && !self.completion_queue.is_empty()
    }

    /// "Don't show again": the documented persisted meaning is a global opt-out.
    pub fn disable_completion_popup(&mut self) {
        self.settings.completion_popup_enabled = false;
        self.completion_queue.clear();
    }

    /// Clears every add-form field that could leak from a previous open (checksum, queue,
    /// profile, probe results, error, note, folder). The caller fills the URL afterwards.
    pub fn reset_add_form(&mut self, default_connections: u8, default_dir: String) {
        self.add_url.clear();
        self.add_filename.clear();
        self.add_filename_hint.clear();
        self.add_save_dir_default = default_dir.clone();
        self.add_save_dir = default_dir;
        self.add_save_dir_dirty = false;
        self.add_category = None;
        self.add_note.clear();
        self.add_category_menu_open = false;
        self.add_note_open = false;
        self.add_expected_sha256.clear();
        self.add_client_profile = None;
        self.add_queue_id = None;
        self.add_connections = default_connections;
        self.add_start_immediately = true;
        self.add_probing = false;
        self.add_probe_result = None;
        self.add_media_result = None;
        self.add_selected_format_id = None;
        self.add_media_subtitles = false;
        self.add_media_chapters = false;
        self.add_media_sponsorblock = false;
        self.add_media_accelerate_http = false;
        self.add_error = None;
        self.add_submitting = false;
        self.add_batch_submitting = false;
        self.add_form_url.clear();
        self.add_probe_for_url = None;
        // A probe from the previous session must never be applied to the new form.
        self.add_probe_seq = self.add_probe_seq.wrapping_add(1);
        self.batch_expanded_urls.clear();
        self.batch_export_text = None;
        self.add_form_epoch = self.add_form_epoch.wrapping_add(1);
    }

    /// Drops the capture dialog state (pending payload, inline error and in-flight claim).
    pub fn clear_pending_add(&mut self) -> Option<PendingAddPayload> {
        self.capture_confirming = false;
        self.capture_error = None;
        self.pending_add.take()
    }

    /// Claims the single in-flight `ConfirmPendingAdd` for the capture dialog. Returns false
    /// while a confirm is awaiting its Ack/Error so repeated Enter/click stays one command.
    pub fn begin_capture_confirm(&mut self) -> bool {
        if self.capture_confirming {
            return false;
        }
        self.capture_confirming = true;
        true
    }

    /// Called for every Add-modal URL edit. Probe/media results describe the address they were
    /// requested for, so changing the address drops them before a submit can use them, and
    /// invalidates any probe reply still in flight.
    pub fn on_add_url_edited(&mut self, url: &str) {
        let url = url.trim();
        if url == self.add_form_url {
            return;
        }
        self.add_form_url = url.to_string();
        self.add_probe_seq = self.add_probe_seq.wrapping_add(1);
        self.add_probe_for_url = None;
        self.add_probing = false;
        self.add_probe_result = None;
        self.add_media_result = None;
        self.add_selected_format_id = None;
        self.add_filename.clear();
        self.add_filename_hint.clear();
    }

    /// Records the address a probe/media request was sent for and returns its form generation.
    pub fn begin_probe(&mut self, url: &str) -> u64 {
        let url = url.trim().to_string();
        self.add_form_url = url.clone();
        self.add_probe_for_url = Some(url);
        self.add_probing = true;
        self.add_error = None;
        self.add_probe_seq = self.add_probe_seq.wrapping_add(1);
        self.add_probe_seq
    }

    /// Task kind for submitting `url`: media only when a media probe for this exact address
    /// answered and the form still holds that address; otherwise a plain HTTP download.
    pub fn add_task_kind(&self, url: &str) -> DownloadTaskKind {
        if self.add_media_result.is_some() && self.add_form_url.trim() == url.trim() {
            DownloadTaskKind::Media {
                format_id: self.add_selected_format_id.clone(),
                audio_format: None,
                audio_bitrate: None,
                subtitles: self.add_media_subtitles,
                chapters: self.add_media_chapters,
                sponsorblock: self.add_media_sponsorblock,
                accelerate_http: self.add_media_accelerate_http,
            }
        } else {
            DownloadTaskKind::Http
        }
    }

    /// First click on a destructive edit switch: arm its inline confirm step.
    /// Turning an already-armed switch back off is safe and needs no confirmation.
    pub fn request_edit_destructive(&mut self, action: EditDestructiveAction) {
        let already_on = match action {
            EditDestructiveAction::ClearCookies => self.edit_clear_cookies,
            EditDestructiveAction::ClearHeaders => self.edit_clear_headers,
            EditDestructiveAction::ResetProgress => self.edit_reset_progress,
        };
        if already_on {
            match action {
                EditDestructiveAction::ClearCookies => self.edit_clear_cookies = false,
                EditDestructiveAction::ClearHeaders => self.edit_clear_headers = false,
                EditDestructiveAction::ResetProgress => self.edit_reset_progress = false,
            }
            if self.edit_confirm == Some(action) {
                self.edit_confirm = None;
            }
            return;
        }
        self.edit_confirm = Some(action);
    }

    /// Second click: applies the armed destructive switch. Returns whether it was armed.
    pub fn confirm_edit_destructive(&mut self, action: EditDestructiveAction) -> bool {
        if self.edit_confirm != Some(action) {
            return false;
        }
        match action {
            EditDestructiveAction::ClearCookies => self.edit_clear_cookies = true,
            EditDestructiveAction::ClearHeaders => self.edit_clear_headers = true,
            EditDestructiveAction::ResetProgress => self.edit_reset_progress = true,
        }
        self.edit_confirm = None;
        true
    }

    pub fn cancel_edit_destructive(&mut self) {
        self.edit_confirm = None;
    }

    /// First click on a queue's Delete: remember the target so the row can show its confirm.
    pub fn request_queue_delete(&mut self, queue_id: &str) {
        self.queue_delete_confirm = Some(queue_id.to_string());
    }

    pub fn cancel_queue_delete(&mut self) {
        self.queue_delete_confirm = None;
    }

    /// Replaces the queue list and drops a queue filter whose queue disappeared (a deleted
    /// queue must not leave the library filtered to an empty, unselectable queue).
    pub fn set_queues(&mut self, queues: Vec<DownloadQueue>) {
        self.queues = queues;
        if let Some(selected) = &self.selected_queue_filter
            && !self.queues.iter().any(|q| &q.id == selected)
        {
            self.selected_queue_filter = None;
            self.reconcile_selection_from_ui();
        }
    }

    /// Opens the queue modal from every entry point (toolbar, sidebar) while disarming any
    /// pending delete, so an armed confirm can never return with a freshly opened modal.
    pub fn open_queue_modal(&mut self) {
        self.show_queue_modal = true;
        self.cancel_queue_delete();
        self.cancel_schedule_delete();
        self.queue_save_submitting = false;
        self.schedule_submitting = false;
        // A fresh open starts from clean inputs and default editor state.
        self.queue_edit_max_concurrent = 3;
        self.queue_edit_post_action = PostQueueAction::None;
        self.sched_queue_id = "main".to_string();
        self.sched_days_mask = 0b0111_1111;
        self.queue_name_epoch = self.queue_name_epoch.wrapping_add(1);
        self.sched_input_epoch = self.sched_input_epoch.wrapping_add(1);
    }

    /// First click on a schedule's Delete arms its inline confirm.
    pub fn request_schedule_delete(&mut self, schedule_id: &str) {
        self.schedule_delete_confirm = Some(schedule_id.to_string());
    }

    pub fn cancel_schedule_delete(&mut self) {
        self.schedule_delete_confirm = None;
    }

    /// Tray "Settings…" or `Ctrl+,`: one modal at a time, with no armed destructive confirm
    /// carried over from the dialog it replaces.
    pub fn open_settings(&mut self) {
        self.show_add_modal = false;
        self.show_edit_modal = false;
        self.show_grabber_modal = false;
        self.show_queue_modal = false;
        self.cancel_edit_destructive();
        self.cancel_queue_delete();
        self.cancel_schedule_delete();
        self.aria2_clear_confirm = false;
        self.show_settings = true;
    }

    /// Closes Settings and disarms any inline confirm it owned, so reopening it never shows
    /// the previous session's armed "clear token" state.
    pub fn close_settings(&mut self) {
        self.show_settings = false;
        self.aria2_clear_confirm = false;
    }

    /// `Esc` with an armed inline confirm disarms it and keeps the modal open. Returns whether
    /// a confirm was armed, so the caller closes the modal only when nothing was pending.
    pub fn dismiss_armed_confirm(&mut self) -> bool {
        let edit = self.edit_confirm.take().is_some();
        let queue = self.queue_delete_confirm.take().is_some();
        let schedule = self.schedule_delete_confirm.take().is_some();
        let aria2 = std::mem::take(&mut self.aria2_clear_confirm);
        edit || queue || schedule || aria2
    }

    /// What deleting `queue_id` costs, so the confirm can name it.
    pub fn queue_delete_impact(&self, queue_id: &str) -> QueueDeleteImpact {
        QueueDeleteImpact {
            downloads_to_main: self
                .downloads
                .iter()
                .filter(|dl| dl.queue_id == queue_id)
                .count(),
            schedules_removed: self
                .schedules
                .iter()
                .filter(|schedule| schedule.queue_id == queue_id)
                .count(),
        }
    }

    pub fn apply_snapshot(&mut self, snap: DaemonSnapshot) -> Option<String> {
        self.connected = true;
        self.has_snapshot = true;
        self.daemon_unreachable = false;
        self.set_downloads(snap.downloads);
        self.settings = snap.settings;
        self.global_speed_bps = snap.global_speed_bps;
        self.active_count = snap.active_count;
        if snap.active_count == 0 {
            // A new run re-arms the progress popup the user closed for the previous run.
            self.progress_popup_dismissed = false;
        }
        let now = now_ms();
        for dl in &self.downloads {
            if matches!(
                dl.status,
                DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Queued
            ) {
                self.download_started_ms.entry(dl.id.clone()).or_insert(now);
            }
        }
        // O(H + N) live-id set instead of an O(H × N) scan per id on every snapshot.
        let live: HashSet<&str> = self.downloads.iter().map(|d| d.id.as_str()).collect();
        self.download_started_ms
            .retain(|id, _| live.contains(id.as_str()));
        if !snap.queues.is_empty() {
            self.set_queues(snap.queues);
        }
        self.schedules = snap.schedules;
        self.push_speed_sample(snap.global_speed_bps);
        if self.selected_id.is_none() {
            // The library auto-selects its first visible row for the inspector; that is not a
            // user pick, so Space/Delete stay disarmed until a row is clicked.
            self.selected_id = self
                .downloads
                .iter()
                .find(|dl| self.is_visible(dl))
                .map(|dl| dl.id.clone());
            self.selection_explicit = false;
        }
        // Any re-pointed selection is returned below as a details refresh for the daemon loop.
        self.reconcile_selection();
        if let Some(sel_id) = self.selected_id.clone() {
            if let Some(index) = self.download_index(&sel_id) {
                let dl = self.downloads[index].clone();
                if let Some(det) = &mut self.selected_details
                    && det.snapshot.id == sel_id
                {
                    let status_changed = det.snapshot.status != dl.status;
                    Arc::make_mut(det).snapshot = (*dl).clone();
                    if status_changed {
                        return Some(sel_id);
                    }
                } else {
                    self.selected_details = None;
                    return Some(sel_id);
                }
            } else {
                self.selected_id = self
                    .downloads
                    .iter()
                    .find(|dl| self.is_visible(dl))
                    .map(|dl| dl.id.clone());
                self.selection_explicit = false;
                self.selected_details = None;
                return self.selected_id.clone();
            }
        }
        None
    }

    pub fn apply_event(&mut self, event: DaemonEvent) -> EventFollowUp {
        let mut follow_up = EventFollowUp::default();
        match event {
            DaemonEvent::Snapshot(snap) => {
                follow_up.refresh_details_id = self.apply_snapshot(snap);
            }
            DaemonEvent::ProgressBatch {
                items,
                global_speed_bps,
            } => {
                self.global_speed_bps = global_speed_bps;
                self.push_speed_sample(global_speed_bps);
                self.ensure_index_map();
                for tick in items {
                    let Some(index) = self.download_index(&tick.id) else {
                        continue;
                    };
                    {
                        // Check completion before `Arc::make_mut`, so a stale tick for a completed
                        // row never clones its snapshot just to discard the update.
                        if self.downloads[index].status == DownloadStatus::Completed {
                            continue;
                        }
                        let dl = Arc::make_mut(&mut self.downloads[index]);
                        dl.downloaded_bytes = tick.downloaded_bytes;
                        if tick.total_bytes.is_some() {
                            dl.total_bytes = tick.total_bytes;
                        }
                        dl.speed_bps = tick.speed_bps;
                        dl.eta_secs = tick.eta_secs;
                        dl.segments = tick.segments;
                    }
                    if let Some(det) = &mut self.selected_details
                        && det.snapshot.id == tick.id
                    {
                        // Update in place through the Arc (unique in the common case), copying
                        // only the progress fields from the already-updated row.
                        let src = &self.downloads[index];
                        let det = Arc::make_mut(det);
                        det.snapshot.downloaded_bytes = src.downloaded_bytes;
                        det.snapshot.total_bytes = src.total_bytes;
                        det.snapshot.speed_bps = src.speed_bps;
                        det.snapshot.eta_secs = src.eta_secs;
                        det.snapshot.segments = src.segments.clone();
                    }
                }
            }
            DaemonEvent::DownloadUpdated { id } => {
                self.downloads_rev = self.downloads_rev.wrapping_add(1);
                if self.edit_id.as_deref() == Some(id.as_str()) {
                    self.show_edit_modal = false;
                    self.edit_error = None;
                }
                if self.selected_id.as_deref() == Some(id.as_str()) {
                    self.selected_details = None;
                    follow_up.refresh_details_id = Some(id);
                }
            }
            DaemonEvent::StatusChanged { id, status, error } => {
                let mut filename_for_notify = None;
                let mut status_changed = false;
                let mut completed = None;
                if matches!(
                    status,
                    DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Queued
                ) {
                    self.download_started_ms
                        .entry(id.clone())
                        .or_insert_with(now_ms);
                }
                let status_index = self.download_index(&id);
                if let Some(index) = status_index {
                    let dl = Arc::make_mut(&mut self.downloads[index]);
                    let prev_status = dl.status;
                    status_changed = prev_status != status;
                    dl.status = status;
                    dl.error = error.clone();
                    if status != DownloadStatus::Downloading {
                        dl.speed_bps = 0;
                        dl.eta_secs = None;
                        dl.allocating_bytes = None;
                    }
                    if status == DownloadStatus::Completed {
                        if let Some(total) = dl.total_bytes {
                            dl.downloaded_bytes = dl.downloaded_bytes.max(total);
                        }
                        for seg in &mut dl.segments {
                            let seg_len = if dl.total_bytes == Some(0) {
                                0
                            } else {
                                seg.end.saturating_sub(seg.start) + 1
                            };
                            seg.downloaded = seg.downloaded.max(seg_len);
                            seg.state = SegmentState::Done;
                        }
                    }
                    if let Some(det) = &mut self.selected_details
                        && det.snapshot.id == id
                    {
                        Arc::make_mut(det).snapshot = dl.clone();
                    }
                    if status_changed {
                        if status == DownloadStatus::Completed {
                            filename_for_notify = Some(dl.filename.clone());
                            let started = self
                                .download_started_ms
                                .get(&id)
                                .copied()
                                .unwrap_or(dl.created_at_ms);
                            let duration_ms = (now_ms() - started).max(1000) as u64;
                            let size = dl.total_bytes.unwrap_or(dl.downloaded_bytes);
                            completed = Some(CompletionPopupData {
                                id: id.clone(),
                                filename: dl.filename.clone(),
                                save_dir: dl.save_dir.clone(),
                                size_bytes: size,
                                duration_secs: (duration_ms + 999) / 1000,
                                avg_speed_bps: size.saturating_mul(1000) / duration_ms,
                            });
                        } else if status == DownloadStatus::Failed {
                            filename_for_notify = Some(dl.filename.clone());
                        }
                    }
                }
                if status_index.is_some() {
                    self.downloads_rev = self.downloads_rev.wrapping_add(1);
                }
                // Keep the start time while the download is still running (Downloading →
                // Merging → Completed); only a terminal or paused status ends this run.
                if matches!(
                    status,
                    DownloadStatus::Completed
                        | DownloadStatus::Failed
                        | DownloadStatus::Cancelled
                        | DownloadStatus::Paused
                ) {
                    self.download_started_ms.remove(&id);
                }
                if status_changed
                    && self.selected_id.as_deref() == Some(id.as_str())
                    && matches!(
                        status,
                        DownloadStatus::Completed
                            | DownloadStatus::Failed
                            | DownloadStatus::Downloading
                    )
                {
                    follow_up.refresh_details_id = Some(id);
                }
                let completion_popup_shown =
                    completed.is_some() && self.settings.completion_popup_enabled;
                if let Some(data) = completed
                    && self.settings.completion_popup_enabled
                {
                    // FIFO: the first finished download is shown first; dismiss advances.
                    self.enqueue_completion(data);
                }
                if filename_for_notify.is_some() {
                    self.pending_sound = match status {
                        DownloadStatus::Completed => Some(NotificationKind::Completed),
                        DownloadStatus::Failed => Some(NotificationKind::Failed),
                        _ => self.pending_sound,
                    };
                }
                if let Some(fname) = filename_for_notify {
                    let loc = self.locale();
                    if status == DownloadStatus::Completed {
                        // One surface per event: the floating completion popup replaces the
                        // in-app toast for a successful download.
                        if !completion_popup_shown {
                            self.pending_notification = Some((
                                NotificationKind::Completed,
                                tr(loc, TextKey::StatusCompleted).to_string(),
                                fname,
                            ));
                        }
                    }
                    // A failure already surfaces as the in-app error toast from the daemon's
                    // `ToastError` event; the OS balloon would be a duplicate surface.
                }
                self.recompute_counts();
                if let Some(next_id) = self.reconcile_selection() {
                    follow_up.refresh_details_id = Some(next_id);
                }
            }
            DaemonEvent::SettingsUpdated(settings) => {
                self.settings = settings;
            }
            DaemonEvent::OpenSettings => {
                self.focus_requested = true;
                self.open_settings();
            }
            DaemonEvent::FocusWindow { pending_add_id } => {
                self.focus_requested = true;
                follow_up.pending_add_id = pending_add_id;
            }
            DaemonEvent::ToastError { message } => {
                let loc = self.locale();
                let explanation = crate::errors::explain_error(&message, loc);
                self.push_error_toast(explanation.summary, Some(explanation.raw));
            }
            DaemonEvent::PostQueueCountdown {
                action,
                seconds_remaining,
            } => {
                if seconds_remaining == 0 || action == PostQueueAction::None {
                    self.post_queue_countdown = None;
                } else {
                    self.post_queue_countdown = Some((action, seconds_remaining));
                }
            }
            DaemonEvent::QueuesUpdated { queues } => {
                self.set_queues(queues);
            }
            DaemonEvent::SchedulesUpdated { schedules } => {
                self.schedules = schedules;
                if self
                    .schedule_delete_confirm
                    .as_deref()
                    .is_some_and(|id| !self.schedules.iter().any(|s| s.id == id))
                {
                    self.schedule_delete_confirm = None;
                }
            }
            DaemonEvent::ClipboardUrlDetected { candidate } => {
                self.clipboard_candidate = Some(candidate);
            }
            DaemonEvent::UpdateAvailable(info) => {
                let loc = self.locale();
                self.push_toast(format!(
                    "{} Magic Down v{}",
                    tr(loc, TextKey::UpdateAvailablePrefix),
                    info.latest_version
                ));
                self.update_info = Some(info);
                self.update_error = None;
            }
        }
        follow_up
    }

    pub fn apply_rpc_result(&mut self, request_id: &str, result: RpcResult) -> EventFollowUp {
        let mut follow_up = EventFollowUp::default();
        let origin = origin_of_request_id(request_id);
        match result {
            RpcResult::Snapshot(snap) => {
                follow_up.refresh_details_id = self.apply_snapshot(snap);
            }
            RpcResult::Settings(settings) => self.settings = settings,
            RpcResult::BridgeInfo(info) => self.bridge_info = Some(info),
            RpcResult::DownloadDetails(details) => {
                if let Some(index) = self.download_index(&details.snapshot.id)
                    && (details.snapshot.status == DownloadStatus::Completed
                        || details.snapshot.updated_at_ms
                            >= self.downloads[index].updated_at_ms)
                {
                    self.replace_download(index, details.snapshot.clone());
                }
                if self.show_edit_modal
                    && self.edit_id.as_deref() == Some(details.snapshot.id.as_str())
                    && !self.edit_details_ready
                {
                    self.edit_details_ready = true;
                    // The first open-time prefill may have already taken `edit_url`; restore it
                    // from the canonical snapshot so the late details prefill keeps the URL.
                    self.edit_url = details.snapshot.url.clone();
                    self.edit_user_agent = details.user_agent.clone().unwrap_or_default();
                    self.edit_referrer = details.referrer.clone().unwrap_or_default();
                    self.edit_headers = details
                        .redacted_headers
                        .iter()
                        .filter(|(k, _)| {
                            let k = k.to_ascii_lowercase();
                            k != "user-agent" && k != "referer" && k != "cookie"
                        })
                        .map(|(k, v)| format!("{k}: {v}"))
                        .collect::<Vec<_>>()
                        .join("; ");
                    self.edit_prefill_pending = true;
                }
                if self.selected_id.as_deref() == Some(details.snapshot.id.as_str()) {
                    self.selected_details = Some(Arc::new(details));
                }
            }
            RpcResult::ProbeUrlResult(res) => {
                // Only the latest probe for the address the form still holds may apply; a
                // reply for an address the user replaced is dropped.
                if origin.kind == RequestKind::ProbeUrl && origin.seq == self.add_probe_seq {
                    self.add_probing = false;
                    self.add_probe_for_url = None;
                    if self.add_filename.is_empty() {
                        self.add_filename = res.filename.clone();
                    }
                    self.add_probe_result = Some(res);
                    self.add_error = None;
                }
            }
            RpcResult::ProbeMediaResult(res) => {
                if origin.kind == RequestKind::ProbeMedia && origin.seq == self.add_probe_seq {
                    self.add_probing = false;
                    self.add_probe_for_url = None;
                    self.add_selected_format_id =
                        res.formats.first().map(|f| f.format_id.clone());
                    self.add_media_result = Some(res);
                    self.add_error = None;
                }
            }
            RpcResult::Aria2Status {
                enabled,
                port,
                endpoint,
                token_configured,
                listening,
                error,
                token,
            } => {
                self.aria2_status = Some(Aria2StatusView {
                    enabled,
                    port,
                    endpoint,
                    token_configured,
                    listening,
                    error,
                    token,
                });
                self.aria2_clear_confirm = false;
            }
            RpcResult::MediaToolsStatus(status) => {
                if let Some(tool) = self.installing_tool.take() {
                    let loc = self.locale();
                    let label = match tool {
                        MediaToolKind::YtDlp => "yt-dlp.exe",
                        MediaToolKind::Ffmpeg => "ffmpeg.exe",
                        MediaToolKind::Deno => "deno.exe",
                    };
                    self.push_toast(format!("{label} {}", tr(loc, TextKey::ToolInstalledSuffix)));
                }
                self.media_tools = Some(status);
            }
            RpcResult::PendingAdd(payload) => {
                self.capture_error = None;
                self.capture_confirming = false;
                self.add_url = payload.url.clone();
                let resolved_dir = if payload.save_dir.as_os_str().is_empty() {
                    self.capture_dir_for_pending(payload.category)
                } else {
                    payload.save_dir.to_string_lossy().to_string()
                };
                self.add_save_dir = resolved_dir.clone();
                self.add_save_dir_default = resolved_dir;
                self.add_save_dir_dirty = false;
                self.add_category = Some(payload.category);
                self.add_filename = payload.filename_hint.clone().unwrap_or_default();
                self.add_filename_hint = payload.filename_hint.clone().unwrap_or_default();
                self.add_connections = self.settings.default_connections;
                self.add_start_immediately = true;
                self.add_probe_result = None;
                self.add_media_result = None;
                self.add_error = None;
                self.pending_add = Some(payload);
            }
            RpcResult::AddDownloadAck { .. } => match origin.kind {
                // The capture dialog confirmed its pending add: close only the capture flow
                // and leave any open in-app Add form exactly as the user left it.
                RequestKind::CaptureConfirm => {
                    self.clear_pending_add();
                }
                // The in-app Add form succeeded: close and reset it, never the capture popup.
                RequestKind::AddDownload => {
                    self.add_submitting = false;
                    self.show_add_modal = false;
                    self.add_url.clear();
                    self.add_filename.clear();
                    self.add_filename_hint.clear();
                    self.add_note.clear();
                    self.add_expected_sha256.clear();
                    self.add_probe_result = None;
                    self.add_media_result = None;
                    self.add_probe_for_url = None;
                    self.add_error = None;
                }
                // Untagged ack (older paths): keep the historical reset of both surfaces.
                RequestKind::Plain => {
                    self.add_submitting = false;
                    self.show_add_modal = false;
                    self.clear_pending_add();
                    self.add_url.clear();
                    self.add_filename.clear();
                    self.add_filename_hint.clear();
                    self.add_note.clear();
                    self.add_expected_sha256.clear();
                    self.add_probe_result = None;
                    self.add_media_result = None;
                    self.add_probe_for_url = None;
                    self.add_error = None;
                }
                // An ack for another request kind never touches the Add modal.
                _ => {}
            },
            RpcResult::Error { code, message } => match origin.kind {
                RequestKind::CaptureConfirm => {
                    self.capture_confirming = false;
                    if self.pending_add.is_some() {
                        self.capture_error = Some(message);
                    } else {
                        let loc = self.locale();
                        let explanation = crate::errors::explain_error(&message, loc);
                        self.push_error_toast(explanation.summary, Some(explanation.raw));
                    }
                }
                RequestKind::AddDownload => {
                    self.add_submitting = false;
                    if self.show_add_modal {
                        self.add_error = Some(message);
                    } else {
                        let loc = self.locale();
                        let explanation = crate::errors::explain_error(&message, loc);
                        self.push_error_toast(explanation.summary, Some(explanation.raw));
                    }
                }
                RequestKind::ProbeUrl | RequestKind::ProbeMedia => {
                    // A late failure for an address the user already replaced is dropped.
                    if origin.seq == self.add_probe_seq {
                        self.add_probing = false;
                        self.add_probe_for_url = None;
                        self.add_error = Some(message);
                    }
                }
                RequestKind::AddBatch => {
                    self.add_batch_submitting = false;
                    if self.show_add_modal {
                        self.add_error = Some(message);
                    } else if self.show_grabber_modal {
                        self.grabber_error = Some(message);
                    } else {
                        self.show_daemon_error(message);
                    }
                }
                RequestKind::QueueSave => {
                    self.queue_save_submitting = false;
                    self.show_daemon_error(message);
                }
                RequestKind::ScheduleSave => {
                    self.schedule_submitting = false;
                    self.show_daemon_error(message);
                }
                RequestKind::Grabber => {
                    self.grabber_scanning = false;
                    if self.show_grabber_modal {
                        self.grabber_error = Some(message);
                    } else {
                        self.show_daemon_error(message);
                    }
                }
                RequestKind::MediaToolInstall => {
                    self.installing_tool = None;
                    self.show_daemon_error(message);
                }
                RequestKind::UpdateCheck => {
                    self.checking_updates = false;
                    if code.starts_with("update_") {
                        self.update_error = Some(message);
                    } else {
                        self.show_daemon_error(message);
                    }
                }
                RequestKind::UpdateInstall => {
                    self.installing_update = false;
                    if code.starts_with("update_") {
                        self.update_error = Some(message);
                    } else {
                        self.show_daemon_error(message);
                    }
                }
                RequestKind::EditDownload => {
                    if self.show_edit_modal {
                        self.edit_error = Some(message);
                    } else {
                        self.show_daemon_error(message);
                    }
                }
                RequestKind::Plain => {
                    // Uncorrelated command failure: never clear another command's in-flight
                    // guard, only surface the message on the open surface (or a toast).
                    if code.starts_with("update_") {
                        self.update_error = Some(message);
                    } else if self.show_edit_modal {
                        self.edit_error = Some(message);
                    } else if self.show_add_modal {
                        self.add_error = Some(message);
                    } else if self.show_grabber_modal {
                        self.grabber_error = Some(message);
                    } else if self.pending_add.is_some() {
                        self.capture_error = Some(message);
                    } else {
                        self.show_daemon_error(message);
                    }
                }
            },
            RpcResult::NativeMessagingRepaired { browsers, .. } => {
                let loc = self.locale();
                self.push_toast(format!(
                    "{} {}",
                    tr(loc, TextKey::NmhRepairedPrefix),
                    browsers.join(", ")
                ));
            }
            RpcResult::Queues { queues } => {
                // Only the UpsertQueue reply completes a save: a GetQueues reply arriving while
                // a save is in flight must not clear the typed queue name or its guard.
                let was_submitting = origin.kind == RequestKind::QueueSave
                    && std::mem::take(&mut self.queue_save_submitting);
                self.set_queues(queues);
                if was_submitting {
                    // Clear the submitted name and return the editor to defaults.
                    self.queue_name_epoch = self.queue_name_epoch.wrapping_add(1);
                    self.queue_edit_max_concurrent = 3;
                    self.queue_edit_post_action = PostQueueAction::None;
                }
            }
            RpcResult::Schedules { schedules } => {
                self.schedules = schedules;
                if origin.kind == RequestKind::ScheduleSave
                    && std::mem::take(&mut self.schedule_submitting)
                {
                    self.sched_input_epoch = self.sched_input_epoch.wrapping_add(1);
                    self.sched_days_mask = 0b0111_1111;
                }
                if self
                    .schedule_delete_confirm
                    .as_deref()
                    .is_some_and(|id| !self.schedules.iter().any(|s| s.id == id))
                {
                    self.schedule_delete_confirm = None;
                }
            }
            RpcResult::BatchExpanded { urls } => {
                self.batch_expanded_urls = urls;
                self.add_error = None;
            }
            RpcResult::BatchAdded {
                download_ids,
                failed,
            } => {
                let loc = self.locale();
                self.add_batch_submitting = false;
                self.show_add_modal = false;
                self.show_grabber_modal = false;
                self.batch_expanded_urls.clear();
                if failed.is_empty() {
                    self.push_toast(format!(
                        "{} {}",
                        tr(loc, TextKey::QueuedDownloadsPrefix),
                        download_ids.len()
                    ));
                } else {
                    self.push_toast(format!(
                        "{} {}, {} {}",
                        tr(loc, TextKey::QueuedDownloadsPrefix),
                        download_ids.len(),
                        failed.len(),
                        tr(loc, TextKey::QueuedFailedSuffix)
                    ));
                }
            }
            RpcResult::ExportedDownloads { content, count, .. } => {
                let loc = self.locale();
                self.batch_export_text = Some(content);
                self.push_toast(format!(
                    "{} {count}",
                    tr(loc, TextKey::ExportedDownloadsPrefix)
                ));
            }
            RpcResult::SiteGrabResult(res) => {
                self.grabber_scanning = false;
                self.grabber_error = None;
                self.grabber_selected_urls = res.items.iter().map(|i| i.url.clone()).collect();
                self.grabber_result = Some(res);
            }
            RpcResult::ClipboardMatch { candidate } => {
                if let Some(c) = candidate {
                    self.clipboard_candidate = Some(c);
                }
            }
            RpcResult::UpdateCheck(info) => {
                self.checking_updates = false;
                self.update_error = None;
                self.update_info = Some(info);
            }
            RpcResult::UpdateInstallStarted(res) => {
                let loc = self.locale();
                self.installing_update = false;
                self.update_error = None;
                self.push_toast(format!(
                    "{} v{}",
                    tr(loc, TextKey::UpdateVerifiedLaunchedPrefix),
                    res.version
                ));
            }
            RpcResult::Ok => {}
        }
        follow_up
    }

    fn base_filter_key(&self) -> FilterKey {
        FilterKey {
            rev: self.downloads_rev,
            query: self.normalized_query(),
            section: self.sidebar_section,
            category: self.category_filter,
            queue: self.selected_queue_filter.clone(),
        }
    }

    /// Cached indices of the rows visible under every active filter, in library order.
    pub fn filtered_indices(&self) -> Vec<usize> {
        let base_key = self.ensure_base_filter_cache();
        let list_key = (base_key, self.status_filter);
        {
            let cache = self.view_cache.borrow();
            if cache.list_key.as_ref() == Some(&list_key) {
                return cache.filtered_indices.clone();
            }
        }
        let mut cache = self.view_cache.borrow_mut();
        let indices: Vec<usize> = cache
            .base_indices
            .iter()
            .copied()
            .filter(|&index| status_filter_matches(self.downloads[index].status, self.status_filter))
            .collect();
        cache.filtered_indices = indices.clone();
        cache.list_key = Some(list_key);
        indices
    }

    /// Visible rows as cheap `Arc` snapshot handles; the cached filter pass is reused across
    /// ticks until the library revision or a filter changes.
    pub fn filtered_downloads(&self) -> Vec<Arc<DownloadSnapshot>> {
        self.filtered_indices()
            .into_iter()
            .map(|index| self.downloads[index].clone())
            .collect()
    }

    /// Rebuilds the base (non-status) filter cache when the library revision or a base filter
    /// moved, and returns the base key the cache now holds.
    fn ensure_base_filter_cache(&self) -> FilterKey {
        let base_key = self.base_filter_key();
        if self
            .view_cache
            .borrow()
            .base_key
            .as_ref()
            .is_some_and(|cached| cached == &base_key)
        {
            return base_key;
        }
        let mut cache = self.view_cache.borrow_mut();
        let mut indices = Vec::new();
        let mut counts = [0usize; 5];
        for (index, dl) in self.downloads.iter().enumerate() {
            if self.passes_base_filters(dl, &base_key.query) {
                indices.push(index);
                counts[0] += 1;
                counts[status_slot(dl.status)] += 1;
            }
        }
        cache.base_indices = indices;
        cache.scoped_status = counts;
        cache.base_key = Some(base_key.clone());
        cache.list_key = None;
        base_key
    }

    /// Status-pill count scoped to the active section/category/queue/search filters (visible
    /// rows if no status pill were selected).
    pub fn status_count(&self, filter: StatusFilter) -> usize {
        let slot = match filter {
            StatusFilter::All => 0,
            StatusFilter::Downloading => 1,
            StatusFilter::Waiting => 2,
            StatusFilter::Completed => 3,
            StatusFilter::Failed => 4,
        };
        let _ = self.ensure_base_filter_cache();
        self.view_cache.borrow().scoped_status[slot]
    }

    fn ensure_global_counts(&self) {
        let mut cache = self.view_cache.borrow_mut();
        if cache.global_rev == self.downloads_rev
            && cache.global_len == self.downloads.len()
        {
            return;
        }
        let mut status = [0usize; 5];
        let mut categories = [0usize; 6];
        let mut queues: HashMap<String, usize> = HashMap::new();
        let mut unfinished = 0usize;
        let mut finished = 0usize;
        let mut queued = 0usize;
        for dl in &self.downloads {
            status[0] += 1;
            status[status_slot(dl.status)] += 1;
            if dl.status != DownloadStatus::Completed {
                unfinished += 1;
            } else {
                finished += 1;
            }
            if dl.status == DownloadStatus::Queued {
                queued += 1;
            }
            categories[category_slot(dl.category)] += 1;
            *queues.entry(dl.queue_id.clone()).or_insert(0) += 1;
        }
        cache.status_global = status;
        cache.category_counts = categories;
        cache.queue_counts = queues;
        cache.unfinished = unfinished;
        cache.finished = finished;
        cache.queued = queued;
        cache.global_rev = self.downloads_rev;
        cache.global_len = self.downloads.len();
    }

    pub fn category_count(&self, cat: DownloadCategory) -> usize {
        self.ensure_global_counts();
        self.view_cache.borrow().category_counts[category_slot(cat)]
    }

    pub fn queue_count(&self, queue_id: &str) -> usize {
        self.ensure_global_counts();
        self.view_cache
            .borrow()
            .queue_counts
            .get(queue_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn unfinished_count(&self) -> usize {
        self.ensure_global_counts();
        self.view_cache.borrow().unfinished
    }

    pub fn finished_count(&self) -> usize {
        self.ensure_global_counts();
        self.view_cache.borrow().finished
    }

    pub fn queued_count(&self) -> usize {
        self.ensure_global_counts();
        self.view_cache.borrow().queued
    }

    /// Rebuilds the id→index map when the library revision moved; progress ticks then do an
    /// O(1) lookup instead of scanning every download per tick.
    pub fn ensure_index_map(&self) {
        let mut cache = self.view_cache.borrow_mut();
        if cache.index_rev != self.downloads_rev
            || cache.index_by_id.len() != self.downloads.len()
        {
            cache.index_by_id = self
                .downloads
                .iter()
                .enumerate()
                .map(|(index, dl)| (dl.id.clone(), index))
                .collect();
            cache.index_rev = self.downloads_rev;
        }
    }

    pub fn download_index(&self, id: &str) -> Option<usize> {
        self.ensure_index_map();
        self.view_cache.borrow().index_by_id.get(id).copied()
    }

    fn push_speed_sample(&mut self, bps: u64) {
        if bps > self.peak_speed_bps {
            self.peak_speed_bps = bps;
        }
        let history = Arc::make_mut(&mut self.speed_history);
        if history.len() >= SPEED_HISTORY_LEN {
            history.remove(0);
        }
        history.push(bps);
    }

    fn recompute_counts(&mut self) {
        self.active_count = self
            .downloads
            .iter()
            .filter(|d| {
                matches!(
                    d.status,
                    DownloadStatus::Downloading | DownloadStatus::Probing | DownloadStatus::Merging
                )
            })
            .count() as u32;
        self.global_speed_bps = self.downloads.iter().map(|d| d.speed_bps).sum();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use magicdown_protocol::{
        DownloadProgressTick, DownloadTaskKind, MediaFormatOption, MediaProbeResult,
        SegmentProgress,
    };
    use std::path::PathBuf;

    fn sample_download(
        id: &str,
        total: u64,
        downloaded: u64,
        status: DownloadStatus,
    ) -> DownloadSnapshot {
        let seg_len = total / 8;
        let segments = (0..8u8)
            .map(|i| {
                let start = i as u64 * seg_len;
                let end = if i == 7 {
                    total - 1
                } else {
                    (i as u64 + 1) * seg_len - 1
                };
                let seg_done = if status == DownloadStatus::Completed {
                    end - start + 1
                } else {
                    (end - start + 1) * 66 / 100
                };
                SegmentProgress {
                    index: i,
                    start,
                    end,
                    downloaded: seg_done,
                    state: if status == DownloadStatus::Completed {
                        SegmentState::Done
                    } else {
                        SegmentState::Active
                    },
                }
            })
            .collect();

        DownloadSnapshot {
            id: id.into(),
            url: "https://video.twimg.com/clip.mp4".into(),
            filename: "clip.mp4".into(),
            save_dir: PathBuf::from(r"C:\Downloads"),
            category: DownloadCategory::Videos,
            task_kind: DownloadTaskKind::Http,
            status,
            total_bytes: Some(total),
            downloaded_bytes: downloaded,
            allocating_bytes: None,
            speed_bps: if status == DownloadStatus::Downloading {
                5_000_000
            } else {
                0
            },
            eta_secs: if status == DownloadStatus::Downloading {
                Some(1)
            } else {
                None
            },
            supports_range: true,
            connections: 8,
            connections_effective: 8,
            connections_clamped_by_host_cap: false,
            segments,
            error: None,
            expected_sha256: None,
            actual_sha256: None,
            queue_id: "main".into(),
            client_profile: None,
            note: None,
            created_at_ms: 1000,
            updated_at_ms: 1500,
        }
    }

    #[test]
    fn completion_duration_keeps_the_start_time_across_downloading_status() {
        let id = "dl-timed";
        let mut st = AppState::default();
        st.push_download(sample_download(id, 10_000, 5_000, DownloadStatus::Queued));
        st.apply_event(DaemonEvent::StatusChanged {
            id: id.into(),
            status: DownloadStatus::Downloading,
            error: None,
        });
        assert!(st.download_started_ms.contains_key(id));
        // Pretend the download started 10s ago; created_at_ms is 1970-era (1000), so a
        // fallback to created_at_ms would report a huge duration instead.
        let started = now_ms() - 10_000;
        st.download_started_ms.insert(id.into(), started);

        st.apply_event(DaemonEvent::StatusChanged {
            id: id.into(),
            status: DownloadStatus::Completed,
            error: None,
        });
        let data = st.current_completion().expect("completion card queued");
        assert!(
            (10..=11).contains(&data.duration_secs),
            "duration must come from download_started_ms, got {}s",
            data.duration_secs
        );
        assert!(
            (900..=1_100).contains(&data.avg_speed_bps),
            "avg speed must use the active duration, got {}",
            data.avg_speed_bps
        );
        assert!(!st.download_started_ms.contains_key(id));
    }

    #[test]
    fn completion_popup_disabled_falls_back_to_the_in_app_toast() {
        let id = "dl-toast";
        let mut st = AppState::default();
        st.settings.completion_popup_enabled = false;
        st.push_download(sample_download(id, 1024, 0, DownloadStatus::Downloading));
        st.apply_event(DaemonEvent::StatusChanged {
            id: id.into(),
            status: DownloadStatus::Completed,
            error: None,
        });
        assert!(st.completion_queue.is_empty());
        assert!(matches!(
            st.pending_notification,
            Some((NotificationKind::Completed, _, _))
        ));
    }

    fn completion_data(id: &str) -> CompletionPopupData {
        CompletionPopupData {
            id: id.into(),
            filename: format!("{id}.bin"),
            save_dir: PathBuf::from(r"C:\Downloads"),
            size_bytes: 1_024,
            duration_secs: 2,
            avg_speed_bps: 512,
        }
    }

    #[test]
    fn completion_queue_is_fifo_and_advances_on_dismiss() {
        let mut st = AppState::default();
        st.enqueue_completion(completion_data("a"));
        st.enqueue_completion(completion_data("b"));
        assert_eq!(st.current_completion().unwrap().id, "a");
        assert!(st.completion_visible());
        st.dismiss_completion();
        assert_eq!(st.current_completion().unwrap().id, "b");
        st.dismiss_completion();
        assert!(!st.completion_visible());
        assert!(st.completion_queue.is_empty());
    }

    #[test]
    fn completion_queue_caps_at_five_without_swapping_the_visible_card() {
        let mut st = AppState::default();
        for ix in 0..7 {
            st.enqueue_completion(completion_data(&format!("dl{ix}")));
        }
        assert_eq!(st.completion_queue.len(), super::COMPLETION_QUEUE_MAX);
        // The card on screen (index 0) is never the one dropped; the oldest queued card behind
        // it is, so six arrivals leave [dl0, dl3, dl4, dl5, dl6].
        assert_eq!(st.current_completion().unwrap().id, "dl0");
        let ids: Vec<_> = st.completion_queue.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["dl0", "dl3", "dl4", "dl5", "dl6"]);
    }

    #[test]
    fn completion_popup_stays_closed_while_disabled() {
        let mut st = AppState::default();
        st.enqueue_completion(completion_data("a"));
        assert!(st.completion_visible());
        st.disable_completion_popup();
        assert!(!st.completion_visible());
        assert!(st.completion_queue.is_empty());
    }

    /// A filter change keeps the inspector on a visible row, but the row it landed on was never
    /// picked: Space/Delete and the toolbar delete stay disarmed until the user clicks a row.
    #[test]
    fn filter_repointing_clears_explicit_selection_until_a_row_is_clicked() {
        let mut st = AppState::default();
        st.push_download(sample_download("active", 1_024, 512, DownloadStatus::Downloading));
        st.push_download(sample_download("other", 1_024, 256, DownloadStatus::Downloading));
        st.push_download(sample_download("done", 1_024, 1_024, DownloadStatus::Completed));
        st.apply_snapshot(DaemonSnapshot {
            protocol_version: 1,
            downloads: st
                .downloads
                .iter()
                .map(|d| (**d).clone())
                .collect(),
            settings: AppSettings::default(),
            global_speed_bps: 0,
            active_count: 2,
            queues: Vec::new(),
            schedules: Vec::new(),
        });
        // The library auto-selected `active`; that is not an explicit pick either.
        assert_eq!(st.selected_id.as_deref(), Some("active"));
        assert!(!st.selection_explicit);
        assert!(st.removable_selected().is_none());

        st.select_download("active");
        assert!(st.has_removable_selection());
        assert_eq!(st.removable_selected().unwrap().id, "active");

        // X completes and leaves the "Downloading" filter: the inspector follows it to `done`,
        // but Delete must not follow it there.
        st.set_status_filter(StatusFilter::Downloading);
        assert_eq!(st.selected_id.as_deref(), Some("active"));
        assert!(st.has_removable_selection());
        st.apply_event(DaemonEvent::StatusChanged {
            id: "active".into(),
            status: DownloadStatus::Completed,
            error: None,
        });
        // X left the filter, so the inspector follows the first still-visible row (`other`).
        assert_eq!(st.selected_id.as_deref(), Some("other"));
        assert_eq!(st.visible_selected().unwrap().id, "other");
        assert!(!st.selection_explicit);
        assert!(
            st.removable_selected().is_none(),
            "a re-pointed selection is not a Delete target"
        );

        // An explicit click re-arms the destructive actions for that row.
        st.select_download("other");
        assert_eq!(st.removable_selected().unwrap().id, "other");

        st.set_search_query("no-such-file".into());
        assert_eq!(st.selected_id, None);
        assert!(st.removable_selected().is_none());

        st.set_search_query(String::new());
        // The downloading filter is still active, so the remaining visible row wins again.
        assert_eq!(st.selected_id.as_deref(), Some("other"));
        assert!(
            !st.selection_explicit,
            "re-pointing after a search clears explicit-ness again"
        );
    }

    #[test]
    fn folder_field_retyped_default_is_dirty_and_category_switch_keeps_user_folder() {
        let mut st = AppState::default();
        st.settings.default_download_dir = std::path::PathBuf::from(r"C:\Downloads");
        st.settings.category_dirs.insert(
            DownloadCategory::Documents.as_str().into(),
            std::path::PathBuf::from(r"C:\Downloads\Docs"),
        );
        st.reset_add_form(8, r"C:\Downloads".into());

        // Typing away and back to the auto-filled value stays dirty (explicit choice).
        st.on_add_save_dir_changed(r"C:\Down");
        st.on_add_save_dir_changed(r"C:\Downloads");
        assert!(st.add_save_dir_dirty);
        assert_eq!(st.select_add_category(DownloadCategory::Documents), None);
        assert_eq!(st.add_save_dir, r"C:\Downloads");

        // Untouched folder follows the new category's remembered folder.
        st.reset_add_form(8, r"C:\Downloads".into());
        assert_eq!(
            st.select_add_category(DownloadCategory::Documents),
            Some(r"C:\Downloads\Docs".into())
        );
        assert_eq!(st.add_save_dir_default, r"C:\Downloads\Docs");
        assert!(!st.add_save_dir_dirty);

        // Browser capture fallback ignores a remembered folder outside the root.
        st.settings
            .category_dirs
            .insert("videos".into(), std::path::PathBuf::from(r"D:\Outside"));
        assert_eq!(st.capture_dir_for_pending(DownloadCategory::Videos), r"C:\Downloads");
        assert_eq!(
            st.capture_dir_for_pending(DownloadCategory::Documents),
            r"C:\Downloads\Docs"
        );
    }

    #[test]
    fn reset_add_form_drops_every_value_from_the_previous_open() {
        let mut st = AppState::default();
        st.add_url = "https://old.example/file.zip".into();
        st.add_filename = "stale-name.zip".into();
        st.add_filename_hint = "stale-hint.zip".into();
        st.add_save_dir = r"C:\Old".into();
        st.add_category = Some(DownloadCategory::Videos);
        st.add_note = "stale note".into();
        st.add_note_open = true;
        st.add_category_menu_open = true;
        st.add_expected_sha256 = "deadbeef".into();
        st.add_client_profile = Some("chrome".into());
        st.add_queue_id = Some("nightly".into());
        st.add_connections = 32;
        st.add_probe_result = None;
        st.add_probing = true;
        st.add_error = Some("stale error".into());
        st.batch_expanded_urls = vec!["https://old.example/a".into()];

        st.reset_add_form(8, r"C:\New".into());

        assert!(st.add_url.is_empty());
        assert!(st.add_filename.is_empty());
        assert!(st.add_filename_hint.is_empty());
        assert_eq!(st.add_save_dir, r"C:\New");
        assert!(st.add_category.is_none());
        assert!(st.add_note.is_empty());
        assert!(!st.add_note_open);
        assert!(!st.add_category_menu_open);
        assert!(st.add_expected_sha256.is_empty());
        assert!(st.add_client_profile.is_none());
        assert!(st.add_queue_id.is_none());
        assert_eq!(st.add_connections, 8);
        assert!(!st.add_probing);
        assert!(st.add_error.is_none());
        assert!(st.batch_expanded_urls.is_empty());
    }

    #[test]
    fn destructive_edit_switches_need_a_second_click() {
        use super::EditDestructiveAction;
        let mut st = AppState::default();
        st.request_edit_destructive(EditDestructiveAction::ResetProgress);
        assert!(!st.edit_reset_progress);
        assert_eq!(st.edit_confirm, Some(EditDestructiveAction::ResetProgress));

        // Arming another switch replaces the pending one instead of stacking.
        st.request_edit_destructive(EditDestructiveAction::ClearCookies);
        assert_eq!(st.edit_confirm, Some(EditDestructiveAction::ClearCookies));
        assert!(!st.confirm_edit_destructive(EditDestructiveAction::ResetProgress));
        assert!(!st.edit_reset_progress);
        assert!(st.confirm_edit_destructive(EditDestructiveAction::ClearCookies));
        assert!(st.edit_clear_cookies);

        // Turning an armed switch back off is safe and needs no confirmation.
        st.request_edit_destructive(EditDestructiveAction::ClearCookies);
        assert!(!st.edit_clear_cookies);
        assert!(st.edit_confirm.is_none());

        st.request_edit_destructive(EditDestructiveAction::ResetProgress);
        st.cancel_edit_destructive();
        assert!(st.edit_confirm.is_none());
        assert!(!st.edit_reset_progress);
    }

    #[test]
    fn queue_delete_impact_names_downloads_and_schedules() {
        let mut st = AppState::default();
        let mut dl = sample_download("dl-night", 1_024, 0, DownloadStatus::Queued);
        dl.queue_id = "night".into();
        st.push_download(dl);
        st.schedules.push(ScheduleRule {
            id: "sch-1".into(),
            queue_id: "night".into(),
            start_hhmm: Some("01:00".into()),
            stop_hhmm: None,
            days_mask: 0b0111_1111,
            enabled: true,
        });
        let impact = st.queue_delete_impact("night");
        assert_eq!(impact.downloads_to_main, 1);
        assert_eq!(impact.schedules_removed, 1);
        let empty = st.queue_delete_impact("main");
        assert_eq!(empty, QueueDeleteImpact::default());

        st.request_queue_delete("night");
        assert_eq!(st.queue_delete_confirm.as_deref(), Some("night"));
        st.cancel_queue_delete();
        assert!(st.queue_delete_confirm.is_none());
    }

    #[test]
    fn toast_kind_separates_success_from_failure_and_keeps_raw_error_text() {
        let mut st = AppState::default();
        st.push_success_toast("Resumed all downloads".into());
        st.push_error_toast("Disk full".into(), Some("daemon: disk full (os error 112)".into()));
        assert_eq!(st.toasts[0].kind, super::ToastKind::Success);
        assert_eq!(st.toasts[0].raw, None);
        assert_eq!(st.toasts[1].kind, super::ToastKind::Error);
        assert_eq!(
            st.toasts[1].raw.as_deref(),
            Some("daemon: disk full (os error 112)")
        );
        assert_eq!(st.toasts[1].message, "Disk full");
        st.push_toast("Queued 2 downloads".into());
        assert_eq!(st.toasts[2].kind, super::ToastKind::Info);
    }

    #[test]
    fn toasts_stack_dedupe_and_expire() {
        let mut st = AppState::default();
        st.push_toast("first".into());
        st.push_toast("second".into());
        st.push_toast("first".into());
        assert_eq!(st.toasts.len(), 2, "identical live toast is deduped");
        assert_eq!(st.toasts[0].message, "first");

        st.push_toast("third".into());
        st.push_toast("fourth".into());
        assert_eq!(st.toasts.len(), super::TOAST_STACK_MAX);
        assert_eq!(st.toasts.back().unwrap().message, "fourth");

        assert!(st.toasts.iter().all(|t| t.expires_at_ms > now_ms() + 3_000));
        for toast in st.toasts.iter_mut() {
            toast.expires_at_ms = now_ms() - 1;
        }
        assert!(st.expire_toasts());
        assert!(st.toasts.is_empty());
        assert!(!st.expire_toasts());
    }

    #[test]
    fn bulk_eligibility_only_counts_actionable_downloads() {
        let mut st = AppState::default();
        assert_eq!(st.pauseable_count(), 0);
        assert_eq!(st.resumable_count(), 0);
        st.push_download(sample_download(
            "a",
            1_024,
            10,
            DownloadStatus::Downloading,
        ));
        st.push_download(sample_download("b", 1_024, 10, DownloadStatus::Paused));
        st.push_download(sample_download(
            "c",
            1_024,
            1_024,
            DownloadStatus::Completed,
        ));
        assert_eq!(st.pauseable_count(), 1);
        assert_eq!(st.resumable_count(), 1);
    }

    #[test]
    fn first_snapshot_marks_the_library_as_loaded() {
        let mut st = AppState::default();
        assert!(!st.has_snapshot);
        st.apply_event(DaemonEvent::Snapshot(DaemonSnapshot {
            protocol_version: 1,
            downloads: Vec::new(),
            settings: AppSettings::default(),
            global_speed_bps: 0,
            active_count: 0,
            queues: Vec::new(),
            schedules: Vec::new(),
        }));
        assert!(st.connected);
        assert!(st.has_snapshot);
        assert!(!st.daemon_unreachable);
    }

    #[test]
    fn disconnect_flags_the_daemon_until_the_next_snapshot() {
        let mut st = AppState::default();
        st.mark_disconnected();
        assert!(!st.connected);
        assert!(st.daemon_unreachable);
        st.apply_snapshot(DaemonSnapshot {
            protocol_version: 1,
            downloads: Vec::new(),
            settings: AppSettings::default(),
            global_speed_bps: 0,
            active_count: 0,
            queues: Vec::new(),
            schedules: Vec::new(),
        });
        assert!(st.connected);
        assert!(!st.daemon_unreachable);
    }

    #[test]
    fn unknown_total_size_never_reads_as_zero_percent() {
        use crate::theme::{format_percent, format_total_size, progress_fraction};

        let mut st = AppState::default();
        let mut dl = sample_download("dl-probe", 1_024, 512, DownloadStatus::Probing);
        dl.total_bytes = None;
        st.apply_event(DaemonEvent::Snapshot(DaemonSnapshot {
            protocol_version: 1,
            downloads: vec![dl],
            settings: AppSettings::default(),
            global_speed_bps: 0,
            active_count: 1,
            queues: Vec::new(),
            schedules: Vec::new(),
        }));

        // A progress tick without Content-Length must not fabricate a total.
        st.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: "dl-probe".into(),
                downloaded_bytes: 2_048,
                total_bytes: None,
                speed_bps: 0,
                eta_secs: None,
                segments: Vec::new(),
            }],
            global_speed_bps: 0,
        });

        let dl = &st.downloads[0];
        assert_eq!(dl.total_bytes, None);
        let fraction = progress_fraction(dl.downloaded_bytes, dl.total_bytes);
        assert_eq!(fraction, None);
        assert_eq!(
            format_percent(dl.downloaded_bytes, dl.total_bytes, false),
            "—"
        );
        assert_eq!(format_total_size(dl.total_bytes), "—");
    }

    #[test]
    fn completed_download_ignores_stale_progress_and_refreshes_selected_details() {
        let total = 12_245_775u64;
        let id = "dl-video";
        let mut st = AppState::default();
        let dl = sample_download(id, total, 8_510_813, DownloadStatus::Downloading);
        st.push_download(dl.clone());
        st.selected_id = Some(id.into());
        st.selected_details = Some(Arc::new(DownloadDetails {
            snapshot: dl,
            redacted_headers: Default::default(),
            user_agent: None,
            referrer: None,
            has_cookies: false,
            retry_log: Vec::new(),
            etag: None,
            last_modified: None,
            content_type: Some("video/mp4".into()),
            metadata_json: None,
        }));

        // StatusChanged(Completed) arrives even if last tick was at 69.5%
        let follow_up = st.apply_event(DaemonEvent::StatusChanged {
            id: id.into(),
            status: DownloadStatus::Completed,
            error: None,
        });
        assert_eq!(follow_up.refresh_details_id.as_deref(), Some(id));
        // The floating completion popup is the single surface: no duplicate in-app toast.
        assert!(st.completion_visible());
        assert!(st.pending_notification.is_none());
        // ...but the card never silences the completion chime.
        assert_eq!(st.pending_sound, Some(NotificationKind::Completed));

        let completed_dl = &st.downloads[0];
        assert_eq!(completed_dl.status, DownloadStatus::Completed);
        assert_eq!(completed_dl.downloaded_bytes, total);
        assert_eq!(completed_dl.speed_bps, 0);
        assert!(
            completed_dl.segments.iter().all(|s| {
                s.state == SegmentState::Done && s.downloaded == (s.end - s.start + 1)
            })
        );
        assert_eq!(
            st.selected_details
                .as_ref()
                .unwrap()
                .snapshot
                .downloaded_bytes,
            total
        );
        assert!(
            st.selected_details
                .as_ref()
                .unwrap()
                .snapshot
                .segments
                .iter()
                .all(|s| s.state == SegmentState::Done)
        );

        // Stale ProgressBatch arriving after Completed must NOT regress UI state
        let stale_segs =
            sample_download(id, total, 8_510_813, DownloadStatus::Downloading).segments;
        st.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: id.into(),
                downloaded_bytes: 8_510_813,
                total_bytes: Some(total),
                speed_bps: 4_000_000,
                eta_secs: Some(1),
                segments: stale_segs,
            }],
            global_speed_bps: 4_000_000,
        });

        assert_eq!(st.downloads[0].downloaded_bytes, total);
        assert_eq!(st.downloads[0].speed_bps, 0);
        assert!(
            st.downloads[0]
                .segments
                .iter()
                .all(|s| s.state == SegmentState::Done)
        );
    }

    fn media_probe(format_id: &str) -> MediaProbeResult {
        MediaProbeResult {
            title: "video".into(),
            uploader: None,
            duration_secs: None,
            thumbnail: None,
            formats: vec![MediaFormatOption {
                format_id: format_id.into(),
                ext: "mp4".into(),
                resolution: Some("1080p".into()),
                filesize_approx: None,
                note: None,
                height: None,
                fps: None,
                has_video: true,
                has_audio: true,
                direct_url: None,
                protocol: None,
            }],
        }
    }

    fn pending_payload(id: &str, url: &str) -> PendingAddPayload {
        PendingAddPayload {
            pending_add_id: id.into(),
            url: url.into(),
            filename_hint: Some("file.zip".into()),
            category: DownloadCategory::Archives,
            save_dir: std::path::PathBuf::from(r"C:\Downloads"),
            task_kind: DownloadTaskKind::Http,
            has_auth_context: false,
            total_bytes: None,
            resumable: None,
            mime: None,
            source_host: None,
            source_label: None,
        }
    }

    #[test]
    fn failed_download_keeps_one_surface_with_the_in_app_error_toast() {
        let id = "dl-fail";
        let mut st = AppState::default();
        st.push_download(sample_download(id, 1_024, 128, DownloadStatus::Downloading));
        st.apply_event(DaemonEvent::StatusChanged {
            id: id.into(),
            status: DownloadStatus::Failed,
            error: Some("disk full".into()),
        });
        // The daemon emits ToastError right after the status: the in-app toast is the single
        // surface, so no OS balloon is queued alongside it.
        assert!(st.pending_notification.is_none());
        assert_eq!(st.pending_sound, Some(NotificationKind::Failed));
        st.apply_event(DaemonEvent::ToastError {
            message: "disk full".into(),
        });
        assert_eq!(st.toasts.len(), 1);
        assert_eq!(st.toasts[0].kind, ToastKind::Error);
    }

    #[test]
    fn settings_esc_disarms_aria2_clear_before_closing() {
        let mut st = AppState::default();
        st.open_settings();
        st.aria2_clear_confirm = true;
        assert!(
            st.dismiss_armed_confirm(),
            "first Esc disarms the clear token confirm"
        );
        assert!(!st.aria2_clear_confirm);
        assert!(st.show_settings, "first Esc keeps Settings open");

        st.aria2_clear_confirm = true;
        st.close_settings();
        assert!(!st.show_settings);
        assert!(!st.aria2_clear_confirm, "closing disarms the confirm");

        st.aria2_clear_confirm = true;
        st.open_settings();
        assert!(
            !st.aria2_clear_confirm,
            "reopening Settings never carries an armed confirm"
        );
    }

    #[test]
    fn selection_repoint_and_download_updated_request_fresh_details() {
        let mut st = AppState::default();
        st.push_download(sample_download("a", 1_024, 512, DownloadStatus::Downloading));
        st.push_download(sample_download("b", 1_024, 256, DownloadStatus::Paused));
        st.apply_snapshot(DaemonSnapshot {
            protocol_version: 1,
            downloads: st
                .downloads
                .iter()
                .map(|d| (**d).clone())
                .collect(),
            settings: AppSettings::default(),
            global_speed_bps: 0,
            active_count: 1,
            queues: Vec::new(),
            schedules: Vec::new(),
        });
        st.select_download("b");
        st.pending_details_refresh = None;
        // Filtering to Downloading hides `b`, so the inspector re-points to `a`.
        st.set_status_filter(StatusFilter::Downloading);
        assert_eq!(st.selected_id.as_deref(), Some("a"));
        assert_eq!(st.pending_details_refresh.as_deref(), Some("a"));

        st.pending_details_refresh = None;
        let follow_up = st.apply_event(DaemonEvent::DownloadUpdated { id: "a".into() });
        assert_eq!(follow_up.refresh_details_id.as_deref(), Some("a"));
        assert!(st.selected_details.is_none());
    }

    #[test]
    fn editing_the_add_url_drops_stale_probe_results_and_submits_as_http() {
        let url_a = "https://a.example/watch";
        let url_b = "https://b.example/file.zip";
        let mut st = AppState::default();
        st.on_add_url_edited(url_a);
        let seq_a = st.begin_probe(url_a);
        let media_a = encode_request_id(RequestKind::ProbeMedia, seq_a, 1);
        st.apply_rpc_result(&media_a, RpcResult::ProbeMediaResult(media_probe("137")));
        assert!(st.add_media_result.is_some());
        assert_eq!(st.add_selected_format_id.as_deref(), Some("137"));
        assert!(matches!(
            st.add_task_kind(url_a),
            DownloadTaskKind::Media { .. }
        ));

        // Editing the URL drops the probe/media results that describe A.
        st.add_filename = "video.mp4".into();
        st.on_add_url_edited(url_b);
        assert!(st.add_media_result.is_none());
        assert!(st.add_probe_result.is_none());
        assert!(st.add_selected_format_id.is_none());
        assert!(st.add_filename.is_empty());
        assert!(st.add_filename_hint.is_empty());
        assert_eq!(st.add_task_kind(url_b), DownloadTaskKind::Http);

        // A late reply for A arriving after B was probed is dropped; B's own reply applies.
        let seq_b = st.begin_probe(url_b);
        assert!(seq_b > seq_a);
        let late_a = encode_request_id(RequestKind::ProbeMedia, seq_a, 2);
        st.apply_rpc_result(&late_a, RpcResult::ProbeMediaResult(media_probe("137")));
        assert!(st.add_media_result.is_none());
        assert!(st.add_probing, "the newer probe is still in flight");
        let media_b = encode_request_id(RequestKind::ProbeMedia, seq_b, 3);
        st.apply_rpc_result(&media_b, RpcResult::ProbeMediaResult(media_probe("22")));
        assert!(!st.add_probing);
        assert_eq!(st.add_selected_format_id.as_deref(), Some("22"));
        assert!(matches!(
            st.add_task_kind(url_b),
            DownloadTaskKind::Media { format_id: Some(id), .. } if id == "22"
        ));
    }

    #[test]
    fn capture_confirm_and_add_modal_acks_route_by_origin() {
        let mut st = AppState::default();
        st.show_add_modal = true;
        st.add_url = "https://add.example/file.zip".into();
        st.add_form_url = "https://add.example/file.zip".into();
        st.pending_add = Some(pending_payload("pend-1", "https://cap.example/file.zip"));

        // Capture confirm Ack closes only the capture flow, never the Add modal.
        let capture_ack = encode_request_id(RequestKind::CaptureConfirm, 0, 1);
        st.apply_rpc_result(
            &capture_ack,
            RpcResult::AddDownloadAck {
                download_id: Some("dl-capture".into()),
                queued: true,
                pending_add_id: None,
            },
        );
        assert!(st.pending_add.is_none());
        assert!(st.show_add_modal);
        assert_eq!(st.add_url, "https://add.example/file.zip");

        // Capture rejection shows inline in the capture dialog, not in the Add form.
        st.pending_add = Some(pending_payload("pend-2", "https://cap.example/other.zip"));
        st.capture_confirming = true;
        let capture_err = encode_request_id(RequestKind::CaptureConfirm, 0, 2);
        st.apply_rpc_result(
            &capture_err,
            RpcResult::Error {
                code: "add_failed".into(),
                message: "bad url".into(),
            },
        );
        assert_eq!(st.capture_error.as_deref(), Some("bad url"));
        assert!(st.add_error.is_none());
        assert!(!st.capture_confirming);
        assert!(st.pending_add.is_some());

        // Add-modal Ack closes the Add form and leaves the capture slot alone.
        let add_ack = encode_request_id(RequestKind::AddDownload, 0, 3);
        st.apply_rpc_result(
            &add_ack,
            RpcResult::AddDownloadAck {
                download_id: Some("dl-add".into()),
                queued: true,
                pending_add_id: None,
            },
        );
        assert!(!st.show_add_modal);
        assert!(st.pending_add.is_some());
        assert!(st.add_url.is_empty());

        // Add-modal rejection lands in the Add form, never in capture_error.
        st.show_add_modal = true;
        st.capture_error = None;
        let add_err = encode_request_id(RequestKind::AddDownload, 0, 4);
        st.apply_rpc_result(
            &add_err,
            RpcResult::Error {
                code: "add_failed".into(),
                message: "bad sha".into(),
            },
        );
        assert_eq!(st.add_error.as_deref(), Some("bad sha"));
        assert!(st.capture_error.is_none());
    }

    #[test]
    fn capture_confirm_is_single_flight_until_ack_or_error() {
        let mut st = AppState::default();
        assert!(st.begin_capture_confirm());
        assert!(
            !st.begin_capture_confirm(),
            "repeated Enter/click must not send a second confirm"
        );
        let err = encode_request_id(RequestKind::CaptureConfirm, 0, 1);
        st.apply_rpc_result(
            &err,
            RpcResult::Error {
                code: "add_failed".into(),
                message: "rejected".into(),
            },
        );
        assert!(!st.capture_confirming);
        assert!(st.begin_capture_confirm(), "after an Error the user can retry");

        st.pending_add = Some(pending_payload("pend-3", "https://cap.example/file.zip"));
        let ack = encode_request_id(RequestKind::CaptureConfirm, 0, 2);
        st.apply_rpc_result(
            &ack,
            RpcResult::AddDownloadAck {
                download_id: None,
                queued: false,
                pending_add_id: None,
            },
        );
        assert!(!st.capture_confirming);
        assert!(st.pending_add.is_none());
    }

    fn push_sample(st: &mut AppState, dl: DownloadSnapshot) {
        st.push_download(dl);
    }

    #[test]
    fn cached_filtered_indices_and_scoped_counts_stay_correct() {
        use magicdown_protocol::{DownloadCategory, DownloadQueue};
        let mut st = AppState::default();
        st.queues.push(DownloadQueue {
            id: "night".into(),
            name: "Night".into(),
            max_concurrent: 2,
            post_action: PostQueueAction::None,
        });
        let mut a = sample_download("a", 1_024, 512, DownloadStatus::Downloading);
        a.category = DownloadCategory::Videos;
        a.filename = "Clip.MP4".into();
        a.queue_id = "night".into();
        let mut b = sample_download("b", 2_048, 2_048, DownloadStatus::Completed);
        b.category = DownloadCategory::Documents;
        b.filename = "report.pdf".into();
        let mut c = sample_download("c", 4_096, 128, DownloadStatus::Failed);
        c.category = DownloadCategory::Videos;
        c.filename = "broken.mp4".into();
        push_sample(&mut st, a);
        push_sample(&mut st, b);
        push_sample(&mut st, c);

        // Global cached counts.
        assert_eq!(st.category_count(DownloadCategory::Videos), 2);
        assert_eq!(st.category_count(DownloadCategory::Documents), 1);
        assert_eq!(st.category_count(DownloadCategory::Music), 0);
        assert_eq!(st.queue_count("night"), 1);
        assert_eq!(st.queue_count("main"), 2);
        assert_eq!(st.unfinished_count(), 2);
        assert_eq!(st.finished_count(), 1);
        assert_eq!(st.queued_count(), 0);
        assert_eq!(st.status_count(StatusFilter::Downloading), 1);
        assert_eq!(st.status_count(StatusFilter::Waiting), 0);
        assert_eq!(st.status_count(StatusFilter::Failed), 1);

        // Search + category + status filters: counts are scoped to active non-status filters.
        st.set_search_query("report".into());
        let ids: Vec<String> = st
            .filtered_downloads()
            .iter()
            .map(|d| d.id.clone())
            .collect();
        assert_eq!(ids, vec!["b"]);
        assert_eq!(st.status_count(StatusFilter::All), 1);
        assert_eq!(st.status_count(StatusFilter::Completed), 1);
        assert_eq!(st.status_count(StatusFilter::Downloading), 0);
        st.set_search_query(String::new());

        st.toggle_category_filter(DownloadCategory::Videos);
        let ids: Vec<String> = st
            .filtered_downloads()
            .iter()
            .map(|d| d.id.clone())
            .collect();
        assert_eq!(ids, vec!["a", "c"]);
        assert_eq!(st.status_count(StatusFilter::All), 2);
        assert_eq!(st.status_count(StatusFilter::Completed), 0);
        st.set_status_filter(StatusFilter::Failed);
        let ids: Vec<String> = st
            .filtered_downloads()
            .iter()
            .map(|d| d.id.clone())
            .collect();
        assert_eq!(ids, vec!["c"]);

        // A status change bumps the revision and invalidates cached counts/filters.
        st.apply_event(DaemonEvent::StatusChanged {
            id: "c".into(),
            status: DownloadStatus::Completed,
            error: None,
        });
        assert_eq!(st.status_count(StatusFilter::Failed), 0);
        assert_eq!(st.status_count(StatusFilter::Completed), 1);
        assert_eq!(st.finished_count(), 2);
        assert!(st.filtered_downloads().is_empty());

        // Progress-only ticks keep indices valid and expose updated bytes via Arc clones.
        st.set_status_filter(StatusFilter::All);
        st.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: "a".into(),
                downloaded_bytes: 900,
                total_bytes: Some(1_024),
                speed_bps: 1_000,
                eta_secs: Some(1),
                segments: Vec::new(),
            }],
            global_speed_bps: 1_000,
        });
        let rows = st.filtered_downloads();
        let updated = rows.iter().find(|r| r.id == "a").unwrap();
        assert_eq!(updated.downloaded_bytes, 900);
    }

    #[test]
    fn queues_updated_drops_a_filter_on_a_deleted_queue_and_reconciles() {
        use magicdown_protocol::DownloadQueue;
        let mut st = AppState::default();
        st.queues.push(DownloadQueue {
            id: "night".into(),
            name: "Night".into(),
            max_concurrent: 2,
            post_action: PostQueueAction::None,
        });
        let mut dl = sample_download("dl-night", 1_024, 0, DownloadStatus::Queued);
        dl.queue_id = "night".into();
        push_sample(&mut st, dl);
        st.selected_id = Some("dl-night".into());
        st.selection_explicit = true;
        st.toggle_queue_filter("night");
        assert_eq!(st.filtered_downloads().len(), 1);

        // Queue deleted: the stale filter must not hide every row.
        st.apply_event(DaemonEvent::QueuesUpdated { queues: Vec::new() });
        assert_eq!(st.selected_queue_filter, None);
        assert_eq!(st.filtered_downloads().len(), 1);
        assert_eq!(st.status_count(StatusFilter::All), 1);
    }

    #[test]
    fn submit_gates_clear_on_ack_error_and_reset_and_armed_schedule_delete_disarms() {
        let mut st = AppState::default();
        st.show_add_modal = true;
        st.add_submitting = true;
        st.add_batch_submitting = true;
        st.show_queue_modal = true;
        st.queue_save_submitting = true;
        st.schedule_submitting = true;
        // An uncorrelated (Plain) failure must not clear unrelated commands' guards.
        let err = encode_request_id(RequestKind::Plain, 0, 1);
        st.apply_rpc_result(
            &err,
            RpcResult::Error {
                code: "other_failed".into(),
                message: "bad".into(),
            },
        );
        assert!(st.add_batch_submitting);
        assert!(st.queue_save_submitting);
        assert!(st.schedule_submitting);
        assert!(st.add_submitting);

        let batch_err = encode_request_id(RequestKind::AddBatch, 0, 10);
        st.apply_rpc_result(
            &batch_err,
            RpcResult::Error {
                code: "batch_failed".into(),
                message: "bad".into(),
            },
        );
        assert!(!st.add_batch_submitting);
        assert!(st.queue_save_submitting);
        assert!(st.schedule_submitting);
        assert!(st.add_submitting);

        let queue_err = encode_request_id(RequestKind::QueueSave, 0, 11);
        st.apply_rpc_result(
            &queue_err,
            RpcResult::Error {
                code: "queue_failed".into(),
                message: "bad".into(),
            },
        );
        assert!(!st.queue_save_submitting);
        assert!(st.schedule_submitting);
        assert!(st.add_submitting);

        let schedule_err = encode_request_id(RequestKind::ScheduleSave, 0, 12);
        st.apply_rpc_result(
            &schedule_err,
            RpcResult::Error {
                code: "schedule_failed".into(),
                message: "bad".into(),
            },
        );
        assert!(!st.schedule_submitting);
        assert!(st.add_submitting);

        let add_err = encode_request_id(RequestKind::AddDownload, 0, 2);
        st.apply_rpc_result(
            &add_err,
            RpcResult::Error {
                code: "add_failed".into(),
                message: "no".into(),
            },
        );
        assert!(!st.add_submitting);

        st.add_submitting = true;
        st.reset_add_form(8, "C:\\Downloads".into());
        assert!(!st.add_submitting);

        // Schedule delete arms once; Esc disarms before closing; opened modal starts clean.
        st.request_schedule_delete("sch-1");
        assert!(st.dismiss_armed_confirm());
        assert_eq!(st.schedule_delete_confirm, None);
        st.schedule_submitting = true;
        st.queue_edit_max_concurrent = 9;
        st.open_queue_modal();
        assert!(!st.schedule_submitting);
        assert_eq!(st.queue_edit_max_concurrent, 3);
        assert_eq!(st.queue_edit_post_action, PostQueueAction::None);
    }

    #[test]
    fn disconnect_clears_every_in_flight_submit_guard() {
        let mut st = AppState::default();
        st.add_submitting = true;
        st.add_batch_submitting = true;
        st.queue_save_submitting = true;
        st.schedule_submitting = true;
        st.mark_disconnected();
        assert!(!st.connected && st.daemon_unreachable);
        assert!(!st.add_submitting);
        assert!(!st.add_batch_submitting);
        assert!(!st.queue_save_submitting);
        assert!(!st.schedule_submitting);
    }

    #[test]
    fn request_kind_tokens_round_trip_and_do_not_prefix_collide() {
        for kind in [
            RequestKind::Plain,
            RequestKind::AddDownload,
            RequestKind::CaptureConfirm,
            RequestKind::ProbeUrl,
            RequestKind::ProbeMedia,
            RequestKind::AddBatch,
            RequestKind::QueueSave,
            RequestKind::ScheduleSave,
            RequestKind::Grabber,
            RequestKind::MediaToolInstall,
            RequestKind::UpdateCheck,
            RequestKind::UpdateInstall,
            RequestKind::EditDownload,
        ] {
            let id = encode_request_id(kind, 7, 3);
            let origin = origin_of_request_id(&id);
            assert_eq!(origin.kind, kind, "{id}");
            assert_eq!(origin.seq, 7, "{id}");
        }
    }

    #[test]
    fn queues_and_schedules_replies_only_complete_their_own_save() {
        let mut st = AppState::default();
        st.show_queue_modal = true;
        st.queue_save_submitting = true;
        st.queue_name_epoch = 7;
        let get_id = encode_request_id(RequestKind::Plain, 0, 1);
        st.apply_rpc_result(&get_id, RpcResult::Queues { queues: vec![] });
        assert!(st.queue_save_submitting, "GetQueues must not clear the save guard");
        assert_eq!(st.queue_name_epoch, 7, "typed queue name must survive GetQueues");

        let save_id = encode_request_id(RequestKind::QueueSave, 0, 2);
        st.apply_rpc_result(&save_id, RpcResult::Queues { queues: vec![] });
        assert!(!st.queue_save_submitting);
        assert_eq!(st.queue_name_epoch, 8);

        st.schedule_submitting = true;
        st.sched_input_epoch = 3;
        let get_sch = encode_request_id(RequestKind::Plain, 0, 3);
        st.apply_rpc_result(&get_sch, RpcResult::Schedules { schedules: vec![] });
        assert!(st.schedule_submitting);
        assert_eq!(st.sched_input_epoch, 3);
        let save_sch = encode_request_id(RequestKind::ScheduleSave, 0, 4);
        st.apply_rpc_result(&save_sch, RpcResult::Schedules { schedules: vec![] });
        assert!(!st.schedule_submitting);
        assert_eq!(st.sched_input_epoch, 4);
    }

    #[test]
    fn edit_modal_open_details_arrive_save_preserves_untouched_fields() {
        use crate::views::edit_modal::build_edit_update_request;

        fn drain_prefill(
            st: &mut AppState,
            tracker: &mut EditPrefillState,
            fields: &mut [String; 5],
        ) {
            if !st.edit_prefill_pending {
                return;
            }
            st.edit_prefill_pending = false;
            let values = [
                std::mem::take(&mut st.edit_url),
                std::mem::take(&mut st.edit_headers),
                std::mem::take(&mut st.edit_user_agent),
                std::mem::take(&mut st.edit_referrer),
                std::mem::take(&mut st.edit_cookies),
            ];
            for (field, value) in values.into_iter().enumerate() {
                if let Some(value) = tracker.begin_prefill(field, value) {
                    fields[field] = value;
                }
            }
            // GPUI delivers InputEvent::Change after the prefill loop returns: echo the values.
            for (field, value) in fields.iter().enumerate() {
                tracker.note_change(field, value);
            }
        }

        let dl = sample_download("dl-edit", 1_024, 0, DownloadStatus::Paused);
        let original_url = dl.url.clone();
        let mut st = AppState::default();
        st.push_download(dl.clone());

        // 1. Inspector opens the editor before details have loaded.
        st.show_edit_modal = true;
        st.edit_id = Some("dl-edit".into());
        st.edit_url = original_url.clone();
        st.edit_details_ready = false;
        st.edit_prefill_pending = true;
        let mut tracker = EditPrefillState::default();
        let mut fields = [
            original_url.clone(),
            String::new(),
            String::new(),
            String::new(),
            String::new(),
        ];
        drain_prefill(&mut st, &mut tracker, &mut fields);
        assert_eq!(tracker.dirty_mask(), 0, "open prefill must not mark fields dirty");
        assert_eq!(fields[0], original_url);

        // 2. Late DownloadDetails arrives: untouched fields are prefilled and stay clean.
        st.apply_rpc_result(
            "ui-req-0-1",
            RpcResult::DownloadDetails(DownloadDetails {
                snapshot: dl.clone(),
                redacted_headers: std::collections::BTreeMap::from([
                    ("user-agent".into(), "leak".into()),
                    ("x-api-key".into(), "abc".into()),
                ]),
                user_agent: Some("StoredAgent/1.0".into()),
                referrer: Some("https://ref.example/".into()),
                has_cookies: true,
                retry_log: Vec::new(),
                etag: None,
                last_modified: None,
                content_type: None,
                metadata_json: None,
            }),
        );
        assert!(st.edit_prefill_pending, "details must queue a second prefill");
        drain_prefill(&mut st, &mut tracker, &mut fields);
        assert_eq!(fields[1], "x-api-key: abc");
        assert_eq!(fields[2], "StoredAgent/1.0");
        assert_eq!(fields[3], "https://ref.example/");
        assert_eq!(fields[0], original_url);
        assert_eq!(
            tracker.dirty_mask(),
            0,
            "deferred Change echoes of the late prefill must stay clean"
        );

        // 3. Save with only the URL edited: untouched auth fields are sent as None (keep stored),
        // never Some("") / empty headers that would clear them.
        let new_url = "https://example.com/edited.bin".to_string();
        fields[0] = new_url.clone();
        tracker.note_change(EditPrefillState::URL, &new_url);
        let request = build_edit_update_request(
            "dl-edit".into(),
            fields[0].clone(),
            &fields[1],
            &fields[2],
            &fields[3],
            &fields[4],
            st.edit_reset_progress,
            st.edit_clear_cookies,
            st.edit_clear_headers,
            tracker.dirty_mask(),
        );
        assert_eq!(request.url.as_deref(), Some(new_url.as_str()));
        assert_eq!(request.user_agent, None);
        assert_eq!(request.referrer, None);
        assert_eq!(request.headers, None);
        assert!(!request.clear_headers);
        assert_eq!(request.cookies, None);

        // Editing UA sends only the UA; referrer and headers still keep stored values.
        fields[2] = "CustomAgent/2.0".into();
        tracker.note_change(EditPrefillState::USER_AGENT, &fields[2]);
        let request = build_edit_update_request(
            "dl-edit".into(),
            fields[0].clone(),
            &fields[1],
            &fields[2],
            &fields[3],
            &fields[4],
            false,
            false,
            false,
            tracker.dirty_mask(),
        );
        assert_eq!(request.user_agent.as_deref(), Some("CustomAgent/2.0"));
        assert_eq!(request.referrer, None);
        assert_eq!(request.headers, None);

        // A user edit made before details arrive is never overwritten by the late prefill.
        let mut early = EditPrefillState::default();
        early.note_change(EditPrefillState::USER_AGENT, "Typed/1.0");
        assert_eq!(
            early.begin_prefill(EditPrefillState::USER_AGENT, "Stored".into()),
            None
        );
        // Editing a field and reverting it to the prefilled value is clean again.
        let mut echo = EditPrefillState::default();
        assert_eq!(echo.begin_prefill(EditPrefillState::REFERRER, "R".into()), Some("R".into()));
        echo.note_change(EditPrefillState::REFERRER, "R");
        assert!(!echo.is_dirty(EditPrefillState::REFERRER));
        echo.note_change(EditPrefillState::REFERRER, "RX");
        assert!(echo.is_dirty(EditPrefillState::REFERRER));
        echo.note_change(EditPrefillState::REFERRER, "R");
        assert!(!echo.is_dirty(EditPrefillState::REFERRER));
    }

    #[test]
    fn animation_tick_only_runs_for_active_statuses() {
        let mut st = AppState::default();
        let unknown = |id: &str, status: DownloadStatus| {
            let mut dl = sample_download(id, 1_024, 512, status);
            dl.total_bytes = None;
            dl
        };

        for status in [
            DownloadStatus::Paused,
            DownloadStatus::Failed,
            DownloadStatus::Queued,
            DownloadStatus::Cancelled,
        ] {
            st.push_download(unknown("dl-unknown", status));
            assert!(
                !st.needs_animation_tick(),
                "{status:?} unknown-size row must not animate"
            );
            st.set_downloads(Vec::new());
        }

        st.push_download(sample_download(
            "dl-done",
            1_024,
            1_024,
            DownloadStatus::Completed,
        ));
        assert!(!st.needs_animation_tick());

        for status in [
            DownloadStatus::Downloading,
            DownloadStatus::Probing,
            DownloadStatus::Merging,
        ] {
            st.set_downloads(vec![unknown("dl-active", status)]);
            assert!(
                st.needs_animation_tick(),
                "{status:?} active row must animate"
            );
        }

        // A downloading row with a known total draws a determinate bar and needs no tick.
        st.set_downloads(vec![sample_download(
            "dl-known",
            1_024,
            512,
            DownloadStatus::Downloading,
        )]);
        assert!(!st.needs_animation_tick());
    }

    #[test]
    fn progress_tick_avoids_cloning_completed_rows_and_selected_details() {
        let mut st = AppState::default();
        let done = sample_download("dl-done", 1_024, 1_024, DownloadStatus::Completed);
        st.push_download(done.clone());
        let held = st.downloads[0].clone();
        let ptr = std::sync::Arc::as_ptr(&held);
        st.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: "dl-done".into(),
                downloaded_bytes: 10,
                total_bytes: Some(1_024),
                speed_bps: 99,
                eta_secs: Some(1),
                segments: Vec::new(),
            }],
            global_speed_bps: 99,
        });
        assert_eq!(
            std::sync::Arc::as_ptr(&st.downloads[0]),
            ptr,
            "completed row must not be cloned via Arc::make_mut before the Completed check"
        );
        assert_eq!(st.downloads[0].downloaded_bytes, 1_024);

        // A live selected row updates its details in place through the Arc.
        let live = sample_download("dl-live", 1_024, 0, DownloadStatus::Downloading);
        let mut st2 = AppState::default();
        st2.push_download(live.clone());
        st2.selected_id = Some("dl-live".into());
        st2.selected_details = Some(Arc::new(DownloadDetails {
            snapshot: live,
            redacted_headers: Default::default(),
            user_agent: None,
            referrer: None,
            has_cookies: false,
            retry_log: Vec::new(),
            etag: None,
            last_modified: None,
            content_type: None,
            metadata_json: None,
        }));
        let details_ptr = std::sync::Arc::as_ptr(st2.selected_details.as_ref().unwrap());
        st2.apply_event(DaemonEvent::ProgressBatch {
            items: vec![DownloadProgressTick {
                id: "dl-live".into(),
                downloaded_bytes: 512,
                total_bytes: Some(1_024),
                speed_bps: 2_000,
                eta_secs: Some(1),
                segments: Vec::new(),
            }],
            global_speed_bps: 2_000,
        });
        assert_eq!(
            std::sync::Arc::as_ptr(st2.selected_details.as_ref().unwrap()),
            details_ptr,
            "unique selected_details Arc must update without cloning the details"
        );
        assert_eq!(st2.selected_details.as_ref().unwrap().snapshot.downloaded_bytes, 512);
        assert_eq!(st2.selected_details.as_ref().unwrap().snapshot.speed_bps, 2_000);
    }

    #[test]
    fn push_download_bumps_rev_so_caches_never_read_stale_indices() {
        use magicdown_protocol::DownloadCategory;
        let mut st = AppState::default();
        let mut dl = sample_download("dl-1", 1_024, 512, DownloadStatus::Downloading);
        dl.category = DownloadCategory::Videos;
        st.push_download(dl);
        assert_eq!(st.downloads_rev, 1);
        assert_eq!(st.status_count(StatusFilter::All), 1);
        assert_eq!(st.category_count(DownloadCategory::Videos), 1);
        assert_eq!(st.filtered_downloads().len(), 1);
        let rev_before = st.downloads_rev;
        st.replace_download(0, sample_download("dl-1", 1_024, 1_024, DownloadStatus::Completed));
        assert_eq!(st.downloads_rev, rev_before + 1);
        assert_eq!(st.status_count(StatusFilter::Completed), 1);
        // The replacement keeps the sample's Videos category; counts refresh from the new rev.
        assert_eq!(st.category_count(DownloadCategory::Videos), 1);
    }

    #[test]
    fn category_pattern_validation_rejects_empty_and_trailing_backslash() {
        use crate::views::settings::{category_pattern_error, category_rule_is_valid};
        use magicdown_protocol::CategoryPatternField;
        assert_eq!(
            category_pattern_error(""),
            Some(TextKey::CategoryRulePatternEmpty)
        );
        assert_eq!(
            category_pattern_error("   "),
            Some(TextKey::CategoryRulePatternEmpty)
        );
        assert_eq!(
            category_pattern_error("abc\\"),
            Some(TextKey::CategoryRulePatternInvalid)
        );
        assert_eq!(category_pattern_error("*.zip"), None);
        assert_eq!(category_pattern_error("a\\\\"), None);
        assert_eq!(category_pattern_error("c:\\docs\\*"), None);

        let mut draft = CategoryRuleDraft::new();
        assert!(!category_rule_is_valid(&draft), "blank new pattern is invalid");
        draft.patterns[0].pattern = "*.pdf".into();
        assert!(category_rule_is_valid(&draft));
        draft.patterns.push(CategoryPattern {
            field: CategoryPatternField::Url,
            pattern: "bad\\".into(),
        });
        assert!(!category_rule_is_valid(&draft));
        draft.patterns.clear();
        assert!(!category_rule_is_valid(&draft));
    }
}

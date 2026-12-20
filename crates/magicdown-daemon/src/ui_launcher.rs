use magicdown_core::category::{
    CategoryMatchInput, SaveDirSource, infer_name_from_url, resolve_category, resolve_save_dir,
};
use magicdown_core::probe::validate_save_dir;
use magicdown_core::sanitize_windows_filename;
use magicdown_protocol::{
    AddDownloadRequest, AppSettings, DaemonEvent, DownloadCategory, DownloadTaskKind,
    PendingAddPayload,
};
use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;
use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;

/// Maximum pending capture requests kept in memory before the oldest is evicted (FIFO).
const PENDING_ADD_MAX: usize = 64;
/// A capture request the user never answered is dropped after this long.
const PENDING_ADD_TTL: Duration = Duration::from_secs(600);

struct PendingEntry {
    created: Instant,
    /// Monotonic insertion order so eviction is FIFO, not HashMap order.
    order: u64,
    req: AddDownloadRequest,
}

/// Pending capture requests keyed by opaque id, bounded by TTL and FIFO capacity.
#[derive(Default)]
struct PendingAdds {
    entries: HashMap<String, PendingEntry>,
    next_order: u64,
}

impl PendingAdds {
    fn purge_expired(&mut self, now: Instant) {
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.created) < PENDING_ADD_TTL);
    }

    fn insert(&mut self, id: String, req: AddDownloadRequest, now: Instant) {
        self.purge_expired(now);
        while self.entries.len() >= PENDING_ADD_MAX {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.order)
                .map(|(key, _)| key.clone())
            else {
                break;
            };
            self.entries.remove(&oldest);
        }
        let order = self.next_order;
        self.next_order = self.next_order.wrapping_add(1);
        self.entries.insert(
            id,
            PendingEntry {
                created: now,
                order,
                req,
            },
        );
    }

    fn get(&mut self, id: &str, now: Instant) -> Option<&AddDownloadRequest> {
        self.purge_expired(now);
        self.entries.get(id).map(|entry| &entry.req)
    }

    fn take(&mut self, id: &str, now: Instant) -> Option<AddDownloadRequest> {
        self.purge_expired(now);
        self.entries.remove(id).map(|entry| entry.req)
    }

    fn discard(&mut self, id: &str) {
        self.entries.remove(id);
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// Manages pending confirmation payloads (by UUID, never passing URLs on CLI args)
/// and launches or focuses `magicdown-ui.exe`.
#[derive(Clone)]
pub struct UiLauncher {
    connected_ui_pid: Arc<AtomicU32>,
    /// Number of live desktop-UI pipe connections. Presence must not depend on the client PID:
    /// `GetNamedPipeClientProcessId` can fail, and a missed PID would resurrect daemon balloons.
    ui_clients: Arc<AtomicU32>,
    pending_adds: Arc<Mutex<PendingAdds>>,
}

impl UiLauncher {
    pub fn new() -> Self {
        Self {
            connected_ui_pid: Arc::new(AtomicU32::new(0)),
            ui_clients: Arc::new(AtomicU32::new(0)),
            pending_adds: Arc::new(Mutex::new(PendingAdds::default())),
        }
    }

    /// Marks one desktop-UI pipe connection as live.
    pub fn ui_client_connected(&self) {
        self.ui_clients.fetch_add(1, Ordering::Relaxed);
    }

    /// Marks a desktop-UI pipe connection as closed. Returns whether any UI is still connected.
    pub fn ui_client_disconnected(&self) -> bool {
        let _ = self
            .ui_clients
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |count| {
                Some(count.saturating_sub(1))
            });
        self.is_ui_connected()
    }

    /// True while at least one desktop UI is connected to the daemon.
    pub fn is_ui_connected(&self) -> bool {
        self.ui_clients.load(Ordering::Relaxed) > 0
    }

    pub fn set_connected_ui_pid(&self, pid: u32) {
        self.connected_ui_pid.store(pid, Ordering::Relaxed);
    }

    pub fn connected_ui_pid(&self) -> u32 {
        self.connected_ui_pid.load(Ordering::Relaxed)
    }

    pub fn clear_connected_ui_pid(&self, pid: u32) {
        let _ = self
            .connected_ui_pid
            .compare_exchange(pid, 0, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Stores a pending confirmation request in memory and returns its UUIDv7.
    pub async fn store_pending_add(&self, req: AddDownloadRequest) -> String {
        let id = Uuid::now_v7().to_string();
        let mut map = self.pending_adds.lock().await;
        map.insert(id.clone(), req, Instant::now());
        id
    }

    /// Returns a redacted `PendingAddPayload` for UI display (raw cookies/headers stay in daemon).
    pub async fn get_pending_add(
        &self,
        id: &str,
        settings: &AppSettings,
    ) -> Option<PendingAddPayload> {
        let mut map = self.pending_adds.lock().await;
        let req = map.get(id, Instant::now())?;
        let hint = req.filename_hint.as_deref().map(sanitize_windows_filename);
        let initial_name = hint
            .clone()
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
                    DownloadCategory::Music
                }
            }
            DownloadTaskKind::Media { .. } => {
                if rule_matched {
                    rule_decision.category
                } else {
                    DownloadCategory::Videos
                }
            }
            DownloadTaskKind::Http => rule_decision.category,
        });
        let rule_folder = if category_pinned {
            None
        } else {
            rule_decision.folder.as_deref()
        };
        let (chosen_dir, dir_source) = resolve_save_dir(
            req.save_dir.as_deref(),
            rule_folder,
            &settings.category_dirs,
            category,
            &settings.default_download_dir,
        );
        // Capture-pending adds originate from the browser bridge and stay under the root unless
        // the user later enters an explicit folder in the trusted desktop dialog.
        let save_dir = match dir_source {
            SaveDirSource::Default => validate_save_dir(
                None,
                &settings.default_download_dir,
                true,
            ),
            SaveDirSource::Request => validate_save_dir(
                Some(&chosen_dir),
                &settings.default_download_dir,
                true,
            ),
            SaveDirSource::Rule | SaveDirSource::Category => match validate_save_dir(
                Some(&chosen_dir),
                &settings.default_download_dir,
                true,
            ) {
                Ok(path) => Ok(path),
                Err(err) => {
                    tracing::warn!(
                        folder = %chosen_dir.display(),
                        root = %settings.default_download_dir.display(),
                        source = ?dir_source,
                        error = %err,
                        "configured save folder outside download root; falling back to root"
                    );
                    validate_save_dir(None, &settings.default_download_dir, true)
                }
            },
        }
        .unwrap_or_else(|_| settings.default_download_dir.clone());
        Some(PendingAddPayload {
            pending_add_id: id.to_string(),
            url: req.url.clone(),
            filename_hint: hint,
            category,
            save_dir,
            task_kind: req.task_kind.clone(),
            has_auth_context: req.cookies.is_some() || !req.headers.is_empty(),
            total_bytes: req.capture.as_ref().and_then(|c| c.total_bytes),
            resumable: req.capture.as_ref().and_then(|c| c.resumable),
            mime: req.capture.as_ref().and_then(|c| c.mime.clone()),
            source_host: req
                .capture
                .as_ref()
                .and_then(|c| c.source_host.clone())
                .or_else(|| req.referrer.as_deref().and_then(host_of_url)),
            source_label: req.capture.as_ref().and_then(|c| c.source_label.clone()),
        })
    }

    pub async fn take_pending_add(&self, id: &str) -> Option<AddDownloadRequest> {
        self.pending_adds.lock().await.take(id, Instant::now())
    }

    /// Puts a taken request back under its original id when the confirm was rejected, so a
    /// correction in the still-open dialog can retry instead of hitting `not_found`.
    pub async fn restore_pending_add(&self, id: &str, req: AddDownloadRequest) {
        self.pending_adds
            .lock()
            .await
            .insert(id.to_string(), req, Instant::now());
    }

    pub async fn discard_pending_add(&self, id: &str) {
        self.pending_adds.lock().await.discard(id);
    }

    /// Drops every pending capture request (last UI disconnected).
    pub async fn clear_pending_adds(&self) {
        self.pending_adds.lock().await.clear();
    }

    /// Tray "Settings…": focuses the running UI on its Settings dialog, or launches the UI with
    /// `--open-settings`.
    pub fn show_settings(&self, events_tx: &broadcast::Sender<DaemonEvent>) {
        let pid = self.connected_ui_pid.load(Ordering::Relaxed);
        if pid != 0 {
            unsafe {
                let _ = AllowSetForegroundWindow(pid);
            }
            let _ = events_tx.send(DaemonEvent::OpenSettings);
            return;
        }
        let ui_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("magicdown-ui.exe")))
            .unwrap_or_else(|| std::path::PathBuf::from("magicdown-ui.exe"));
        if let Err(e) = Command::new(&ui_exe).arg("--open-settings").spawn() {
            tracing::warn!("failed to launch {}: {e}", ui_exe.display());
        }
    }

    /// Focuses an already-connected `magicdown-ui.exe` (after granting foreground permission)
    /// or spawns a fresh `magicdown-ui.exe` with `--pending-add <uuid>` if provided.
    pub fn show_or_launch_ui(
        &self,
        pending_add_id: Option<String>,
        events_tx: &broadcast::Sender<DaemonEvent>,
    ) {
        let pid = self.connected_ui_pid.load(Ordering::Relaxed);
        if pid != 0 {
            unsafe {
                let _ = AllowSetForegroundWindow(pid);
            }
            let _ = events_tx.send(DaemonEvent::FocusWindow { pending_add_id });
            return;
        }

        let ui_exe = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("magicdown-ui.exe")))
            .unwrap_or_else(|| std::path::PathBuf::from("magicdown-ui.exe"));

        let mut cmd = Command::new(&ui_exe);
        if let Some(pid_str) = pending_add_id {
            // Security invariant: never pass raw URLs on CLI args; pass opaque UUID only.
            cmd.args(["--pending-add", &pid_str]);
        }
        if let Err(e) = cmd.spawn() {
            tracing::warn!("failed to launch {}: {e}", ui_exe.display());
        }
    }
}

fn host_of_url(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, tail)| tail).unwrap_or(url);
    let host = rest.split('/').next()?.split(':').next()?;
    (!host.is_empty()).then(|| host.to_string())
}

#[cfg(test)]
mod tests {
    use super::{PENDING_ADD_MAX, PENDING_ADD_TTL, PendingAdds};
    use magicdown_protocol::AddDownloadRequest;
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};

    fn req(url: &str) -> AddDownloadRequest {
        AddDownloadRequest {
            url: url.to_string(),
            filename_hint: None,
            save_dir: None,
            capture: None,
            note: None,
            headers: BTreeMap::new(),
            cookies: None,
            referrer: None,
            user_agent: None,
            connections: None,
            category: None,
            start_immediately: true,
            confirm_in_ui: false,
            bulk_confirmed: false,
            task_kind: Default::default(),
            expected_sha256: None,
            queue_id: None,
            client_profile: None,
        }
    }

    #[tokio::test]
    async fn pending_payload_carries_resolved_rule_folder_with_root_containment() {
        use super::UiLauncher;
        use magicdown_protocol::{
            AppSettings, CategoryPattern, CategoryPatternField, CategoryRule, DownloadCategory,
        };
        use std::path::PathBuf;

        let base =
            std::env::temp_dir().join(format!("magicdown-pending-dir-{}", uuid::Uuid::now_v7()));
        let root = base.join("root");
        let rule_dir = root.join("RuleArchives");
        let outside_dir = base.join("Outside");
        std::fs::create_dir_all(&base).unwrap();
        let launcher = UiLauncher::new();

        let mut settings = AppSettings::default();
        settings.default_download_dir = root.clone();
        settings.category_rules.push(CategoryRule {
            id: "archives".into(),
            name: "archives".into(),
            patterns: vec![CategoryPattern {
                field: CategoryPatternField::Url,
                pattern: "*example.com*".into(),
            }],
            match_all: false,
            category: DownloadCategory::Archives,
            folder: Some(rule_dir.clone()),
            enabled: true,
        });

        let id = launcher
            .store_pending_add(req("https://example.com/file.zip"))
            .await;
        let payload = launcher.get_pending_add(&id, &settings).await.unwrap();
        assert_eq!(payload.category, DownloadCategory::Archives);
        assert_eq!(payload.save_dir, std::fs::canonicalize(&rule_dir).unwrap());

        // Browser capture adds stay under root: a rule folder outside it falls back to root.
        settings.category_rules[0].folder = Some(outside_dir);
        let id = launcher
            .store_pending_add(req("https://example.com/file.zip"))
            .await;
        let payload = launcher.get_pending_add(&id, &settings).await.unwrap();
        assert_eq!(payload.save_dir, std::fs::canonicalize(&root).unwrap());

        // A caller-chosen category different from the rule discards the rule folder.
        settings.category_rules[0].folder = Some(rule_dir.clone());
        let mut chosen = req("https://example.com/file.zip");
        chosen.category = Some(DownloadCategory::Documents);
        settings
            .category_dirs
            .insert("documents".into(), root.join("Docs"));
        let id = launcher.store_pending_add(chosen).await;
        let payload = launcher.get_pending_add(&id, &settings).await.unwrap();
        assert_eq!(payload.category, DownloadCategory::Documents);
        assert_eq!(
            payload.save_dir,
            std::fs::canonicalize(root.join("Docs")).unwrap()
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn pending_adds_evict_oldest_first_and_expire_stale_entries() {
        let start = Instant::now();
        let mut adds = PendingAdds::default();
        for ix in 0..PENDING_ADD_MAX + 2 {
            adds.insert(format!("id-{ix}"), req(&format!("https://x/{ix}")), start);
        }
        assert_eq!(adds.entries.len(), PENDING_ADD_MAX);
        // The two oldest slots are evicted; the newest ones remain.
        assert!(adds.get("id-0", start).is_none());
        assert!(adds.get("id-1", start).is_none());
        assert!(adds.get("id-2", start).is_some());
        assert!(adds.get(&format!("id-{}", PENDING_ADD_MAX + 1), start).is_some());

        // An unanswered request expires after the TTL.
        let later = start + PENDING_ADD_TTL + Duration::from_secs(1);
        assert!(adds.take("id-2", later).is_none());
        assert!(adds.entries.is_empty());

        // A fresh request is still retrievable at the same instant.
        adds.insert("fresh".into(), req("https://x/fresh"), later);
        assert!(adds.take("fresh", later + Duration::from_secs(5)).is_some());
    }
}

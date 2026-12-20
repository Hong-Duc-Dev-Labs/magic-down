//! Core multi-connection HTTP/HTTPS download engine and SQLite WAL storage for Magic Down.

pub mod batch;
pub mod category;
pub mod clipboard;
pub mod db;
pub mod fs_win;
pub mod ftp_worker;
pub mod grabber;
pub mod http_client;
pub mod manager;
pub mod media;
pub mod nmh_registry;
pub mod probe;
pub mod proxy;
pub mod scheduler;
pub mod throttle;
pub mod updater;
pub mod worker;

pub use batch::{BatchError, expand_batch_pattern, export_download_list, parse_import_list};
pub use clipboard::extract_clipboard_url_candidate;
pub use db::{DbActor, default_app_data_dir, default_db_path};
pub use grabber::{GrabberError, scan_site};
pub use http_client::{HttpClientFactory, apply_profile_to_auth, resolve_profile};
pub use magicdown_protocol as protocol;
pub use manager::{DownloadAddPolicy, DownloadManager, ManagerError, StatusNotifyHook, TerminalNotification};
pub use media::{
    MediaError, MediaProbeCache, inspect_media_tools, install_media_tool, is_ytdlp_verified,
    normalize_media_url, probe_media, probe_media_with_auth, run_media_download_with_auth,
    run_media_download_with_options, select_acceleratable_direct_url, validate_media_url,
};
pub use nmh_registry::{
    NmhRegistrationReport, nmh_manifest_dir, register_native_messaging_hosts, resolve_nmh_exe_path,
    unregister_native_messaging_hosts, write_nmh_manifests,
};
pub use probe::{AuthContext, ProbeError, sanitize_windows_filename, validate_save_dir};
pub use updater::{
    UpdateError, check_for_updates, compute_file_sha256, default_updates_dir,
    download_and_verify_update, is_newer_version, launch_silent_installer,
    parse_github_release_json, parse_semver, parse_sha256sums, validate_trusted_update_url,
    verify_file_sha256,
};

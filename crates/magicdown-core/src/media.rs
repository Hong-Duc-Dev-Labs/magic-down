use crate::db::default_app_data_dir;
use crate::fs_win::is_reparse_point;
use crate::probe::{AuthContext, send_with_safe_redirects, validate_url_target};
use crate::proxy::build_http_client_async;
use magicdown_protocol::{
    MediaDownloadOptions, MediaFormatOption, MediaProbeResult, MediaToolInfo, MediaToolKind,
    MediaToolSource, MediaToolsStatus, ProxyConfig,
};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::watch;
use url::Url;
use uuid::Uuid;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
    SetInformationJobObject,
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Default TTL (30 minutes) for cached `yt-dlp` probe results.
pub const MEDIA_PROBE_CACHE_TTL: Duration = Duration::from_secs(30 * 60);
/// Maximum number of cached media probe entries kept in daemon memory.
pub const MEDIA_PROBE_CACHE_MAX_ENTRIES: usize = 64;

#[derive(Clone)]
struct CachedMediaProbe {
    result: MediaProbeResult,
    cached_at: Instant,
}

/// Bounded in-memory TTL cache for `yt-dlp` media probe results, keyed by
/// canonical normalized URL + SHA-256 auth fingerprint (never storing raw cookies).
#[derive(Clone)]
pub struct MediaProbeCache {
    entries: Arc<Mutex<HashMap<String, CachedMediaProbe>>>,
    in_flight: Arc<Mutex<HashSet<String>>>,
    ttl: Duration,
    max_entries: usize,
}

impl Default for MediaProbeCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaProbeCache {
    pub fn new() -> Self {
        Self::with_limits(MEDIA_PROBE_CACHE_TTL, MEDIA_PROBE_CACHE_MAX_ENTRIES)
    }

    pub fn with_limits(ttl: Duration, max_entries: usize) -> Self {
        Self {
            entries: Arc::new(Mutex::new(HashMap::new())),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
            ttl,
            max_entries: max_entries.max(1),
        }
    }

    /// Computes a stable cache key from the normalized URL and a SHA-256 digest of auth context.
    pub fn cache_key(url: &str, auth: &AuthContext) -> String {
        let base = validate_media_url(url)
            .map(|u| normalize_media_url(&u).to_string())
            .unwrap_or_else(|_| url.trim().to_string());
        let mut hasher = Sha256::new();
        if let Some(c) = auth.cookies.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            hasher.update(b"cookie:");
            hasher.update(c.as_bytes());
        }
        if let Some(r) = auth.referrer.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            hasher.update(b"|ref:");
            hasher.update(r.as_bytes());
        }
        if let Some(ua) = auth.user_agent.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            hasher.update(b"|ua:");
            hasher.update(ua.as_bytes());
        }
        let auth_fp = hex::encode(hasher.finalize());
        format!("{base}|{}", &auth_fp[..16])
    }

    pub fn get(&self, url: &str, auth: &AuthContext) -> Option<MediaProbeResult> {
        let key = Self::cache_key(url, auth);
        let now = Instant::now();
        let mut map = self.entries.lock().ok()?;
        if let Some(entry) = map.get(&key) {
            if now.duration_since(entry.cached_at) < self.ttl {
                return Some(entry.result.clone());
            }
            map.remove(&key);
        }
        None
    }

    pub fn insert(&self, url: &str, auth: &AuthContext, result: MediaProbeResult) {
        let key = Self::cache_key(url, auth);
        let now = Instant::now();
        let Ok(mut map) = self.entries.lock() else {
            return;
        };
        if map.len() >= self.max_entries {
            map.retain(|_, v| now.duration_since(v.cached_at) < self.ttl);
            while map.len() >= self.max_entries {
                if let Some(oldest) = map
                    .iter()
                    .min_by_key(|(_, v)| v.cached_at)
                    .map(|(k, _)| k.clone())
                {
                    map.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        map.insert(
            key,
            CachedMediaProbe {
                result,
                cached_at: now,
            },
        );
    }

    /// Removes expired entries; called during daemon idle cleanup to keep RAM footprint minimal.
    pub fn purge_expired(&self) {
        let now = Instant::now();
        if let Ok(mut map) = self.entries.lock() {
            map.retain(|_, v| now.duration_since(v.cached_at) < self.ttl);
        }
    }

    /// Returns a cached probe result if fresh, otherwise executes `probe_media_with_auth` and caches it.
    pub async fn probe_or_cached(
        &self,
        url: &str,
        auth: &AuthContext,
    ) -> Result<MediaProbeResult, MediaError> {
        self.probe_or_cached_with_policy(url, auth, false).await
    }

    /// SSRF-aware cached media probe: validates `url` against `allow_local_network` before
    /// returning cached results or spawning `yt-dlp.exe`.
    pub async fn probe_or_cached_with_policy(
        &self,
        url: &str,
        auth: &AuthContext,
        allow_local_network: bool,
    ) -> Result<MediaProbeResult, MediaError> {
        let valid = validate_media_url(url)?;
        let normalized = normalize_media_url(&valid);
        validate_url_target(normalized.as_str(), allow_local_network)
            .await
            .map_err(|e| MediaError::BlockedTarget(e.to_string()))?;

        if let Some(cached) = self.get(url, auth) {
            return Ok(cached);
        }
        let res = probe_media_with_auth_and_policy(url, auth, allow_local_network).await?;
        self.insert(url, auth, res.clone());
        Ok(res)
    }

    /// Spawns a deduplicated background pre-probe if the URL is not already cached or in flight.
    pub fn preprobe_background(&self, url: String, auth: AuthContext) {
        if self.get(&url, &auth).is_some() {
            return;
        }
        let key = Self::cache_key(&url, &auth);
        {
            let Ok(mut guard) = self.in_flight.lock() else {
                return;
            };
            if !guard.insert(key.clone()) {
                return;
            }
        }
        let cache = self.clone();
        tokio::spawn(async move {
            if let Ok(res) = probe_media_with_auth(&url, &auth).await {
                cache.insert(&url, &auth, res);
            }
            if let Ok(mut guard) = cache.in_flight.lock() {
                guard.remove(&key);
            }
        });
    }
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("invalid media url: {0}")]
    InvalidUrl(String),
    #[error("disallowed scheme '{0}' (only http/https allowed)")]
    DisallowedScheme(String),
    #[error("blocked media target: {0}")]
    BlockedTarget(String),
    #[error("argument injection rejected: url cannot start with '-'")]
    ArgumentInjection,
    #[error("invalid media format selector: {0}")]
    InvalidFormat(String),
    #[error("tool '{0}' not found in %LOCALAPPDATA%\\MagicDown\\tools\\")]
    ToolNotFound(String),
    #[error("tool '{0}' failed SHA-256 verification: {1}")]
    ChecksumMismatch(String, String),
    #[error("media tool failed: {0}")]
    ExecutionFailed(String),
    #[error("cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// RAII wrapper around a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
/// Dropping this guard immediately terminates `yt-dlp.exe` and any grandchild `ffmpeg.exe`.
pub struct ProcessJobGuard {
    handle: HANDLE,
}

unsafe impl Send for ProcessJobGuard {}
unsafe impl Sync for ProcessJobGuard {}

impl ProcessJobGuard {
    pub fn new() -> std::io::Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(err);
        }
        Ok(Self { handle })
    }

    pub fn assign(&self, process_handle: HANDLE) -> std::io::Result<()> {
        let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }
}

impl Drop for ProcessJobGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

/// Validates a `yt-dlp` format selector string against CLI injection.
pub fn validate_format_id(fid: &str) -> Result<&str, MediaError> {
    let trimmed = fid.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.starts_with('-') {
        return Err(MediaError::InvalidFormat(fid.to_string()));
    }
    let valid_chars = trimmed.chars().all(|c| {
        c.is_ascii_alphanumeric()
            || matches!(c, '_' | '+' | '/' | '[' | ']' | '<' | '=' | '.' | '-' | ',')
    });
    if !valid_chars {
        return Err(MediaError::InvalidFormat(fid.to_string()));
    }
    Ok(trimmed)
}

/// Validates an audio extraction target against a strict allowlist.
pub fn validate_audio_format(fmt: &str) -> Result<&'static str, MediaError> {
    match fmt.trim().to_ascii_lowercase().as_str() {
        "mp3" => Ok("mp3"),
        "m4a" => Ok("m4a"),
        "opus" => Ok("opus"),
        "wav" => Ok("wav"),
        _ => Err(MediaError::InvalidFormat(fmt.to_string())),
    }
}

/// Validates an audio bitrate preset against a strict allowlist for `--audio-quality`.
pub fn validate_audio_bitrate(raw: &str) -> Result<&'static str, MediaError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "320k" | "320" => Ok("320K"),
        "192k" | "192" => Ok("192K"),
        "128k" | "128" => Ok("128K"),
        "0" | "best" => Ok("0"),
        _ => Err(MediaError::InvalidFormat(raw.to_string())),
    }
}

fn is_http_url(raw: &str) -> bool {
    raw.starts_with("http://") || raw.starts_with("https://")
}

/// Parses `yt-dlp --dump-single-json` output into `MediaProbeResult`.
pub fn parse_probe_json(val: &serde_json::Value) -> MediaProbeResult {
    let title = val
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Untitled Media")
        .to_string();
    let uploader = val
        .get("uploader")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let duration_secs = val.get("duration").and_then(|v| v.as_f64()).map(|d| d as u64);

    let thumbnail = val
        .get("thumbnail")
        .and_then(|v| v.as_str())
        .filter(|u| is_http_url(u))
        .map(str::to_string)
        .or_else(|| {
            val.get("thumbnails")
                .and_then(|v| v.as_array())
                .and_then(|arr| {
                    arr.iter()
                        .rev()
                        .filter_map(|t| t.get("url").and_then(|u| u.as_str()))
                        .find(|u| is_http_url(u))
                        .map(str::to_string)
                })
        });

    let mut formats = Vec::new();
    if let Some(arr) = val.get("formats").and_then(|v| v.as_array()) {
        for f in arr {
            let Some(fid) = f.get("format_id").and_then(|v| v.as_str()) else {
                continue;
            };
            let ext = f
                .get("ext")
                .and_then(|v| v.as_str())
                .unwrap_or("mp4")
                .to_string();
            let resolution = f
                .get("resolution")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let filesize_approx = f
                .get("filesize")
                .or_else(|| f.get("filesize_approx"))
                .and_then(|v| v.as_u64());
            let note = f
                .get("format_note")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let height = f
                .get("height")
                .and_then(|v| v.as_u64())
                .and_then(|h| u32::try_from(h).ok());
            let fps = f
                .get("fps")
                .and_then(|v| v.as_f64())
                .filter(|v| *v > 0.0)
                .map(|v| v.round() as u32);
            let vcodec = f.get("vcodec").and_then(|v| v.as_str());
            let acodec = f.get("acodec").and_then(|v| v.as_str());
            let has_video = vcodec.is_some_and(|c| !c.is_empty() && c != "none")
                || (vcodec.is_none() && height.is_some());
            let has_audio = acodec.is_some_and(|c| !c.is_empty() && c != "none");
            let direct_url = f
                .get("url")
                .and_then(|v| v.as_str())
                .filter(|u| is_http_url(u))
                .map(str::to_string);
            let protocol = f
                .get("protocol")
                .and_then(|v| v.as_str())
                .map(str::to_string);

            formats.push(MediaFormatOption {
                format_id: fid.to_string(),
                ext,
                resolution,
                filesize_approx,
                note,
                height,
                fps,
                has_video,
                has_audio,
                direct_url,
                protocol,
            });
        }
    }

    MediaProbeResult {
        title,
        uploader,
        duration_secs,
        thumbnail,
        formats,
    }
}

/// Normalizes media page URLs so `yt-dlp` extractors match reliably
/// (e.g. `rednote.com` -> `www.xiaohongshu.com` while preserving path and query tokens).
pub fn normalize_media_url(valid: &Url) -> Url {
    let mut out = valid.clone();
    if let Some(host) = valid.host_str().map(|h| h.to_ascii_lowercase())
        && (host == "rednote.com" || host.ends_with(".rednote.com"))
    {
        let _ = out.set_scheme("https");
        let _ = out.set_host(Some("www.xiaohongshu.com"));
    }
    out
}

fn sanitize_header_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 2048
        || trimmed.contains('\r')
        || trimmed.contains('\n')
        || trimmed.contains('\0')
    {
        return None;
    }
    Some(trimmed.to_string())
}

fn sanitize_cookie_token(raw: &str) -> String {
    raw.chars()
        .filter(|c| !matches!(c, '\r' | '\n' | '\t' | '\0'))
        .collect()
}

/// RAII temporary Netscape cookie file for `yt-dlp --cookies`, removed automatically on drop.
pub struct TempCookieFile {
    path: PathBuf,
}

impl TempCookieFile {
    pub fn from_auth(url: &Url, auth: &AuthContext) -> Option<Self> {
        let raw_cookies = auth.cookies.as_deref()?.trim();
        if raw_cookies.is_empty() {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let domains: Vec<String> = if host == "xiaohongshu.com"
            || host.ends_with(".xiaohongshu.com")
            || host == "rednote.com"
            || host.ends_with(".rednote.com")
        {
            vec![".xiaohongshu.com".to_string(), ".rednote.com".to_string()]
        } else {
            let parts: Vec<&str> = host.split('.').collect();
            let base = if parts.len() >= 2 {
                format!(".{}", parts[parts.len() - 2..].join("."))
            } else {
                host.clone()
            };
            if base == host {
                vec![host]
            } else {
                vec![base, host]
            }
        };

        let mut lines = vec!["# Netscape HTTP Cookie File".to_string()];
        let mut count = 0usize;
        for pair in raw_cookies.split(';') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            let name = sanitize_cookie_token(k.trim());
            let val = sanitize_cookie_token(v.trim());
            if name.is_empty() {
                continue;
            }
            for domain in &domains {
                lines.push(format!("{domain}\tTRUE\t/\tTRUE\t0\t{name}\t{val}"));
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }

        let path = std::env::temp_dir().join(format!("magicdown-cookies-{}.txt", Uuid::now_v7()));
        if std::fs::write(&path, lines.join("\n")).is_err() {
            return None;
        }
        Some(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempCookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn default_referer_for_url(url: &Url) -> Option<&'static str> {
    let host = url.host_str()?.to_ascii_lowercase();
    if host == "xiaohongshu.com"
        || host.ends_with(".xiaohongshu.com")
        || host == "rednote.com"
        || host.ends_with(".rednote.com")
    {
        Some("https://www.xiaohongshu.com/")
    } else if host == "bilibili.com" || host.ends_with(".bilibili.com") {
        Some("https://www.bilibili.com/")
    } else if host == "douyin.com" || host.ends_with(".douyin.com") {
        Some("https://www.douyin.com/")
    } else if host == "weibo.com"
        || host.ends_with(".weibo.com")
        || host == "weibo.cn"
        || host.ends_with(".weibo.cn")
    {
        Some("https://weibo.com/")
    } else {
        None
    }
}

fn append_auth_args(
    args: &mut Vec<String>,
    url: &Url,
    auth: &AuthContext,
    cookie_file: Option<&Path>,
) {
    if let Some(cf) = cookie_file {
        args.push("--cookies".to_string());
        args.push(cf.to_string_lossy().into_owned());
    }
    if let Some(ua) = auth.user_agent.as_deref().and_then(sanitize_header_value) {
        args.push("--user-agent".to_string());
        args.push(ua);
    }

    let referer = auth
        .referrer
        .as_deref()
        .or_else(|| auth.headers.get("Referer").map(String::as_str))
        .or_else(|| auth.headers.get("referer").map(String::as_str))
        .and_then(sanitize_header_value)
        .filter(|r| is_http_url(r))
        .or_else(|| default_referer_for_url(url).map(str::to_string));

    if let Some(ref_val) = referer {
        args.push("--add-header".to_string());
        args.push(format!("Referer:{ref_val}"));
    }

    for (k, v) in &auth.headers {
        let allowed = k.eq_ignore_ascii_case("Origin") || k.eq_ignore_ascii_case("Accept-Language");
        if allowed && let Some(safe_v) = sanitize_header_value(v) {
            args.push("--add-header".to_string());
            args.push(format!("{k}:{safe_v}"));
        }
    }
}

/// Returns a direct progressive HTTP/HTTPS URL if the requested format is a single plain-HTTP
/// file (non-HLS, non-DASH) and no yt-dlp post-processing options require sidecar merging.
pub fn select_acceleratable_direct_url(
    probe: &MediaProbeResult,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    options: MediaDownloadOptions,
) -> Option<String> {
    if !options.accelerate_http
        || audio_format.is_some_and(|s| !s.trim().is_empty())
        || options.subtitles
        || options.chapters
        || options.sponsorblock
    {
        return None;
    }

    let is_plain_http = |f: &MediaFormatOption| -> bool {
        let Some(url) = f.direct_url.as_deref() else {
            return false;
        };
        if !is_http_url(url) {
            return false;
        }
        let lower_url = url.to_ascii_lowercase();
        if lower_url.contains(".m3u8") || lower_url.contains(".mpd") {
            return false;
        }
        match f.protocol.as_deref().map(|p| p.to_ascii_lowercase()) {
            Some(p) => p == "http" || p == "https",
            None => true,
        }
    };

    if let Some(fid) = format_id.map(str::trim).filter(|s| !s.is_empty()) {
        // Composite selectors (e.g. bestvideo+bestaudio) require ffmpeg muxing via yt-dlp.
        if fid.contains('+') {
            return None;
        }
        return probe
            .formats
            .iter()
            .find(|f| f.format_id == fid && is_plain_http(f))
            .and_then(|f| f.direct_url.clone());
    }

    probe
        .formats
        .iter()
        .filter(|f| f.has_video && f.has_audio && is_plain_http(f))
        .max_by_key(|f| f.height.unwrap_or(0))
        .and_then(|f| f.direct_url.clone())
}

fn append_deno_args(args: &mut Vec<String>, deno: Option<&Path>) {
    if let Some(deno_path) = deno {
        let raw = deno_path.to_string_lossy();
        if !raw.is_empty() && !raw.contains('\r') && !raw.contains('\n') && !raw.contains('\0') {
            args.push("--js-runtimes".to_string());
            args.push(format!("deno:{raw}"));
        }
    }
}

/// Builds hardened `yt-dlp.exe` arguments for video download or audio extraction.
pub fn build_ytdlp_download_args(
    valid_url: &Url,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    audio_bitrate: Option<&str>,
    output_tmpl: &Path,
    ffmpeg: Option<&Path>,
) -> Result<Vec<String>, MediaError> {
    build_ytdlp_download_args_with_options(
        valid_url,
        format_id,
        audio_format,
        audio_bitrate,
        output_tmpl,
        ffmpeg,
        None,
        MediaDownloadOptions::default(),
        &AuthContext::default(),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_ytdlp_download_args_with_auth(
    valid_url: &Url,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    audio_bitrate: Option<&str>,
    output_tmpl: &Path,
    ffmpeg: Option<&Path>,
    auth: &AuthContext,
    cookie_file: Option<&Path>,
) -> Result<Vec<String>, MediaError> {
    build_ytdlp_download_args_with_options(
        valid_url,
        format_id,
        audio_format,
        audio_bitrate,
        output_tmpl,
        ffmpeg,
        None,
        MediaDownloadOptions::default(),
        auth,
        cookie_file,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_ytdlp_download_args_with_options(
    valid_url: &Url,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    audio_bitrate: Option<&str>,
    output_tmpl: &Path,
    ffmpeg: Option<&Path>,
    deno: Option<&Path>,
    options: MediaDownloadOptions,
    auth: &AuthContext,
    cookie_file: Option<&Path>,
) -> Result<Vec<String>, MediaError> {
    let normalized = normalize_media_url(valid_url);
    let mut args = vec![
        "--ignore-config".to_string(),
        "--no-exec".to_string(),
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
        "--socket-timeout".to_string(),
        "15".to_string(),
        "--concurrent-fragments".to_string(),
        "8".to_string(),
        "--newline".to_string(),
        "--progress-template".to_string(),
        "download:MDPROG|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s".to_string(),
        "-o".to_string(),
        output_tmpl.to_string_lossy().into_owned(),
    ];

    append_deno_args(&mut args, deno);
    append_auth_args(&mut args, &normalized, auth, cookie_file);

    if let Some(ff) = ffmpeg {
        args.push("--ffmpeg-location".to_string());
        args.push(ff.to_string_lossy().into_owned());
    }

    if options.subtitles {
        args.push("--write-subs".to_string());
        args.push("--embed-subs".to_string());
    }
    if options.chapters {
        args.push("--embed-chapters".to_string());
    }
    if options.sponsorblock {
        args.push("--sponsorblock-remove".to_string());
        args.push("sponsor".to_string());
    }

    if let Some(af_raw) = audio_format.filter(|s| !s.trim().is_empty()) {
        let af = validate_audio_format(af_raw)?;
        if ffmpeg.is_none() {
            return Err(MediaError::ToolNotFound("ffmpeg.exe".into()));
        }
        let quality = match audio_bitrate.filter(|s| !s.trim().is_empty()) {
            Some(b) => validate_audio_bitrate(b)?,
            None => "0",
        };
        args.push("-x".to_string());
        args.push("--audio-format".to_string());
        args.push(af.to_string());
        args.push("--audio-quality".to_string());
        args.push(quality.to_string());
    } else if let Some(fid_raw) = format_id.filter(|s| !s.trim().is_empty()) {
        let fid = validate_format_id(fid_raw)?;
        args.push("-f".to_string());
        args.push(fid.to_string());
        if ffmpeg.is_some() {
            args.push("--merge-output-format".to_string());
            args.push("mp4".to_string());
        }
    } else if ffmpeg.is_some() {
        args.push("--merge-output-format".to_string());
        args.push("mp4".to_string());
    }

    args.push("--".to_string());
    args.push(normalized.as_str().to_string());
    Ok(args)
}
/// Validates a URL for `yt-dlp`: rejects `-`-prefixed strings and any non-`http`/`https` scheme.
pub fn validate_media_url(raw: &str) -> Result<Url, MediaError> {
    let trimmed = raw.trim();
    if trimmed.starts_with('-') {
        return Err(MediaError::ArgumentInjection);
    }
    let parsed = Url::parse(trimmed).map_err(|e| MediaError::InvalidUrl(e.to_string()))?;
    match parsed.scheme() {
        "http" | "https" => Ok(parsed),
        other => Err(MediaError::DisallowedScheme(other.to_string())),
    }
}

/// Explicit, user-ACL-hardened tools directory `%LOCALAPPDATA%\MagicDown\tools\`.
pub fn tools_dir() -> PathBuf {
    default_app_data_dir().join("tools")
}

/// Resolves and SHA-256-verifies a sidecar tool (`yt-dlp.exe` or `ffmpeg.exe`) strictly inside `dir`
/// against `dir/checksums.json` (never CWD, never `PATH`, never a download directory).
pub fn resolve_verified_tool(dir: &Path, binary_name: &str) -> Result<PathBuf, MediaError> {
    if is_reparse_point(dir) {
        return Err(MediaError::ChecksumMismatch(
            binary_name.into(),
            "tools directory cannot be a symlink/junction".into(),
        ));
    }
    let bin_path = dir.join(binary_name);
    if !bin_path.is_file() || is_reparse_point(&bin_path) {
        return Err(MediaError::ToolNotFound(binary_name.into()));
    }

    let manifest_path = dir.join("checksums.json");
    let raw = std::fs::read_to_string(&manifest_path).map_err(|_| {
        MediaError::ChecksumMismatch(
            binary_name.into(),
            "missing tools/checksums.json manifest".into(),
        )
    })?;
    let hashes: HashMap<String, String> = serde_json::from_str(&raw).map_err(|e| {
        MediaError::ChecksumMismatch(binary_name.into(), format!("invalid checksums.json: {e}"))
    })?;
    let expected = hashes.get(binary_name).ok_or_else(|| {
        MediaError::ChecksumMismatch(
            binary_name.into(),
            "no pinned SHA-256 entry in checksums.json".into(),
        )
    })?;

    let bytes = std::fs::read(&bin_path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let actual = hex::encode(hasher.finalize());

    if !actual.eq_ignore_ascii_case(expected.trim()) {
        return Err(MediaError::ChecksumMismatch(
            binary_name.into(),
            format!("expected {expected}, got {actual}"),
        ));
    }
    Ok(bin_path)
}

/// Searches explicit absolute directories in `PATH` (skipping CWD / relative entries / Downloads)
/// for an already-installed binary on the user's machine.
pub fn find_tool_in_path(binary_name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let cwd = std::env::current_dir().ok();
    let downloads_dir = std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join("Downloads"));

    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            continue;
        }
        if cwd.as_ref().is_some_and(|c| c == &dir) {
            continue;
        }
        if downloads_dir.as_ref().is_some_and(|d| dir.starts_with(d)) {
            continue;
        }
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Resolves a media tool preferring SHA-256 verified `%LOCALAPPDATA%\MagicDown\tools\`,
/// then falling back to an existing system `PATH` installation.
pub fn resolve_tool(binary_name: &str) -> Result<(PathBuf, MediaToolSource), MediaError> {
    let dir = tools_dir();
    if let Ok(managed) = resolve_verified_tool(&dir, binary_name) {
        return Ok((managed, MediaToolSource::Managed));
    }
    if let Some(sys) = find_tool_in_path(binary_name) {
        return Ok((sys, MediaToolSource::SystemPath));
    }
    Err(MediaError::ToolNotFound(binary_name.into()))
}

/// Inspects availability of `yt-dlp.exe`, `ffmpeg.exe`, and `deno.exe` across managed `tools/` and `PATH`.
pub fn inspect_media_tools() -> MediaToolsStatus {
    let inspect = |name: &str| match resolve_tool(name) {
        Ok((path, source)) => MediaToolInfo {
            source,
            path: Some(path.display().to_string()),
        },
        Err(_) => MediaToolInfo {
            source: MediaToolSource::Missing,
            path: None,
        },
    };
    MediaToolsStatus {
        ytdlp: inspect("yt-dlp.exe"),
        ffmpeg: inspect("ffmpeg.exe"),
        deno: inspect("deno.exe"),
        tools_dir: tools_dir(),
    }
}

/// Downloads and pins `yt-dlp.exe`, `ffmpeg.exe`, or `deno.exe` into `%LOCALAPPDATA%\MagicDown\tools\`
/// using the user's configured `ProxyConfig`, and updates `checksums.json` with its SHA-256 digest.
pub async fn install_media_tool(
    tool: MediaToolKind,
    proxy: &ProxyConfig,
) -> Result<MediaToolsStatus, MediaError> {
    let dir = tools_dir();
    tokio::fs::create_dir_all(&dir).await?;
    if is_reparse_point(&dir) {
        return Err(MediaError::ChecksumMismatch(
            "tools".into(),
            "tools directory cannot be a symlink/junction".into(),
        ));
    }

    let client = build_http_client_async(proxy)
        .await
        .map_err(|e| MediaError::ExecutionFailed(format!("http client error: {e}")))?;
    let tool_auth = AuthContext {
        user_agent: Some("MagicDown/0.1".into()),
        ..Default::default()
    };

    let (binary_name, final_path) = match tool {
        MediaToolKind::YtDlp => {
            let url = "https://github.com/yt-dlp/yt-dlp/releases/latest/download/yt-dlp.exe";
            let (resp, _, _) = send_with_safe_redirects(
                &client,
                reqwest::Method::GET,
                url,
                &tool_auth,
                None,
                false,
            )
            .await
            .map_err(|e| MediaError::ExecutionFailed(format!("yt-dlp download failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(MediaError::ExecutionFailed(format!(
                    "yt-dlp download HTTP {}",
                    resp.status()
                )));
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| MediaError::ExecutionFailed(format!("yt-dlp read failed: {e}")))?;
            let tmp = dir.join("yt-dlp.exe.tmp");
            let dst = dir.join("yt-dlp.exe");
            tokio::fs::write(&tmp, &bytes).await?;
            tokio::fs::rename(&tmp, &dst).await?;
            ("yt-dlp.exe", dst)
        }
        MediaToolKind::Ffmpeg => {
            let url = "https://www.gyan.dev/ffmpeg/builds/ffmpeg-release-essentials.zip";
            let (resp, _, _) = send_with_safe_redirects(
                &client,
                reqwest::Method::GET,
                url,
                &tool_auth,
                None,
                false,
            )
            .await
            .map_err(|e| MediaError::ExecutionFailed(format!("ffmpeg download failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(MediaError::ExecutionFailed(format!(
                    "ffmpeg download HTTP {}",
                    resp.status()
                )));
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| MediaError::ExecutionFailed(format!("ffmpeg read failed: {e}")))?;
            let zip_path = dir.join("ffmpeg-essentials.zip");
            let dst = dir.join("ffmpeg.exe");
            tokio::fs::write(&zip_path, &bytes).await?;

            // Extract only bin/ffmpeg.exe using built-in .NET ZipFile (no extra crate deps).
            let ps_script = r#"
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::OpenRead($env:MD_ZIP_PATH)
try {
  $entry = $zip.Entries | Where-Object { $_.FullName -like '*/bin/ffmpeg.exe' -or $_.Name -eq 'ffmpeg.exe' } | Select-Object -First 1
  if (-not $entry) { throw 'ffmpeg.exe not found in archive' }
  [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $env:MD_DST_PATH, $true)
} finally {
  $zip.Dispose()
}
"#;
            let out = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
                .env("MD_ZIP_PATH", &zip_path)
                .env("MD_DST_PATH", &dst)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .await?;
            let _ = tokio::fs::remove_file(&zip_path).await;
            if !out.status.success() || !dst.is_file() {
                return Err(MediaError::ExecutionFailed(format!(
                    "ffmpeg extract failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            ("ffmpeg.exe", dst)
        }
        MediaToolKind::Deno => {
            let url =
                "https://github.com/denoland/deno/releases/latest/download/deno-x86_64-pc-windows-msvc.zip";
            let (resp, _, _) = send_with_safe_redirects(
                &client,
                reqwest::Method::GET,
                url,
                &tool_auth,
                None,
                false,
            )
            .await
            .map_err(|e| MediaError::ExecutionFailed(format!("deno download failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(MediaError::ExecutionFailed(format!(
                    "deno download HTTP {}",
                    resp.status()
                )));
            }
            let bytes = resp
                .bytes()
                .await
                .map_err(|e| MediaError::ExecutionFailed(format!("deno read failed: {e}")))?;
            let zip_path = dir.join("deno-win64.zip");
            let dst = dir.join("deno.exe");
            tokio::fs::write(&zip_path, &bytes).await?;

            let ps_script = r#"
Add-Type -AssemblyName System.IO.Compression.FileSystem
$zip = [System.IO.Compression.ZipFile]::OpenRead($env:MD_ZIP_PATH)
try {
  $entry = $zip.Entries | Where-Object { $_.Name -eq 'deno.exe' } | Select-Object -First 1
  if (-not $entry) { throw 'deno.exe not found in archive' }
  [System.IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $env:MD_DST_PATH, $true)
} finally {
  $zip.Dispose()
}
"#;
            let out = Command::new("powershell")
                .args(["-NoProfile", "-NonInteractive", "-Command", ps_script])
                .env("MD_ZIP_PATH", &zip_path)
                .env("MD_DST_PATH", &dst)
                .creation_flags(CREATE_NO_WINDOW)
                .output()
                .await?;
            let _ = tokio::fs::remove_file(&zip_path).await;
            if !out.status.success() || !dst.is_file() {
                return Err(MediaError::ExecutionFailed(format!(
                    "deno extract failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                )));
            }
            ("deno.exe", dst)
        }
    };

    // Pin SHA-256 in checksums.json so `resolve_verified_tool` succeeds immediately.
    let bin_bytes = tokio::fs::read(&final_path).await?;
    let mut hasher = Sha256::new();
    hasher.update(&bin_bytes);
    let digest = hex::encode(hasher.finalize());

    let manifest_path = dir.join("checksums.json");
    let mut hashes: HashMap<String, String> = tokio::fs::read_to_string(&manifest_path)
        .await
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    hashes.insert(binary_name.to_string(), digest);
    let manifest_json = serde_json::to_string_pretty(&hashes)
        .map_err(|e| MediaError::ExecutionFailed(format!("checksums serialize failed: {e}")))?;
    tokio::fs::write(&manifest_path, manifest_json).await?;

    Ok(inspect_media_tools())
}

/// Returns true when a verified or PATH-installed `yt-dlp.exe` is available.
pub fn is_ytdlp_verified() -> bool {
    resolve_tool("yt-dlp.exe").is_ok()
}

fn format_ytdlp_error(raw_stderr: &str, normalized_url: &Url) -> String {
    let trimmed = raw_stderr.trim();
    if trimmed.contains("/login") && trimmed.contains("Unsupported URL") {
        let host = normalized_url.host_str().unwrap_or("");
        if host.contains("xiaohongshu.com") || host.contains("rednote.com") {
            return format!(
                "RedNote/Xiaohongshu yêu cầu đăng nhập hoặc xsec_token hợp lệ (redirect /login). Hãy đăng nhập trên trình duyệt hoặc dùng nút tải trực tiếp trên trang. Chi tiết: {trimmed}"
            );
        }
        return format!(
            "Trang yêu cầu đăng nhập (redirect /login) nên yt-dlp không thể truy cập. Chi tiết: {trimmed}"
        );
    }
    trimmed.to_string()
}

/// Probes media metadata & selectable formats using hardened `yt-dlp.exe`.
pub async fn probe_media(url: &str) -> Result<MediaProbeResult, MediaError> {
    probe_media_with_auth(url, &AuthContext::default()).await
}

/// Probes media metadata & selectable formats using hardened `yt-dlp.exe` with cookies/headers.
pub async fn probe_media_with_auth(
    url: &str,
    auth: &AuthContext,
) -> Result<MediaProbeResult, MediaError> {
    probe_media_with_auth_and_policy(url, auth, false).await
}

/// Probes media metadata & selectable formats using hardened `yt-dlp.exe` after SSRF validation.
pub async fn probe_media_with_auth_and_policy(
    url: &str,
    auth: &AuthContext,
    allow_local_network: bool,
) -> Result<MediaProbeResult, MediaError> {
    let valid = validate_media_url(url)?;
    let normalized = normalize_media_url(&valid);
    validate_url_target(normalized.as_str(), allow_local_network)
        .await
        .map_err(|e| MediaError::BlockedTarget(e.to_string()))?;
    let (ytdlp, _) = resolve_tool("yt-dlp.exe")?;
    let deno = resolve_tool("deno.exe").ok().map(|(p, _)| p);

    let cookie_file = TempCookieFile::from_auth(&normalized, auth);
    let mut args = vec![
        "--ignore-config".to_string(),
        "--no-exec".to_string(),
        "--no-playlist".to_string(),
        "--no-warnings".to_string(),
        "--skip-download".to_string(),
        "--socket-timeout".to_string(),
        "15".to_string(),
        "--dump-single-json".to_string(),
    ];
    append_deno_args(&mut args, deno.as_deref());
    append_auth_args(
        &mut args,
        &normalized,
        auth,
        cookie_file.as_ref().map(TempCookieFile::path),
    );
    args.push("--".to_string());
    args.push(normalized.as_str().to_string());

    let job = ProcessJobGuard::new()?;
    let mut cmd = Command::new(&ytdlp);
    cmd.args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let child = cmd.spawn()?;
    if let Some(raw) = child.raw_handle() {
        let _ = job.assign(raw as HANDLE);
    }
    let output = match tokio::time::timeout(Duration::from_secs(25), child.wait_with_output()).await
    {
        Ok(res) => res?,
        Err(_) => {
            drop(job);
            return Err(MediaError::ExecutionFailed(
                "yt-dlp probe timed out after 25s".into(),
            ));
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(MediaError::ExecutionFailed(format_ytdlp_error(
            &stderr,
            &normalized,
        )));
    }

    let val: serde_json::Value = serde_json::from_slice(&output.stdout)
        .map_err(|e| MediaError::ExecutionFailed(format!("invalid yt-dlp json: {e}")))?;

    Ok(parse_probe_json(&val))
}

/// Runs a hardened `yt-dlp.exe` download inside a Windows Job Object, streaming structured
/// progress lines into `downloaded` / `total` atomic counters.
#[allow(clippy::too_many_arguments)]
pub async fn run_media_download(
    url: &str,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    audio_bitrate: Option<&str>,
    save_dir: &Path,
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(), MediaError> {
    run_media_download_with_auth(
        url,
        format_id,
        audio_format,
        audio_bitrate,
        save_dir,
        &AuthContext::default(),
        downloaded,
        total,
        cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_media_download_with_auth(
    url: &str,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    audio_bitrate: Option<&str>,
    save_dir: &Path,
    auth: &AuthContext,
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancel_rx: watch::Receiver<bool>,
) -> Result<(), MediaError> {
    run_media_download_with_options(
        url,
        format_id,
        audio_format,
        audio_bitrate,
        MediaDownloadOptions::default(),
        save_dir,
        auth,
        downloaded,
        total,
        cancel_rx,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_media_download_with_options(
    url: &str,
    format_id: Option<&str>,
    audio_format: Option<&str>,
    audio_bitrate: Option<&str>,
    options: MediaDownloadOptions,
    save_dir: &Path,
    auth: &AuthContext,
    downloaded: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    mut cancel_rx: watch::Receiver<bool>,
) -> Result<(), MediaError> {
    let valid = validate_media_url(url)?;
    let normalized = normalize_media_url(&valid);
    let (ytdlp, _) = resolve_tool("yt-dlp.exe")?;
    let ffmpeg = resolve_tool("ffmpeg.exe").ok().map(|(p, _)| p);
    let deno = resolve_tool("deno.exe").ok().map(|(p, _)| p);

    let cookie_file = TempCookieFile::from_auth(&normalized, auth);
    let job = ProcessJobGuard::new()?;
    let output_tmpl = save_dir.join("%(title).150B.%(ext)s");
    let args = build_ytdlp_download_args_with_options(
        &normalized,
        format_id,
        audio_format,
        audio_bitrate,
        &output_tmpl,
        ffmpeg.as_deref(),
        deno.as_deref(),
        options,
        auth,
        cookie_file.as_ref().map(TempCookieFile::path),
    )?;

    let mut cmd = Command::new(&ytdlp);
    cmd.args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    let mut child = cmd.spawn()?;
    if let Some(raw) = child.raw_handle() {
        let _ = job.assign(raw as HANDLE);
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| MediaError::ExecutionFailed("missing stdout".into()))?;
    let stderr_task = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut tail: Vec<String> = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let t = line.trim();
                if !t.is_empty() {
                    if tail.len() >= 8 {
                        tail.remove(0);
                    }
                    tail.push(t.to_string());
                }
            }
            tail.join(" | ")
        })
    });
    let mut lines = BufReader::new(stdout).lines();

    loop {
        tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                if *cancel_rx.borrow() {
                    // Dropping `job` terminates yt-dlp.exe and any grandchild ffmpeg.exe immediately.
                    drop(job);
                    return Err(MediaError::Cancelled);
                }
            }
            line = lines.next_line() => {
                match line? {
                    Some(text) => {
                        if let Some((dl, tot)) = parse_progress_line(&text) {
                            downloaded.store(dl, Ordering::Relaxed);
                            if let Some(t) = tot {
                                total.store(t, Ordering::Relaxed);
                            }
                        }
                    }
                    None => break,
                }
            }
        }
    }

    let status = child.wait().await?;
    let stderr_tail = match stderr_task {
        Some(h) => h.await.unwrap_or_default(),
        None => String::new(),
    };
    if !status.success() {
        let detail = if stderr_tail.is_empty() {
            format!("yt-dlp exited with code {:?}", status.code())
        } else {
            format_ytdlp_error(&stderr_tail, &normalized)
        };
        return Err(MediaError::ExecutionFailed(detail));
    }
    Ok(())
}

/// Parses `MDPROG|<downloaded>|<total>|<total_estimate>` structured progress lines.
pub fn parse_progress_line(line: &str) -> Option<(u64, Option<u64>)> {
    let rest = line.trim().strip_prefix("MDPROG|")?;
    let mut parts = rest.split('|');
    let dl = parts.next()?.trim().parse::<u64>().ok()?;
    let tot = parts
        .next()
        .and_then(|s| s.trim().parse::<u64>().ok())
        .or_else(|| parts.next().and_then(|s| s.trim().parse::<u64>().ok()));
    Some((dl, tot))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn rejects_argument_injection_and_non_http_schemes() {
        assert!(matches!(
            validate_media_url("--exec=calc.exe"),
            Err(MediaError::ArgumentInjection)
        ));
        assert!(matches!(
            validate_media_url("-o evil.exe"),
            Err(MediaError::ArgumentInjection)
        ));
        assert!(matches!(
            validate_media_url("file:///C:/Windows/System32/cmd.exe"),
            Err(MediaError::DisallowedScheme(_))
        ));
        assert!(matches!(
            validate_media_url("ftp://example.com/video.mp4"),
            Err(MediaError::DisallowedScheme(_))
        ));
        assert!(validate_media_url("https://example.com/watch?v=1").is_ok());
    }

    #[test]
    fn rejects_unverified_binary_paths_and_verifies_valid_sha256() {
        let dir = std::env::temp_dir().join(format!("magicdown-tools-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();

        // Missing binary -> ToolNotFound
        assert!(matches!(
            resolve_verified_tool(&dir, "yt-dlp.exe"),
            Err(MediaError::ToolNotFound(_))
        ));

        // Present binary without checksums.json -> ChecksumMismatch
        let bin = dir.join("yt-dlp.exe");
        std::fs::write(&bin, b"dummy-ytdlp-binary").unwrap();
        assert!(matches!(
            resolve_verified_tool(&dir, "yt-dlp.exe"),
            Err(MediaError::ChecksumMismatch(_, _))
        ));

        // Valid checksums.json -> Ok
        let mut h = Sha256::new();
        h.update(b"dummy-ytdlp-binary");
        let digest = hex::encode(h.finalize());
        std::fs::write(
            dir.join("checksums.json"),
            format!(r#"{{ "yt-dlp.exe": "{digest}" }}"#),
        )
        .unwrap();
        assert_eq!(resolve_verified_tool(&dir, "yt-dlp.exe").unwrap(), bin);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_structured_ytdlp_progress_lines() {
        assert_eq!(parse_progress_line("MDPROG|1048576|10485760"), Some((1_048_576, Some(10_485_760))));
        assert_eq!(parse_progress_line("MDPROG|2048|NA|4096"), Some((2048, Some(4096))));
        assert_eq!(parse_progress_line("MDPROG|2048|NA|NA"), Some((2048, None)));
        assert_eq!(parse_progress_line("unrelated log line"), None);
    }

    #[test]
    fn normalizes_rednote_to_xiaohongshu_and_writes_netscape_cookies() {
        let raw = validate_media_url(
            "https://www.rednote.com/discovery/item/67890abc?xsec_token=tok123&xsec_source=pc",
        )
        .unwrap();
        let norm = normalize_media_url(&raw);
        assert_eq!(
            norm.as_str(),
            "https://www.xiaohongshu.com/discovery/item/67890abc?xsec_token=tok123&xsec_source=pc"
        );

        let auth = AuthContext {
            cookies: Some("a1=abc\r\n; web_session=xyz".into()),
            referrer: Some("https://www.rednote.com/".into()),
            user_agent: Some("Mozilla/5.0".into()),
            ..Default::default()
        };
        let cf = TempCookieFile::from_auth(&norm, &auth).expect("cookie file");
        let path = cf.path().to_path_buf();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains(".xiaohongshu.com\tTRUE\t/\tTRUE\t0\ta1\tabc"));
        assert!(content.contains(".rednote.com\tTRUE\t/\tTRUE\t0\tweb_session\txyz"));

        let out = PathBuf::from(r"C:\Downloads\%(title).150B.%(ext)s");
        let args = build_ytdlp_download_args_with_auth(
            &norm,
            None,
            None,
            None,
            &out,
            None,
            &auth,
            Some(&path),
        )
        .unwrap();
        assert!(args.contains(&"--cookies".to_string()));
        assert!(args.contains(&"--concurrent-fragments".to_string()));
        assert!(args.contains(&"Referer:https://www.rednote.com/".to_string()));

        drop(cf);
        assert!(!path.exists());
    }

    #[test]
    fn parses_probe_json_with_thumbnail_and_codec_flags() {
        let json = serde_json::json!({
            "title": "Sample Clip",
            "uploader": "Creator",
            "duration": 95.4,
            "thumbnail": "https://i.ytimg.com/vi/abc/maxresdefault.jpg",
            "formats": [
                {
                    "format_id": "137",
                    "ext": "mp4",
                    "resolution": "1920x1080",
                    "height": 1080,
                    "fps": 60.0,
                    "vcodec": "avc1.640028",
                    "acodec": "none",
                    "filesize": 45000000,
                    "format_note": "1080p60"
                },
                {
                    "format_id": "140",
                    "ext": "m4a",
                    "vcodec": "none",
                    "acodec": "mp4a.40.2",
                    "filesize_approx": 1800000
                }
            ]
        });

        let res = parse_probe_json(&json);
        assert_eq!(res.title, "Sample Clip");
        assert_eq!(res.duration_secs, Some(95));
        assert_eq!(
            res.thumbnail.as_deref(),
            Some("https://i.ytimg.com/vi/abc/maxresdefault.jpg")
        );
        assert_eq!(res.formats.len(), 2);
        assert_eq!(res.formats[0].height, Some(1080));
        assert_eq!(res.formats[0].fps, Some(60));
        assert!(res.formats[0].has_video);
        assert!(!res.formats[0].has_audio);
        assert!(!res.formats[1].has_video);
        assert!(res.formats[1].has_audio);
    }

    #[test]
    fn builds_ytdlp_args_for_video_and_mp3_and_rejects_injection() {
        let url = validate_media_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        let out = PathBuf::from(r"C:\Downloads\%(title).150B.%(ext)s");
        let ff = PathBuf::from(r"C:\Tools\ffmpeg.exe");

        // Video merge format with ffmpeg
        let video_args = build_ytdlp_download_args(
            &url,
            Some("137+bestaudio/best[height<=1080]"),
            None,
            None,
            &out,
            Some(&ff),
        )
        .unwrap();
        assert!(video_args.contains(&"-f".to_string()));
        assert!(video_args.contains(&"137+bestaudio/best[height<=1080]".to_string()));
        assert!(video_args.contains(&"--merge-output-format".to_string()));

        // MP3 extraction requires ffmpeg & supports bitrate presets
        assert!(matches!(
            build_ytdlp_download_args(&url, None, Some("mp3"), Some("320k"), &out, None),
            Err(MediaError::ToolNotFound(_))
        ));
        let mp3_args =
            build_ytdlp_download_args(&url, None, Some("mp3"), Some("192k"), &out, Some(&ff))
                .unwrap();
        assert!(mp3_args.contains(&"-x".to_string()));
        assert!(mp3_args.contains(&"--audio-format".to_string()));
        assert!(mp3_args.contains(&"mp3".to_string()));
        assert!(mp3_args.contains(&"192K".to_string()));

        // Injection rejection
        assert!(matches!(
            build_ytdlp_download_args(&url, Some("--exec=calc"), None, None, &out, Some(&ff)),
            Err(MediaError::InvalidFormat(_))
        ));
        assert!(matches!(
            build_ytdlp_download_args(&url, None, Some("mp3;calc"), None, &out, Some(&ff)),
            Err(MediaError::InvalidFormat(_))
        ));
        assert!(matches!(
            build_ytdlp_download_args(&url, None, Some("mp3"), Some("999k;calc"), &out, Some(&ff)),
            Err(MediaError::InvalidFormat(_))
        ));
    }

    #[test]
    fn inspects_media_tools_and_finds_cmd_in_path() {
        assert!(find_tool_in_path("cmd.exe").is_some());
        assert!(find_tool_in_path("definitely-nonexistent-magicdown-tool.exe").is_none());
        let status = inspect_media_tools();
        assert!(!status.tools_dir.as_os_str().is_empty());
        let _ = status.deno;
    }

    #[test]
    fn builds_ytdlp_args_with_deno_and_media_options() {
        let url = validate_media_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ").unwrap();
        let out = PathBuf::from(r"C:\Downloads\%(title).150B.%(ext)s");
        let ff = PathBuf::from(r"C:\Tools\ffmpeg.exe");
        let deno = PathBuf::from(r"C:\Tools\deno.exe");

        let opts = MediaDownloadOptions {
            subtitles: true,
            chapters: true,
            sponsorblock: true,
            accelerate_http: false,
        };
        let args = build_ytdlp_download_args_with_options(
            &url,
            Some("22"),
            None,
            None,
            &out,
            Some(&ff),
            Some(&deno),
            opts,
            &AuthContext::default(),
            None,
        )
        .unwrap();

        assert!(args.contains(&"--js-runtimes".to_string()));
        assert!(args.contains(&r"deno:C:\Tools\deno.exe".to_string()));
        assert!(args.contains(&"--write-subs".to_string()));
        assert!(args.contains(&"--embed-subs".to_string()));
        assert!(args.contains(&"--embed-chapters".to_string()));
        assert!(args.contains(&"--sponsorblock-remove".to_string()));
        assert!(args.contains(&"sponsor".to_string()));
    }

    #[test]
    fn media_probe_cache_respects_ttl_bounds_and_auth_isolation() {
        let cache = MediaProbeCache::with_limits(Duration::from_secs(60), 2);
        let auth_a = AuthContext {
            cookies: Some("sid=alpha".into()),
            ..Default::default()
        };
        let auth_b = AuthContext {
            cookies: Some("sid=beta".into()),
            ..Default::default()
        };
        let sample = |title: &str| MediaProbeResult {
            title: title.into(),
            uploader: None,
            duration_secs: Some(10),
            thumbnail: None,
            formats: vec![],
        };

        // Normalized rednote.com -> xiaohongshu.com hits the same cache entry
        cache.insert(
            "https://www.rednote.com/explore/abc123",
            &auth_a,
            sample("RedNote A"),
        );
        let hit = cache
            .get("https://www.xiaohongshu.com/explore/abc123", &auth_a)
            .expect("normalized URL should hit cache");
        assert_eq!(hit.title, "RedNote A");

        // Different cookies must not collide
        assert!(
            cache
                .get("https://www.xiaohongshu.com/explore/abc123", &auth_b)
                .is_none()
        );

        // Bounded eviction (max 2 entries)
        cache.insert("https://example.com/v2", &auth_a, sample("V2"));
        cache.insert("https://example.com/v3", &auth_a, sample("V3"));
        assert!(cache.get("https://example.com/v3", &auth_a).is_some());

        // Zero TTL expires immediately
        let short_cache = MediaProbeCache::with_limits(Duration::ZERO, 4);
        short_cache.insert("https://example.com/v1", &auth_a, sample("Expired"));
        assert!(short_cache.get("https://example.com/v1", &auth_a).is_none());
    }

    #[test]
    fn selects_plain_http_direct_url_only_when_safe() {
        let probe = MediaProbeResult {
            title: "Clip".into(),
            uploader: None,
            duration_secs: Some(60),
            thumbnail: None,
            formats: vec![
                MediaFormatOption {
                    format_id: "hls-720".into(),
                    ext: "mp4".into(),
                    resolution: Some("1280x720".into()),
                    filesize_approx: None,
                    note: None,
                    height: Some(720),
                    fps: Some(30),
                    has_video: true,
                    has_audio: true,
                    direct_url: Some("https://cdn.example.com/stream.m3u8".into()),
                    protocol: Some("m3u8_native".into()),
                },
                MediaFormatOption {
                    format_id: "22".into(),
                    ext: "mp4".into(),
                    resolution: Some("1280x720".into()),
                    filesize_approx: Some(10_000_000),
                    note: None,
                    height: Some(720),
                    fps: Some(30),
                    has_video: true,
                    has_audio: true,
                    direct_url: Some("https://cdn.example.com/video-720.mp4".into()),
                    protocol: Some("https".into()),
                },
            ],
        };

        let acc = MediaDownloadOptions {
            accelerate_http: true,
            ..Default::default()
        };
        assert_eq!(
            select_acceleratable_direct_url(&probe, Some("22"), None, acc).as_deref(),
            Some("https://cdn.example.com/video-720.mp4")
        );
        assert_eq!(
            select_acceleratable_direct_url(&probe, None, None, acc).as_deref(),
            Some("https://cdn.example.com/video-720.mp4")
        );
        // Rejects HLS, composite selectors, audio extraction, or subtitle/chapter post-processing
        assert!(select_acceleratable_direct_url(&probe, Some("hls-720"), None, acc).is_none());
        assert!(select_acceleratable_direct_url(&probe, Some("137+140"), None, acc).is_none());
        assert!(select_acceleratable_direct_url(&probe, Some("22"), Some("mp3"), acc).is_none());
        assert!(
            select_acceleratable_direct_url(
                &probe,
                Some("22"),
                None,
                MediaDownloadOptions {
                    accelerate_http: true,
                    subtitles: true,
                    ..Default::default()
                }
            )
            .is_none()
        );
    }
}

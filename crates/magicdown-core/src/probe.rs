use crate::category::{CategoryMatchInput, resolve_category};
use crate::fs_win::is_reparse_point;
use magicdown_protocol::{CategoryRule, UrlProbeResult};
use reqwest::header::{
    AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG,
    HeaderMap, HeaderName, HeaderValue, LAST_MODIFIED, LOCATION, PROXY_AUTHORIZATION, RANGE,
    REFERER, USER_AGENT,
};
use reqwest::{Client, Method, Response, StatusCode};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Component, Path, PathBuf};
use thiserror::Error;
use url::Url;

const MAX_REDIRECTS: usize = 10;

/// Windows NTFS reserved device names (case-insensitive, with or without extension).
const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

#[derive(Debug, Error)]
pub enum ProbeError {
    #[error("invalid url: {0}")]
    InvalidUrl(String),
    #[error("disallowed url scheme '{0}' (only http/https/ftp/ftps allowed)")]
    DisallowedScheme(String),
    #[error("blocked target host '{0}': local/private network access is disabled")]
    BlockedPrivateHost(String),
    #[error("untrusted redirect or target url '{0}'")]
    UntrustedUrl(String),
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("invalid save directory: {0}")]
    InvalidSaveDir(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("dns resolution failed: {0}")]
    Dns(String),
    #[error("server rejected the request (HTTP {0}); browser-profile retry exhausted")]
    HttpStatus(u16),
}

/// Parsed request auth context bound to its initial origin.
#[derive(Debug, Clone, Default)]
pub struct AuthContext {
    pub headers: BTreeMap<String, String>,
    pub cookies: Option<String>,
    pub referrer: Option<String>,
    pub user_agent: Option<String>,
}

/// Validates a URL's scheme (`http`/`https` only) and enforces SSRF host/IP restrictions.
pub async fn validate_url_target(
    raw_url: &str,
    allow_local_network: bool,
) -> Result<Url, ProbeError> {
    let parsed = Url::parse(raw_url).map_err(|e| ProbeError::InvalidUrl(e.to_string()))?;
    match parsed.scheme() {
        "http" | "https" | "ftp" | "ftps" => {}
        other => return Err(ProbeError::DisallowedScheme(other.to_string())),
    }

    let host = parsed
        .host_str()
        .ok_or_else(|| ProbeError::InvalidUrl("missing host".into()))?;

    if !allow_local_network {
        if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
            return Err(ProbeError::BlockedPrivateHost(host.to_string()));
        }
        if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
            if is_disallowed_ip(ip) {
                return Err(ProbeError::BlockedPrivateHost(host.to_string()));
            }
        } else {
            let port = parsed.port_or_known_default().unwrap_or(80);
            let addrs = tokio::net::lookup_host((host, port))
                .await
                .map_err(|e| ProbeError::Dns(e.to_string()))?;
            for addr in addrs {
                if is_disallowed_ip(addr.ip()) {
                    return Err(ProbeError::BlockedPrivateHost(format!(
                        "{host} -> {}",
                        addr.ip()
                    )));
                }
            }
        }
    }

    Ok(parsed)
}

/// Returns true if an IP is loopback, link-local, unspecified, multicast, or private RFC1918/ULA.
pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_v4(v4),
        IpAddr::V6(v6) => is_disallowed_v6(v6),
    }
}

fn is_disallowed_v4(ip: Ipv4Addr) -> bool {
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || ip.is_multicast()
        || (ip.octets()[0] == 100 && (ip.octets()[1] & 0b1100_0000) == 64) // CGNAT 100.64.0.0/10
}

fn is_disallowed_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_disallowed_v4(v4);
    }
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00 // fc00::/7 ULA
        || (seg0 & 0xffc0) == 0xfe80 // fe80::/10 link-local
}

/// Returns `(scheme, host, port)` tuple for strict origin comparison.
pub fn url_origin(url: &Url) -> (String, String, u16) {
    (
        url.scheme().to_ascii_lowercase(),
        url.host_str().unwrap_or_default().to_ascii_lowercase(),
        url.port_or_known_default().unwrap_or(0),
    )
}

/// Builds a `HeaderMap` from `AuthContext`, optionally stripping credentials on cross-origin hops.
pub fn build_request_headers(auth: &AuthContext, same_origin: bool) -> HeaderMap {
    let mut map = HeaderMap::new();
    for (k, v) in &auth.headers {
        let lower = k.to_ascii_lowercase();
        let is_sensitive =
            lower == "cookie" || lower == "authorization" || lower == "proxy-authorization";
        if is_sensitive && !same_origin {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            map.insert(name, val);
        }
    }
    if same_origin && let Some(cookie) = &auth.cookies && let Ok(val) = HeaderValue::from_str(cookie) {
        map.insert(COOKIE, val);
    }
    if !same_origin {
        map.remove(COOKIE);
        map.remove(AUTHORIZATION);
        map.remove(PROXY_AUTHORIZATION);
    }
    if let Some(ref_url) = &auth.referrer && let Ok(val) = HeaderValue::from_str(ref_url) {
        map.insert(REFERER, val);
    }
    let ua = auth
        .user_agent
        .as_deref()
        .unwrap_or("Mozilla/5.0 (Windows NT 10.0; Win64; x64) MagicDown/0.1");
    if let Ok(val) = HeaderValue::from_str(ua) {
        map.insert(USER_AGENT, val);
    }
    map
}

/// Sends an HTTP request while manually following redirects, re-validating SSRF on every hop,
/// and stripping `Cookie` / `Authorization` whenever the origin `(scheme, host, port)` changes.
pub async fn send_with_safe_redirects(
    client: &Client,
    method: Method,
    initial_url: &str,
    auth: &AuthContext,
    extra_range: Option<&str>,
    allow_local_network: bool,
) -> Result<(Response, Url, bool), ProbeError> {
    send_with_safe_redirects_checked(
        client,
        method,
        initial_url,
        auth,
        extra_range,
        allow_local_network,
        |_| Ok(()),
    )
    .await
}

/// Same as `send_with_safe_redirects`, additionally applying `hop_validator` to the initial URL
/// and every redirect destination before issuing each HTTP request.
pub async fn send_with_safe_redirects_checked<F>(
    client: &Client,
    method: Method,
    initial_url: &str,
    auth: &AuthContext,
    extra_range: Option<&str>,
    allow_local_network: bool,
    hop_validator: F,
) -> Result<(Response, Url, bool), ProbeError>
where
    F: Fn(&Url) -> Result<(), String>,
{
    let mut current = validate_url_target(initial_url, allow_local_network).await?;
    hop_validator(&current).map_err(ProbeError::UntrustedUrl)?;
    let initial_origin = url_origin(&current);
    let mut same_origin = true;

    for _ in 0..=MAX_REDIRECTS {
        let mut headers = build_request_headers(auth, same_origin);
        if let Some(r) = extra_range && let Ok(val) = HeaderValue::from_str(r) {
            headers.insert(RANGE, val);
        }

        let resp = client
            .request(method.clone(), current.clone())
            .headers(headers)
            .send()
            .await?;

        if resp.status().is_redirection()
            && let Some(loc) = resp.headers().get(LOCATION).and_then(|v| v.to_str().ok())
        {
            let next = current
                .join(loc)
                .map_err(|e| ProbeError::InvalidUrl(e.to_string()))?;
            let validated = validate_url_target(next.as_str(), allow_local_network).await?;
            hop_validator(&validated).map_err(ProbeError::UntrustedUrl)?;
            if url_origin(&validated) != initial_origin {
                same_origin = false;
            }
            current = validated;
            continue;
        }

        return Ok((resp, current, same_origin));
    }

    Err(ProbeError::TooManyRedirects)
}

/// Probes a URL via `HEAD` (falling back to `GET` with `Range: bytes=0-0`) to determine
/// filename, total size, range support, ETag, and category.
pub async fn probe_url(
    client: &Client,
    url: &str,
    auth: &AuthContext,
    filename_hint: Option<&str>,
    allow_local_network: bool,
) -> Result<(UrlProbeResult, bool), ProbeError> {
    probe_url_with_rules(
        client,
        url,
        auth,
        filename_hint,
        allow_local_network,
        &[],
    )
    .await
}

/// Same as [`probe_url`], evaluating user category rules for `suggested_category`.
pub async fn probe_url_with_rules(
    client: &Client,
    url: &str,
    auth: &AuthContext,
    filename_hint: Option<&str>,
    allow_local_network: bool,
    category_rules: &[CategoryRule],
) -> Result<(UrlProbeResult, bool), ProbeError> {
    // Try Range: bytes=0-0 GET directly or HEAD first. HEAD is lighter, fallback to Range GET.
    let head_attempt = send_with_safe_redirects(
        client,
        Method::HEAD,
        url,
        auth,
        None,
        allow_local_network,
    )
    .await;

    let (resp, final_url, same_origin) = match head_attempt {
        Ok((r, u, so)) if r.status().is_success() => {
            let accept_ranges = r
                .headers()
                .get("accept-ranges")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.eq_ignore_ascii_case("bytes"))
                .unwrap_or(false);
            let has_len = r.headers().get(CONTENT_LENGTH).is_some();
            if accept_ranges && has_len {
                (r, u, so)
            } else {
                // Probe with Range: bytes=0-0 to verify real 206 support.
                match send_with_safe_redirects(
                    client,
                    Method::GET,
                    u.as_str(),
                    auth,
                    Some("bytes=0-0"),
                    allow_local_network,
                )
                .await
                {
                    Ok((r2, u2, so2)) if r2.status().is_success() || r2.status() == StatusCode::PARTIAL_CONTENT => {
                        (r2, u2, so && so2)
                    }
                    _ => (r, u, so),
                }
            }
        }
        _ => {
            send_with_safe_redirects(
                client,
                Method::GET,
                url,
                auth,
                Some("bytes=0-0"),
                allow_local_network,
            )
            .await?
        }
    };

    let status = resp.status();
    if status.is_client_error() {
        return Err(ProbeError::HttpStatus(status.as_u16()));
    }
    let headers = resp.headers();

    let (total_bytes, supports_range) = if status == StatusCode::PARTIAL_CONTENT {
        let total = headers
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range_total);
        (total, total.is_some())
    } else {
        let len = headers
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());
        let accept_ranges = headers
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.eq_ignore_ascii_case("bytes"))
            .unwrap_or(false);
        (len, accept_ranges && len.is_some())
    };

    let cd_filename = headers
        .get(CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(parse_content_disposition_filename);

    let url_filename = final_url
        .path_segments()
        .and_then(|mut segs| segs.next_back())
        .filter(|s| !s.is_empty())
        .map(percent_decode_lossy);

    let raw_name = cd_filename
        .or_else(|| filename_hint.map(str::to_string))
        .or(url_filename)
        .unwrap_or_else(|| "download.bin".to_string());
    let filename = sanitize_windows_filename(&raw_name);
    let suggested_category = resolve_category(
        category_rules,
        &CategoryMatchInput {
            url: final_url.as_str(),
            page_url: auth.referrer.as_deref(),
            filename: &filename,
        },
    )
    .category;

    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let etag = headers
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let last_modified = headers
        .get(LAST_MODIFIED)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());

    Ok((
        UrlProbeResult {
            final_url: final_url.to_string(),
            filename,
            total_bytes,
            supports_range,
            content_type,
            etag,
            last_modified,
            suggested_category,
        },
        same_origin,
    ))
}

/// Parses total file size from `Content-Range: bytes 0-0/12345`.
pub fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_str) = header.split_once('/')?;
    let total_str = total_str.trim();
    if total_str == "*" {
        return None;
    }
    total_str.parse::<u64>().ok()
}

/// Parses `(start, end, total)` from `Content-Range: bytes <start>-<end>/<total|*>`.
pub fn parse_content_range(header: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = header.trim().strip_prefix("bytes ")?;
    let (range_part, total_part) = rest.split_once('/')?;
    let (start_s, end_s) = range_part.split_once('-')?;
    let start = start_s.trim().parse::<u64>().ok()?;
    let end = end_s.trim().parse::<u64>().ok()?;
    let total = if total_part.trim() == "*" {
        None
    } else {
        Some(total_part.trim().parse::<u64>().ok()?)
    };
    Some((start, end, total))
}

fn parse_content_disposition_filename(header: &str) -> Option<String> {
    for part in header.split(';') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("filename*=") {
            // RFC 5987: UTF-8''encoded-name
            let encoded = rest
                .split_once("''")
                .map(|(_, v)| v)
                .unwrap_or(rest)
                .trim_matches('"');
            if !encoded.is_empty() {
                return Some(percent_decode_lossy(encoded));
            }
        }
    }
    for part in header.split(';') {
        let p = part.trim();
        if let Some(rest) = p.strip_prefix("filename=") {
            let trimmed = rest.trim_matches('"').trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn percent_decode_lossy(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Sanitizes any untrusted filename for Windows NTFS:
/// - strips path components, control chars, `<>:"/\|?*`, and `:` Alternate Data Streams
/// - strips trailing dots/spaces
/// - rejects `..` traversal
/// - prefixes all Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1`-`COM9`, `LPT1`-`LPT9`)
pub fn sanitize_windows_filename(raw: &str) -> String {
    // Take only the last path component across both `/` and `\`
    let leaf = raw
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("download.bin");

    // Strip Alternate Data Stream suffix (everything from first `:`)
    let no_ads = leaf.split(':').next().unwrap_or(leaf);

    let mut cleaned: String = no_ads
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .collect();

    // Trim leading/trailing whitespace and trailing dots (NTFS forbids trailing dot/space)
    cleaned = cleaned.trim().trim_end_matches(['.', ' ']).to_string();

    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.contains("..") {
        cleaned = cleaned.replace("..", "_");
        cleaned = cleaned.trim_matches(['.', ' ', '_']).to_string();
        if cleaned.is_empty() {
            return "download.bin".to_string();
        }
    }

    // Check reserved Windows device names on the stem before first `.`
    let stem = cleaned.split('.').next().unwrap_or(&cleaned);
    let upper_stem = stem.to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&upper_stem.as_str()) {
        cleaned = format!("_{cleaned}");
    }

    // Cap length safely below MAX_PATH filename limits on a UTF-8 char boundary
    if cleaned.len() > 200 {
        let boundary = cleaned.floor_char_boundary(200);
        cleaned.truncate(boundary);
        cleaned = cleaned.trim_end_matches(['.', ' ']).to_string();
    }

    if cleaned.is_empty() {
        "download.bin".to_string()
    } else {
        cleaned
    }
}

/// Component-wise case-insensitive path prefix check for Windows NTFS paths.
pub fn path_starts_with_ci(path: &Path, base: &Path) -> bool {
    let mut p_comps = path.components();
    for b_comp in base.components() {
        let Some(p_comp) = p_comps.next() else {
            return false;
        };
        if p_comp.as_os_str().to_string_lossy().to_lowercase()
            != b_comp.as_os_str().to_string_lossy().to_lowercase()
        {
            return false;
        }
    }
    true
}

/// Validates and canonicalizes a target save directory, rejecting symlinks/junctions
/// and optionally enforcing that it stays strictly inside `configured_root` BEFORE creating directories.
pub fn validate_save_dir(
    requested: Option<&Path>,
    configured_root: &Path,
    enforce_under_root: bool,
) -> Result<PathBuf, ProbeError> {
    if configured_root.exists() && is_reparse_point(configured_root) {
        return Err(ProbeError::InvalidSaveDir(
            "configured download root is a symlink/junction".into(),
        ));
    }

    std::fs::create_dir_all(configured_root)
        .map_err(|e| ProbeError::InvalidSaveDir(format!("cannot create root dir: {e}")))?;

    if is_reparse_point(configured_root) {
        return Err(ProbeError::InvalidSaveDir(
            "configured download root is a symlink/junction".into(),
        ));
    }

    let canon_root = std::fs::canonicalize(configured_root)
        .map_err(|e| ProbeError::InvalidSaveDir(format!("cannot canonicalize root: {e}")))?;

    let target = match requested {
        Some(p) if !enforce_under_root => p.to_path_buf(),
        Some(p) => {
            // Untrusted source: reject any parent-dir traversal or absolute escape outside root
            for comp in p.components() {
                if matches!(comp, Component::ParentDir) {
                    return Err(ProbeError::InvalidSaveDir(
                        "path traversal '..' rejected".into(),
                    ));
                }
            }
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                canon_root.join(p)
            }
        }
        None => canon_root.clone(),
    };

    // Walk existing ancestors BEFORE creating any directories on disk.
    let mut existing = Some(target.as_path());
    while let Some(cur) = existing {
        if cur.exists() {
            break;
        }
        existing = cur.parent();
    }
    let existing_ancestor = existing.ok_or_else(|| {
        ProbeError::InvalidSaveDir("target save directory has no existing ancestor".into())
    })?;

    if enforce_under_root {
        // Verify no existing path segment from existing_ancestor down to canon_root is a reparse point.
        let mut cur_opt = Some(existing_ancestor);
        while let Some(cur) = cur_opt {
            if is_reparse_point(cur) {
                return Err(ProbeError::InvalidSaveDir(
                    "target save directory traverses a symlink/junction".into(),
                ));
            }
            if let Ok(canon_cur) = std::fs::canonicalize(cur)
                && path_starts_with_ci(&canon_root, &canon_cur)
                && path_starts_with_ci(&canon_cur, &canon_root)
            {
                break;
            }
            cur_opt = cur.parent();
        }
        let canon_ancestor = std::fs::canonicalize(existing_ancestor).map_err(|e| {
            ProbeError::InvalidSaveDir(format!("cannot canonicalize ancestor: {e}"))
        })?;
        if !path_starts_with_ci(&canon_ancestor, &canon_root) {
            return Err(ProbeError::InvalidSaveDir(
                "save_dir outside configured download root is not allowed".into(),
            ));
        }
    } else if is_reparse_point(existing_ancestor) {
        return Err(ProbeError::InvalidSaveDir(
            "target save directory is a symlink/junction".into(),
        ));
    }

    std::fs::create_dir_all(&target)
        .map_err(|e| ProbeError::InvalidSaveDir(format!("cannot create target dir: {e}")))?;

    if is_reparse_point(&target) {
        return Err(ProbeError::InvalidSaveDir(
            "target save directory is a symlink/junction".into(),
        ));
    }

    let canon_target = std::fs::canonicalize(&target)
        .map_err(|e| ProbeError::InvalidSaveDir(format!("cannot canonicalize target: {e}")))?;

    if enforce_under_root && !path_starts_with_ci(&canon_target, &canon_root) {
        return Err(ProbeError::InvalidSaveDir(
            "save_dir outside configured download root is not allowed".into(),
        ));
    }

    Ok(canon_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_windows_filenames_handles_ntfs_edge_cases() {
        assert_eq!(sanitize_windows_filename("CON.txt"), "_CON.txt");
        assert_eq!(sanitize_windows_filename("nul"), "_nul");
        assert_eq!(sanitize_windows_filename("com1.exe"), "_com1.exe");
        assert_eq!(sanitize_windows_filename("lpt9.pdf"), "_lpt9.pdf");
        assert_eq!(sanitize_windows_filename("file.txt:evil.exe"), "file.txt");
        assert_eq!(sanitize_windows_filename("trailing...   "), "trailing");
        assert_eq!(sanitize_windows_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_windows_filename("a<b>c:d|e?f*.zip"), "a_b_c");

        // Multi-byte UTF-8 names >200 bytes must never panic (Vietnamese, Chinese, emoji)
        let vi = format!("{}.mp4", "Tải_xuống_tiếng_Việt_đặc_biệt_".repeat(12));
        let vi_clean = sanitize_windows_filename(&vi);
        assert!(vi_clean.len() <= 200);
        assert!(vi_clean.is_char_boundary(vi_clean.len()));

        let zh = format!("{}.zip", "小红书视频高清下载测试文件名".repeat(15));
        let zh_clean = sanitize_windows_filename(&zh);
        assert!(zh_clean.len() <= 200);
        assert!(!zh_clean.is_empty());

        let emoji = format!("{}.mkv", "🔥🚀🎬📦".repeat(25));
        let emoji_clean = sanitize_windows_filename(&emoji);
        assert!(emoji_clean.len() <= 200);
        assert!(!emoji_clean.is_empty());
    }

    #[test]
    fn validate_save_dir_blocks_escape_without_creating_directory() {
        let base = std::env::temp_dir().join(format!(
            "magicdown-savedir-test-{}",
            uuid::Uuid::now_v7()
        ));
        let root = base.join("root");
        let outside_new = base.join("outside_should_not_exist");
        std::fs::create_dir_all(&root).unwrap();

        let err = validate_save_dir(Some(&outside_new), &root, true).unwrap_err();
        assert!(matches!(err, ProbeError::InvalidSaveDir(_)));
        assert!(
            !outside_new.exists(),
            "outside directory must NEVER be created before containment check"
        );

        // Case-insensitive valid Windows subfolder path under root must succeed
        let sub_upper = PathBuf::from(root.to_string_lossy().to_uppercase()).join("SubFolder");
        let ok = validate_save_dir(Some(&sub_upper), &root, true).unwrap();
        assert!(ok.exists());

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn ip_ssrf_blocks_local_and_private_ranges() {
        assert!(is_disallowed_ip("127.0.0.1".parse().unwrap()));
        assert!(is_disallowed_ip("169.254.169.254".parse().unwrap()));
        assert!(is_disallowed_ip("10.0.0.1".parse().unwrap()));
        assert!(is_disallowed_ip("192.168.1.5".parse().unwrap()));
        assert!(is_disallowed_ip("::1".parse().unwrap()));
        assert!(is_disallowed_ip("fe80::1".parse().unwrap()));
        assert!(!is_disallowed_ip("93.184.216.34".parse().unwrap()));
    }
}

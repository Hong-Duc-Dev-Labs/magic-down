use crate::db::default_app_data_dir;
use crate::probe::{
    AuthContext, ProbeError, sanitize_windows_filename, send_with_safe_redirects,
    send_with_safe_redirects_checked,
};
use crate::proxy::{ProxyError, build_http_client};
use futures_util::StreamExt;
use magicdown_protocol::{ProxyConfig, UpdateInfo};
use reqwest::Method;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use thiserror::Error;

/// Default GitHub repository (`owner/repo`) queried for releases.
/// Can be overridden at runtime via `MAGICDOWN_UPDATE_REPO`.
pub const DEFAULT_GITHUB_REPO: &str = "Hong-Duc-Dev-Labs/magic-down";
pub const INSTALLER_ASSET_NAME: &str = "MagicDown-Setup-x64.exe";
pub const CHECKSUMS_ASSET_NAME: &str = "SHA256SUMS.txt";

/// Strict HTTPS host allowlist for auto-updater checksum and installer downloads (including redirect targets).
pub const TRUSTED_UPDATE_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

const MAX_RELEASE_JSON_BYTES: usize = 2 * 1024 * 1024;
const MAX_CHECKSUMS_BYTES: usize = 512 * 1024;

#[derive(Debug, Error)]
pub enum UpdateError {
    #[error("invalid semver '{0}'")]
    InvalidVersion(String),
    #[error("proxy error: {0}")]
    Proxy(#[from] ProxyError),
    #[error("network/security error: {0}")]
    Probe(#[from] ProbeError),
    #[error("untrusted update URL origin: {0}")]
    UntrustedOrigin(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("unexpected HTTP status {status} from {url}")]
    HttpStatus { status: u16, url: String },
    #[error("invalid release metadata: {0}")]
    InvalidMetadata(String),
    #[error("missing required release asset: {0}")]
    MissingAsset(String),
    #[error("missing SHA-256 entry for '{0}' in SHA256SUMS.txt")]
    MissingChecksum(String),
    #[error("invalid SHA-256 format: {0}")]
    InvalidChecksum(String),
    #[error("SHA-256 checksum mismatch for {file}: expected {expected}, got {actual}")]
    ChecksumMismatch {
        file: String,
        expected: String,
        actual: String,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
}

/// Parsed Semantic Version (`major.minor.patch[-pre][+build]`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemVer {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Option<String>,
}

impl SemVer {
    pub fn canonical(&self) -> String {
        match &self.pre {
            Some(pre) => format!("{}.{}.{}-{pre}", self.major, self.minor, self.patch),
            None => format!("{}.{}.{}", self.major, self.minor, self.patch),
        }
    }
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| compare_prerelease(self.pre.as_deref(), other.pre.as_deref()))
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn compare_prerelease(a: Option<&str>, b: Option<&str>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        // Stable release has higher precedence than pre-release of same major.minor.patch.
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(pa), Some(pb)) => {
            let mut ia = pa.split('.');
            let mut ib = pb.split('.');
            loop {
                match (ia.next(), ib.next()) {
                    (None, None) => return Ordering::Equal,
                    (None, Some(_)) => return Ordering::Less,
                    (Some(_), None) => return Ordering::Greater,
                    (Some(sa), Some(sb)) => {
                        let ord = match (sa.parse::<u64>(), sb.parse::<u64>()) {
                            (Ok(na), Ok(nb)) => na.cmp(&nb),
                            (Ok(_), Err(_)) => Ordering::Less,
                            (Err(_), Ok(_)) => Ordering::Greater,
                            (Err(_), Err(_)) => sa.cmp(sb),
                        };
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                }
            }
        }
    }
}

/// Parses a semantic version string, stripping an optional leading `v`/`V` and `+build` metadata.
pub fn parse_semver(raw: &str) -> Result<SemVer, UpdateError> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let without_build = stripped.split('+').next().unwrap_or(stripped);
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
        Some(_) => return Err(UpdateError::InvalidVersion(raw.to_string())),
        None => (without_build, None),
    };

    let mut parts = core.split('.');
    let major = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdateError::InvalidVersion(raw.to_string()))?;
    let minor = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdateError::InvalidVersion(raw.to_string()))?;
    let patch = parts
        .next()
        .and_then(|s| s.parse::<u64>().ok())
        .ok_or_else(|| UpdateError::InvalidVersion(raw.to_string()))?;
    if parts.next().is_some() {
        return Err(UpdateError::InvalidVersion(raw.to_string()));
    }

    Ok(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

/// Returns `true` if `candidate` is strictly newer than `current` according to SemVer.
pub fn is_newer_version(current: &str, candidate: &str) -> Result<bool, UpdateError> {
    let cur = parse_semver(current)?;
    let cand = parse_semver(candidate)?;
    Ok(cand > cur)
}

/// Parses a `SHA256SUMS.txt` file into a map of `filename -> lowercase_64_hex_sha256`.
/// Accepts standard GNU `sha256sum` (`<hash>  <name>`, `<hash> *<name>`) and PowerShell outputs.
pub fn parse_sha256sums(text: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.splitn(2, |c: char| c.is_ascii_whitespace());
        let Some(hash_raw) = parts.next() else {
            continue;
        };
        let Some(rest) = parts.next() else {
            continue;
        };
        let hash = hash_raw.trim().to_ascii_lowercase();
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let name_raw = rest.trim().trim_start_matches('*').trim();
        if name_raw.is_empty() {
            continue;
        }
        // Normalize to basename so entries like `dist/MagicDown-Setup-x64.exe` match cleanly.
        let basename = name_raw
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(name_raw)
            .to_string();
        if !basename.is_empty() {
            map.insert(basename, hash);
        }
    }
    map
}

/// Computes the lowercase hex SHA-256 digest of a file on disk.
pub fn compute_file_sha256(path: &Path) -> Result<String, UpdateError> {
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

/// Strictly verifies a file's SHA-256 digest against an expected 64-character hex string.
pub fn verify_file_sha256(path: &Path, expected_sha256: &str) -> Result<String, UpdateError> {
    let expected = expected_sha256.trim().to_ascii_lowercase();
    if expected.len() != 64 || !expected.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(UpdateError::InvalidChecksum(expected_sha256.to_string()));
    }
    let actual = compute_file_sha256(path)?;
    if actual != expected {
        return Err(UpdateError::ChecksumMismatch {
            file: path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            expected,
            actual,
        });
    }
    Ok(actual)
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    published_at: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

/// Parses a GitHub Releases API JSON response into an `UpdateInfo` struct.
pub fn parse_github_release_json(
    body: &str,
    current_version: &str,
    skipped_version: Option<&str>,
) -> Result<UpdateInfo, UpdateError> {
    let rel: GitHubRelease = serde_json::from_str(body)
        .map_err(|e| UpdateError::InvalidMetadata(format!("failed to parse release JSON: {e}")))?;

    let current_sv = parse_semver(current_version)?;
    let latest_sv = parse_semver(&rel.tag_name)?;
    let latest_canonical = latest_sv.canonical();
    let current_canonical = current_sv.canonical();

    let installer_asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(INSTALLER_ASSET_NAME))
        .or_else(|| {
            rel.assets.iter().find(|a| {
                let lower = a.name.to_ascii_lowercase();
                lower.starts_with("magicdown-setup") && lower.ends_with(".exe")
            })
        });

    let checksums_asset = rel
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUMS_ASSET_NAME));

    let skipped = skipped_version
        .and_then(|s| parse_semver(s).ok())
        .map(|sv| sv == latest_sv)
        .unwrap_or(false);

    let update_available = latest_sv > current_sv;

    Ok(UpdateInfo {
        current_version: current_canonical,
        latest_version: latest_canonical,
        update_available,
        release_url: rel.html_url,
        release_notes: rel.body.filter(|s| !s.trim().is_empty()),
        installer_url: installer_asset.map(|a| a.browser_download_url.clone()),
        installer_filename: installer_asset.map(|a| a.name.clone()),
        checksums_url: checksums_asset.map(|a| a.browser_download_url.clone()),
        published_at: rel.published_at,
        skipped,
    })
}

/// Returns the default directory where verified update installers are staged:
/// `%LOCALAPPDATA%\MagicDown\updates\`.
pub fn default_updates_dir() -> PathBuf {
    default_app_data_dir().join("updates")
}

/// Returns the GitHub Releases API URL for the configured repository.
pub fn latest_release_api_url() -> String {
    let repo = std::env::var("MAGICDOWN_UPDATE_REPO")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.contains('/'))
        .unwrap_or_else(|| DEFAULT_GITHUB_REPO.to_string());
    format!("https://api.github.com/repos/{repo}/releases/latest")
}

/// Checks GitHub Releases for a newer version, respecting `ProxyConfig` and SSRF policy.
pub async fn check_for_updates(
    current_version: &str,
    proxy: &ProxyConfig,
    allow_local_network: bool,
    skipped_version: Option<&str>,
    api_url_override: Option<&str>,
) -> Result<UpdateInfo, UpdateError> {
    let client = build_http_client(proxy)?;
    let url = api_url_override
        .map(str::to_string)
        .unwrap_or_else(latest_release_api_url);

    let mut headers = BTreeMap::new();
    headers.insert("Accept".into(), "application/vnd.github+json".into());
    headers.insert("X-GitHub-Api-Version".into(), "2022-11-28".into());
    let auth = AuthContext {
        headers,
        user_agent: Some(format!("MagicDown/{current_version}")),
        ..Default::default()
    };

    let (resp, final_url, _) =
        send_with_safe_redirects(&client, Method::GET, &url, &auth, None, allow_local_network)
            .await?;

    if !resp.status().is_success() {
        return Err(UpdateError::HttpStatus {
            status: resp.status().as_u16(),
            url: final_url.to_string(),
        });
    }

    let bytes = read_bounded_response(resp, MAX_RELEASE_JSON_BYTES).await?;
    let body = String::from_utf8(bytes)
        .map_err(|e| UpdateError::InvalidMetadata(format!("non-UTF-8 release JSON: {e}")))?;

    parse_github_release_json(&body, current_version, skipped_version)
}

/// Validates that an auto-updater URL uses HTTPS and points exclusively to a trusted GitHub release host.
pub fn validate_trusted_update_url(raw_url: &str) -> Result<url::Url, UpdateError> {
    let parsed = url::Url::parse(raw_url)
        .map_err(|e| UpdateError::UntrustedOrigin(format!("invalid url '{raw_url}': {e}")))?;
    validate_trusted_update_parsed(&parsed).map_err(UpdateError::UntrustedOrigin)?;
    Ok(parsed)
}

fn validate_trusted_update_parsed(parsed: &url::Url) -> Result<(), String> {
    if !parsed.scheme().eq_ignore_ascii_case("https") {
        return Err(format!(
            "scheme '{}' is not allowed for updates (https required): {parsed}",
            parsed.scheme()
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| format!("missing host in update URL: {parsed}"))?
        .to_ascii_lowercase();
    if !TRUSTED_UPDATE_HOSTS.contains(&host.as_str()) {
        return Err(format!(
            "host '{host}' is not in trusted GitHub release allowlist: {parsed}"
        ));
    }
    Ok(())
}

/// Downloads `SHA256SUMS.txt` and the Windows installer, strictly verifies HTTPS + GitHub host
/// origin pinning (initial URL + every redirect hop) and SHA-256 digest before finalizing `.exe`,
/// deleting any tampered/partial file on mismatch.
pub async fn download_and_verify_update(
    info: &UpdateInfo,
    dest_dir: &Path,
    proxy: &ProxyConfig,
    allow_local_network: bool,
) -> Result<(PathBuf, String), UpdateError> {
    download_and_verify_update_inner(info, dest_dir, proxy, allow_local_network, true).await
}

async fn download_and_verify_update_inner(
    info: &UpdateInfo,
    dest_dir: &Path,
    proxy: &ProxyConfig,
    allow_local_network: bool,
    enforce_trusted_origin: bool,
) -> Result<(PathBuf, String), UpdateError> {
    let installer_url = info
        .installer_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| UpdateError::MissingAsset(INSTALLER_ASSET_NAME.into()))?;
    let checksums_url = info
        .checksums_url
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| UpdateError::MissingAsset(CHECKSUMS_ASSET_NAME.into()))?;

    if enforce_trusted_origin {
        validate_trusted_update_url(checksums_url)?;
        validate_trusted_update_url(installer_url)?;
    }

    let asset_name = info
        .installer_filename
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(INSTALLER_ASSET_NAME);
    let safe_name = sanitize_windows_filename(asset_name);

    let client = build_http_client(proxy)?;
    let auth = AuthContext {
        user_agent: Some(format!("MagicDown/{}", info.current_version)),
        ..Default::default()
    };

    let hop_check = |u: &url::Url| -> Result<(), String> {
        if enforce_trusted_origin {
            validate_trusted_update_parsed(u)
        } else {
            Ok(())
        }
    };

    // 1. Download & parse SHA256SUMS.txt first (mandatory).
    let (cs_resp, cs_url, _) = send_with_safe_redirects_checked(
        &client,
        Method::GET,
        checksums_url,
        &auth,
        None,
        allow_local_network,
        hop_check,
    )
    .await
    .map_err(|e| match e {
        ProbeError::UntrustedUrl(msg) => UpdateError::UntrustedOrigin(msg),
        other => UpdateError::Probe(other),
    })?;
    if enforce_trusted_origin {
        validate_trusted_update_parsed(&cs_url).map_err(UpdateError::UntrustedOrigin)?;
    }
    if !cs_resp.status().is_success() {
        return Err(UpdateError::HttpStatus {
            status: cs_resp.status().as_u16(),
            url: cs_url.to_string(),
        });
    }
    let cs_bytes = read_bounded_response(cs_resp, MAX_CHECKSUMS_BYTES).await?;
    let cs_text = String::from_utf8_lossy(&cs_bytes);
    let sums = parse_sha256sums(&cs_text);
    let expected_sha256 = sums
        .get(asset_name)
        .or_else(|| sums.get(&safe_name))
        .cloned()
        .ok_or_else(|| UpdateError::MissingChecksum(asset_name.to_string()))?;

    // 2. Stream installer to a `.part` file while computing SHA-256.
    std::fs::create_dir_all(dest_dir)?;
    let part_path = dest_dir.join(format!("{safe_name}.part"));
    let final_path = dest_dir.join(&safe_name);
    let _ = std::fs::remove_file(&part_path);

    let (inst_resp, inst_url, _) = send_with_safe_redirects_checked(
        &client,
        Method::GET,
        installer_url,
        &auth,
        None,
        allow_local_network,
        hop_check,
    )
    .await
    .map_err(|e| match e {
        ProbeError::UntrustedUrl(msg) => UpdateError::UntrustedOrigin(msg),
        other => UpdateError::Probe(other),
    })?;
    if enforce_trusted_origin {
        validate_trusted_update_parsed(&inst_url).map_err(UpdateError::UntrustedOrigin)?;
    }
    if !inst_resp.status().is_success() {
        return Err(UpdateError::HttpStatus {
            status: inst_resp.status().as_u16(),
            url: inst_url.to_string(),
        });
    }

    let mut file = std::fs::File::create(&part_path)?;
    let mut hasher = Sha256::new();
    let mut stream = inst_resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = match chunk_res {
            Ok(c) => c,
            Err(e) => {
                drop(file);
                let _ = std::fs::remove_file(&part_path);
                return Err(UpdateError::Http(e));
            }
        };
        if let Err(e) = file.write_all(&chunk) {
            drop(file);
            let _ = std::fs::remove_file(&part_path);
            return Err(UpdateError::Io(e));
        }
        hasher.update(&chunk);
    }
    file.flush()?;
    drop(file);

    // 3. Strictly verify SHA-256 BEFORE promoting `.part` -> `.exe`.
    let actual_sha256 = hex::encode(hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = std::fs::remove_file(&part_path);
        return Err(UpdateError::ChecksumMismatch {
            file: safe_name,
            expected: expected_sha256,
            actual: actual_sha256,
        });
    }

    if final_path.exists() {
        let _ = std::fs::remove_file(&final_path);
    }
    std::fs::rename(&part_path, &final_path)?;

    Ok((final_path, actual_sha256))
}

/// Launches a SHA-256-verified Inno Setup installer silently so it can close running Magic Down
/// processes cleanly, replace binaries, and restart the app.
pub fn launch_silent_installer(installer_path: &Path) -> Result<(), UpdateError> {
    if !installer_path.is_file() {
        return Err(UpdateError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("installer not found: {}", installer_path.display()),
        )));
    }

    let mut cmd = std::process::Command::new(installer_path);
    cmd.args(["/SILENT", "/CLOSEAPPLICATIONS", "/NORESTART"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    cmd.spawn()?;
    Ok(())
}

async fn read_bounded_response(
    resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, UpdateError> {
    let mut out = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if out.len() + chunk.len() > max_bytes {
            return Err(UpdateError::InvalidMetadata(format!(
                "response exceeded {max_bytes} bytes limit"
            )));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use tokio::net::TcpListener;
    use uuid::Uuid;

    #[test]
    fn semver_parsing_and_comparison() {
        assert!(is_newer_version("0.1.0", "0.2.0").unwrap());
        assert!(is_newer_version("0.1.0", "v0.1.1").unwrap());
        assert!(is_newer_version("0.1.0-beta.1", "0.1.0").unwrap());
        assert!(is_newer_version("0.1.0-alpha.2", "0.1.0-alpha.10").unwrap());
        assert!(!is_newer_version("0.2.0", "0.2.0").unwrap());
        assert!(!is_newer_version("0.2.0", "0.1.9").unwrap());
        assert!(!is_newer_version("1.0.0", "1.0.0-rc.1").unwrap());
        assert_eq!(
            parse_semver("v1.2.3+build.42").unwrap().canonical(),
            "1.2.3"
        );
        assert!(parse_semver("not-a-version").is_err());
        assert!(parse_semver("1.2").is_err());
    }

    #[test]
    fn parses_sha256sums_in_gnu_and_powershell_formats() {
        let h1 = "a".repeat(64);
        let h2 = "B".repeat(64);
        let text = format!(
            "# comment line\n\
             {h1}  MagicDown-Setup-x64.exe\n\
             {h2} *dist\\MagicDown-win-x64.zip\n\
             invalid-short-hash  ignored.bin\n"
        );
        let map = parse_sha256sums(&text);
        assert_eq!(map.get("MagicDown-Setup-x64.exe"), Some(&h1));
        assert_eq!(
            map.get("MagicDown-win-x64.zip"),
            Some(&"b".repeat(64))
        );
        assert!(!map.contains_key("ignored.bin"));
    }

    #[test]
    fn verifies_file_sha256_pass_and_mismatch() {
        let dir = std::env::temp_dir().join(format!("magicdown-upd-hash-{}", Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.exe");
        std::fs::write(&path, b"hello magicdown installer").unwrap();

        let expected = compute_file_sha256(&path).unwrap();
        assert_eq!(verify_file_sha256(&path, &expected).unwrap(), expected);

        let wrong = "0".repeat(64);
        assert!(matches!(
            verify_file_sha256(&path, &wrong),
            Err(UpdateError::ChecksumMismatch { .. })
        ));
        assert!(matches!(
            verify_file_sha256(&path, "not-hex"),
            Err(UpdateError::InvalidChecksum(_))
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_github_release_json_and_skipped_flag() {
        let json = r#"{
            "tag_name": "v0.3.0",
            "html_url": "https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/tag/v0.3.0",
            "body": "Release notes here",
            "published_at": "2026-12-08T10:00:00Z",
            "assets": [
                {
                    "name": "MagicDown-Setup-x64.exe",
                    "browser_download_url": "https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.3.0/MagicDown-Setup-x64.exe"
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.3.0/SHA256SUMS.txt"
                }
            ]
        }"#;

        let info = parse_github_release_json(json, "0.1.0", None).unwrap();
        assert!(info.update_available);
        assert!(!info.skipped);
        assert_eq!(info.latest_version, "0.3.0");
        assert_eq!(
            info.installer_filename.as_deref(),
            Some("MagicDown-Setup-x64.exe")
        );
        assert!(info.installer_url.is_some());
        assert!(info.checksums_url.is_some());

        let skipped = parse_github_release_json(json, "0.1.0", Some("v0.3.0")).unwrap();
        assert!(skipped.update_available);
        assert!(skipped.skipped);

        let same = parse_github_release_json(json, "0.3.0", None).unwrap();
        assert!(!same.update_available);
    }

    #[tokio::test]
    async fn download_and_verify_passes_valid_and_rejects_tampered_installer() {
        let good_payload = b"MZ-valid-installer-bytes-v0.2.0".to_vec();
        let good_hash = hex::encode(Sha256::digest(&good_payload));
        let checksums_body = format!("{good_hash}  MagicDown-Setup-x64.exe\n");

        let good_clone = good_payload.clone();
        let cs_clone = checksums_body.clone();
        let app = Router::new()
            .route(
                "/good/MagicDown-Setup-x64.exe",
                get(move || {
                    let data = good_clone.clone();
                    async move { data }
                }),
            )
            .route(
                "/tampered/MagicDown-Setup-x64.exe",
                get(|| async { b"MZ-TAMPERED-EVIL-BYTES".to_vec() }),
            )
            .route(
                "/SHA256SUMS.txt",
                get(move || {
                    let cs = cs_clone.clone();
                    async move { cs }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = std::env::temp_dir().join(format!("magicdown-upd-e2e-{}", Uuid::now_v7()));
        let base = format!("http://{addr}");

        // 1. Valid installer passes SHA-256 verification (local axum override in test)
        let valid_info = UpdateInfo {
            current_version: "0.1.0".into(),
            latest_version: "0.2.0".into(),
            update_available: true,
            release_url: format!("{base}/release"),
            release_notes: None,
            installer_url: Some(format!("{base}/good/MagicDown-Setup-x64.exe")),
            installer_filename: Some("MagicDown-Setup-x64.exe".into()),
            checksums_url: Some(format!("{base}/SHA256SUMS.txt")),
            published_at: None,
            skipped: false,
        };
        let (path, hash) = download_and_verify_update_inner(
            &valid_info,
            &dir,
            &ProxyConfig::default(),
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(hash, good_hash);
        assert!(path.is_file());
        assert_eq!(std::fs::read(&path).unwrap(), good_payload);

        // 2. Tampered installer MUST be rejected and NEVER promoted
        let dir_bad = std::env::temp_dir().join(format!("magicdown-upd-bad-{}", Uuid::now_v7()));
        let bad_info = UpdateInfo {
            installer_url: Some(format!("{base}/tampered/MagicDown-Setup-x64.exe")),
            ..valid_info.clone()
        };
        let err = download_and_verify_update_inner(
            &bad_info,
            &dir_bad,
            &ProxyConfig::default(),
            true,
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, UpdateError::ChecksumMismatch { .. }));
        assert!(!dir_bad.join("MagicDown-Setup-x64.exe").exists());
        assert!(!dir_bad.join("MagicDown-Setup-x64.exe.part").exists());

        // 3. SSRF policy blocks loopback when allow_local_network == false
        let ssrf_err = download_and_verify_update_inner(
            &valid_info,
            &dir_bad,
            &ProxyConfig::default(),
            false,
            false,
        )
        .await
        .unwrap_err();
        assert!(matches!(ssrf_err, UpdateError::Probe(_)));

        // 4. Production entrypoint strictly rejects non-HTTPS and non-GitHub hosts even with allow_local_network == true
        let untrusted_local =
            download_and_verify_update(&valid_info, &dir_bad, &ProxyConfig::default(), true)
                .await
                .unwrap_err();
        assert!(matches!(untrusted_local, UpdateError::UntrustedOrigin(_)));

        let evil_https = UpdateInfo {
            installer_url: Some("https://evil.example/MagicDown-Setup-x64.exe".into()),
            checksums_url: Some("https://evil.example/SHA256SUMS.txt".into()),
            ..valid_info.clone()
        };
        let untrusted_public =
            download_and_verify_update(&evil_https, &dir_bad, &ProxyConfig::default(), true)
                .await
                .unwrap_err();
        assert!(matches!(untrusted_public, UpdateError::UntrustedOrigin(_)));

        let http_github = UpdateInfo {
            installer_url: Some("http://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.2.0/MagicDown-Setup-x64.exe".into()),
            checksums_url: Some("https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.2.0/SHA256SUMS.txt".into()),
            ..valid_info.clone()
        };
        let untrusted_http =
            download_and_verify_update(&http_github, &dir_bad, &ProxyConfig::default(), true)
                .await
                .unwrap_err();
        assert!(matches!(untrusted_http, UpdateError::UntrustedOrigin(_)));

        // Trusted HTTPS GitHub release hosts pass URL validation
        assert!(validate_trusted_update_url("https://github.com/Hong-Duc-Dev-Labs/magic-down/releases/download/v0.2.0/SHA256SUMS.txt").is_ok());
        assert!(validate_trusted_update_url("https://objects.githubusercontent.com/github-production-release-asset/123").is_ok());
        assert!(validate_trusted_update_url("https://release-assets.githubusercontent.com/asset/123").is_ok());
        assert!(validate_trusted_update_url("https://github.com.evil.example/a").is_err());

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir_bad);
    }
}

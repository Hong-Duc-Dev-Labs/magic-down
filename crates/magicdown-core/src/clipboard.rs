use crate::category::{CategoryMatchInput, resolve_category};
use crate::probe::{is_disallowed_ip, sanitize_windows_filename};
use magicdown_protocol::{CategoryRule, ClipboardUrlCandidate};
use std::net::IpAddr;
use url::Url;

/// Extracts a safe downloadable URL candidate from clipboard text.
/// Security invariant: purely syntactic/local — NEVER resolves DNS or auto-probes URLs.
pub fn extract_clipboard_url_candidate(
    text: &str,
    allowed_extensions: &[String],
) -> Option<ClipboardUrlCandidate> {
    extract_clipboard_url_candidate_with_rules(text, allowed_extensions, &[])
}

/// Extracts a clipboard candidate and classifies it with user category rules.
pub fn extract_clipboard_url_candidate_with_rules(
    text: &str,
    allowed_extensions: &[String],
    category_rules: &[CategoryRule],
) -> Option<ClipboardUrlCandidate> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 || trimmed.contains(['\r', '\n', ' ', '\t']) {
        return None;
    }

    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" => {}
        _ => return None,
    }

    let host = parsed.host_str()?;
    if host.eq_ignore_ascii_case("localhost") || host.ends_with(".localhost") {
        return None;
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>()
        && is_disallowed_ip(ip)
    {
        return None;
    }

    let raw_name = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())?;
    let filename = sanitize_windows_filename(raw_name);
    let ext = filename.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase())?;
    if ext.is_empty() {
        return None;
    }

    if !allowed_extensions.is_empty()
        && !allowed_extensions
            .iter()
            .any(|allowed| allowed.trim_start_matches('.').eq_ignore_ascii_case(&ext))
    {
        return None;
    }

    let url = parsed.to_string();
    let category = resolve_category(
        category_rules,
        &CategoryMatchInput {
            url: &url,
            page_url: None,
            filename: &filename,
        },
    )
    .category;
    Some(ClipboardUrlCandidate {
        url,
        filename,
        category,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use magicdown_protocol::{
        CategoryPattern, CategoryPatternField, DownloadCategory, default_clipboard_extensions,
    };

    #[test]
    fn clipboard_filter_accepts_valid_urls_and_rejects_ssrf_and_noise() {
        let exts = default_clipboard_extensions();

        let ok = extract_clipboard_url_candidate("https://cdn.example.com/releases/app-1.0.zip", &exts)
            .unwrap();
        assert_eq!(ok.filename, "app-1.0.zip");
        assert_eq!(ok.category, DownloadCategory::Archives);

        // Rejects non-matching extensions and plain text
        assert!(extract_clipboard_url_candidate("https://example.com/index.html", &exts).is_none());
        assert!(extract_clipboard_url_candidate("just some copied text", &exts).is_none());
        assert!(extract_clipboard_url_candidate("ftp://example.com/a.zip", &exts).is_none());

        // Rejects loopback / private / metadata IPs without any network I/O
        assert!(extract_clipboard_url_candidate("http://127.0.0.1/payload.zip", &exts).is_none());
        assert!(extract_clipboard_url_candidate("http://localhost/payload.exe", &exts).is_none());
        assert!(extract_clipboard_url_candidate("http://169.254.169.254/latest.json", &exts).is_none());
        assert!(extract_clipboard_url_candidate("http://192.168.1.10/backup.tar.gz", &exts).is_none());
    }

    #[test]
    fn clipboard_category_uses_rules_before_extension_fallback() {
        let exts = default_clipboard_extensions();
        let rules = vec![CategoryRule {
            id: "sec".into(),
            name: "Security tools".into(),
            patterns: vec![CategoryPattern {
                field: CategoryPatternField::Url,
                pattern: "*releases.example.com/security/*".into(),
            }],
            match_all: false,
            category: DownloadCategory::Programs,
            folder: None,
            enabled: true,
        }];
        let ok = extract_clipboard_url_candidate_with_rules(
            "https://releases.example.com/security/tool.zip",
            &exts,
            &rules,
        )
        .unwrap();
        assert_eq!(ok.category, DownloadCategory::Programs);
    }
}

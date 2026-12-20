use crate::category::{CategoryMatchInput, resolve_category};
use crate::probe::{
    AuthContext, ProbeError, sanitize_windows_filename, send_with_safe_redirects,
    validate_url_target,
};
use futures_util::StreamExt;
use magicdown_protocol::{CategoryRule, SiteGrabItem, SiteGrabRequest, SiteGrabResult};
use reqwest::{Client, Method};
use std::collections::{HashMap, HashSet, VecDeque};
use thiserror::Error;
use url::Url;

const MAX_DEPTH_CAP: u8 = 3;
const MAX_PAGES_CAP: u16 = 100;
const MAX_HTML_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum GrabberError {
    #[error("probe/ssrf error: {0}")]
    Probe(#[from] ProbeError),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
}

/// Scans a web page (up to `max_depth <= 3` and `max_pages <= 100`) for downloadable links and media.
/// Enforces `validate_url_target` + `send_with_safe_redirects` on every hop and discovered URL,
/// drops all scan buffers before returning, and invokes `idle_hook` (`trim_working_set`) when done.
pub async fn scan_site(
    client: &Client,
    req: &SiteGrabRequest,
    allow_local_network: bool,
    idle_hook: Option<&(dyn Fn() + Send + Sync)>,
) -> Result<SiteGrabResult, GrabberError> {
    scan_site_with_rules(
        client,
        req,
        allow_local_network,
        idle_hook,
        &[],
    )
    .await
}

/// Same as [`scan_site`], classifying each discovered item with user category rules.
pub async fn scan_site_with_rules(
    client: &Client,
    req: &SiteGrabRequest,
    allow_local_network: bool,
    idle_hook: Option<&(dyn Fn() + Send + Sync)>,
    category_rules: &[CategoryRule],
) -> Result<SiteGrabResult, GrabberError> {
    let max_depth = req.max_depth.min(MAX_DEPTH_CAP);
    let max_pages = req.max_pages.clamp(1, MAX_PAGES_CAP);
    let root_url = validate_url_target(&req.url, allow_local_network).await?;
    let root_host = root_url.host_str().unwrap_or_default().to_ascii_lowercase();

    let result = scan_site_inner(
        client,
        &root_url,
        &root_host,
        max_depth,
        max_pages,
        req.same_domain_only,
        &req.extensions,
        allow_local_network,
        category_rules,
    )
    .await;

    if let Some(hook) = idle_hook {
        hook();
    }

    result
}

#[allow(clippy::too_many_arguments)]
async fn scan_site_inner(
    client: &Client,
    root_url: &Url,
    root_host: &str,
    max_depth: u8,
    max_pages: u16,
    same_domain_only: bool,
    extensions: &[String],
    allow_local_network: bool,
    category_rules: &[CategoryRule],
) -> Result<SiteGrabResult, GrabberError> {
    let mut visited_pages: HashSet<String> = HashSet::new();
    let mut seen_items: HashSet<String> = HashSet::new();
    let mut validated_hosts: HashMap<String, bool> = HashMap::new();
    let mut queue: VecDeque<(Url, u8)> = VecDeque::new();
    let mut items: Vec<SiteGrabItem> = Vec::new();
    let mut pages_scanned: u16 = 0;
    let mut truncated = false;

    validated_hosts.insert(root_host.to_string(), true);
    queue.push_back((root_url.clone(), 0));
    visited_pages.insert(root_url.as_str().to_string());

    let auth = AuthContext::default();

    while let Some((page_url, depth)) = queue.pop_front() {
        if pages_scanned >= max_pages {
            truncated = true;
            break;
        }
        pages_scanned += 1;

        let (resp, final_url, _) = match send_with_safe_redirects(
            client,
            Method::GET,
            page_url.as_str(),
            &auth,
            None,
            allow_local_network,
        )
        .await
        {
            Ok(v) => v,
            Err(e) => {
                if pages_scanned == 1 {
                    return Err(GrabberError::Probe(e));
                }
                continue;
            }
        };

        let is_html = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|ct| {
                let lower = ct.to_ascii_lowercase();
                lower.contains("text/html") || lower.contains("application/xhtml+xml")
            })
            .unwrap_or(true);

        if !is_html {
            continue;
        }

        let html = read_bounded_html(resp).await?;
        let discovered = extract_html_links(&html, &final_url);
        drop(html);

        for (tag, target_url) in discovered {
            let scheme = target_url.scheme();
            if scheme != "http" && scheme != "https" {
                continue;
            }

            let target_str = target_url.to_string();
            let raw_name = target_url
                .path_segments()
                .and_then(|mut s| s.next_back())
                .filter(|s| !s.is_empty())
                .unwrap_or("index.html");
            let filename = sanitize_windows_filename(raw_name);
            let ext = filename
                .rsplit_once('.')
                .map(|(_, e)| e.to_ascii_lowercase())
                .unwrap_or_default();

            let matches_ext = if extensions.is_empty() {
                tag != "a" || !ext.is_empty()
            } else {
                extensions
                    .iter()
                    .any(|wanted| wanted.trim_start_matches('.').eq_ignore_ascii_case(&ext))
            };
            let want_item = matches_ext && !seen_items.contains(&target_str);

            let same_domain = !same_domain_only
                || target_url
                    .host_str()
                    .map(|h| h.eq_ignore_ascii_case(root_host))
                    .unwrap_or(false);
            let want_crawl =
                tag == "a" && depth < max_depth && same_domain && !visited_pages.contains(&target_str);

            if !want_item && !want_crawl {
                continue;
            }

            let host_key = target_url
                .host_str()
                .map(|h| h.to_ascii_lowercase())
                .unwrap_or_default();
            let host_allowed = if let Some(&cached) = validated_hosts.get(&host_key) {
                cached
            } else {
                let ok = validate_url_target(target_url.as_str(), allow_local_network)
                    .await
                    .is_ok();
                if !host_key.is_empty() {
                    validated_hosts.insert(host_key, ok);
                }
                ok
            };
            if !host_allowed {
                continue;
            }

            if want_item && seen_items.insert(target_str.clone()) {
                let category = resolve_category(
                    category_rules,
                    &CategoryMatchInput {
                        url: &target_str,
                        page_url: Some(final_url.as_str()),
                        filename: &filename,
                    },
                )
                .category;
                items.push(SiteGrabItem {
                    url: target_str.clone(),
                    category,
                    filename,
                    source_tag: tag.to_string(),
                    depth,
                });
            }

            if want_crawl && visited_pages.insert(target_str) {
                queue.push_back((target_url, depth + 1));
            }
        }
    }

    Ok(SiteGrabResult {
        root_url: root_url.to_string(),
        pages_scanned,
        items,
        truncated,
    })
}

async fn read_bounded_html(resp: reqwest::Response) -> Result<String, GrabberError> {
    let mut stream = resp.bytes_stream();
    let mut buf = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        let remaining = MAX_HTML_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        buf.extend_from_slice(&chunk[..take]);
        if take < chunk.len() {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Zero-DOM streaming attribute scanner for `<a>`, `<img>`, `<video>`, `<audio>`, and `<source>`.
pub fn extract_html_links(html: &str, base_url: &Url) -> Vec<(&'static str, Url)> {
    let mut out = Vec::new();
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let Some(rel_end) = lower[i..].find('>') else {
            break;
        };
        let tag_raw = &html[i + 1..i + rel_end];
        let tag_lower = &lower[i + 1..i + rel_end];
        let trimmed = tag_lower.trim_start();

        let Some((tag_name, attr_name)) = match_html_tag(trimmed) else {
            i += rel_end + 1;
            continue;
        };

        if let Some(raw_val) = extract_attr_value(tag_raw, tag_lower, attr_name) {
            let trimmed_val = raw_val.trim();
            if !trimmed_val.is_empty()
                && !trimmed_val.starts_with('#')
                && !trimmed_val.to_ascii_lowercase().starts_with("javascript:")
                && !trimmed_val.to_ascii_lowercase().starts_with("mailto:")
                && let Ok(resolved) = base_url.join(trimmed_val)
            {
                out.push((tag_name, resolved));
            }
        }

        i += rel_end + 1;
    }

    out
}

fn match_html_tag(trimmed_lower: &str) -> Option<(&'static str, &'static str)> {
    const TAGS: &[(&str, &str)] = &[
        ("a", "href"),
        ("img", "src"),
        ("video", "src"),
        ("audio", "src"),
        ("source", "src"),
    ];
    for &(tag, attr) in TAGS {
        if let Some(rest) = trimmed_lower.strip_prefix(tag)
            && rest
                .as_bytes()
                .first()
                .is_some_and(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r'))
        {
            return Some((tag, attr));
        }
    }
    None
}

fn extract_attr_value<'a>(tag_raw: &'a str, tag_lower: &str, attr: &str) -> Option<&'a str> {
    let mut search_from = 0;
    while let Some(pos) = tag_lower[search_from..].find(attr) {
        let abs = search_from + pos;
        let before_ok = abs == 0
            || tag_lower.as_bytes()[abs - 1].is_ascii_whitespace()
            || tag_lower.as_bytes()[abs - 1] == b'/';
        let after_idx = abs + attr.len();
        if !before_ok || after_idx >= tag_lower.len() {
            search_from = abs + attr.len();
            continue;
        }
        let rest_lower = tag_lower[after_idx..].trim_start();
        let ws_len = tag_lower[after_idx..].len() - rest_lower.len();
        if !rest_lower.starts_with('=') {
            search_from = abs + attr.len();
            continue;
        }
        let val_start_in_raw = after_idx + ws_len + 1;
        let val_trimmed = tag_raw[val_start_in_raw..].trim_start();
        if let Some(quoted) = val_trimmed.strip_prefix('"') {
            return quoted.split('"').next();
        }
        if let Some(quoted) = val_trimmed.strip_prefix('\'') {
            return quoted.split('\'').next();
        }
        return val_trimmed
            .split(|c: char| c.is_ascii_whitespace() || c == '>')
            .next();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, response::Html, routing::get};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[tokio::test]
    async fn scan_site_refuses_ssrf_and_respects_depth_and_idle_hook() {
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        // Direct SSRF URL is rejected when allow_local_network = false
        let ssrf_req = SiteGrabRequest {
            url: "http://127.0.0.1:8080/index.html".into(),
            max_depth: 2,
            max_pages: 10,
            same_domain_only: true,
            extensions: vec![],
        };
        let err = scan_site(&client, &ssrf_req, false, None).await.unwrap_err();
        assert!(matches!(err, GrabberError::Probe(ProbeError::BlockedPrivateHost(_))));

        // Local test server with allow_local_network = true verifies HTML extraction, depth=1, and idle_hook
        let app = Router::new()
            .route(
                "/",
                get(|| async {
                    Html(
                        r#"<html><body>
                        <a href="/sub">Subpage</a>
                        <a href="http://169.254.169.254/latest/meta-data/">SSRF</a>
                        <img src="/assets/logo.png">
                        <video src="/media/intro.mp4"></video>
                        </body></html>"#,
                    )
                }),
            )
            .route(
                "/sub",
                get(|| async {
                    Html(r#"<html><body><a href="/files/archive.zip">Download</a></body></html>"#)
                }),
            );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let hook_called = Arc::new(AtomicBool::new(false));
        let hook_flag = Arc::clone(&hook_called);
        let hook = move || {
            hook_flag.store(true, Ordering::SeqCst);
        };

        let req = SiteGrabRequest {
            url: format!("http://{addr}/"),
            max_depth: 1,
            max_pages: 10,
            same_domain_only: true,
            extensions: vec!["png".into(), "mp4".into(), "zip".into()],
        };
        let res = scan_site(&client, &req, true, Some(&hook)).await.unwrap();
        assert!(hook_called.load(Ordering::SeqCst));
        assert_eq!(res.pages_scanned, 2);
        let urls: Vec<&str> = res.items.iter().map(|i| i.url.as_str()).collect();
        assert!(urls.iter().any(|u| u.ends_with("/assets/logo.png")));
        assert!(urls.iter().any(|u| u.ends_with("/media/intro.mp4")));
        assert!(urls.iter().any(|u| u.ends_with("/files/archive.zip")));
        assert!(!urls.iter().any(|u| u.contains("169.254.169.254")));

        server.abort();
    }

    #[test]
    fn extract_html_links_handles_multiline_tags() {
        let base = Url::parse("https://example.com/dir/page.html").unwrap();
        let html = "<a\nhref=\"/files/multi.zip\">Multi</a><img\r\nsrc=\"pic.png\">";
        let links = extract_html_links(html, &base);
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].0, "a");
        assert_eq!(links[0].1.as_str(), "https://example.com/files/multi.zip");
        assert_eq!(links[1].0, "img");
        assert_eq!(links[1].1.as_str(), "https://example.com/dir/pic.png");
    }
}

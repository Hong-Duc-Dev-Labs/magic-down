//! Browser fingerprint profiles: per-request header sets plus a bounded client cache.
//!
//! The fallback implementation uses `reqwest` (rustls) with Chrome/Firefox/Safari header
//! parity. TLS ClientHello (JA3/JA4) parity requires a BoringSSL-based client; see the
//! phase-03 decision record for the measured gap.

use crate::probe::AuthContext;
use crate::proxy::{ProxyError, build_http_client_async, build_http_client_builder};
use magicdown_protocol::{ClientBrowser, ClientPlatform, ClientProfile};
use reqwest::Client;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use tokio::sync::RwLock;

/// Hard bound on cached `reqwest::Client` instances (one per distinct proxy generation).
const MAX_CACHED_CLIENTS: usize = 4;

/// Returns the browser User-Agent for a profile.
pub fn profile_user_agent(profile: &ClientProfile) -> String {
    match (profile.browser, profile.platform) {
        (ClientBrowser::Chrome, ClientPlatform::Windows) => format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
            profile.version
        ),
        (ClientBrowser::Chrome, ClientPlatform::Macos) => format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
            profile.version
        ),
        (ClientBrowser::Chrome, ClientPlatform::Linux) => format!(
            "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/{}.0.0.0 Safari/537.36",
            profile.version
        ),
        (ClientBrowser::Firefox, ClientPlatform::Windows) => format!(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:{}.0) Gecko/20100101 Firefox/{}.0",
            profile.version, profile.version
        ),
        (ClientBrowser::Firefox, ClientPlatform::Macos) => format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:{}.0) Gecko/20100101 Firefox/{}.0",
            profile.version, profile.version
        ),
        (ClientBrowser::Firefox, ClientPlatform::Linux) => format!(
            "Mozilla/5.0 (X11; Linux x86_64; rv:{}.0) Gecko/20100101 Firefox/{}.0",
            profile.version, profile.version
        ),
        (ClientBrowser::Safari, _) => format!(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{}.0 Safari/605.1.15",
            profile.version
        ),
    }
}

/// Browser-consistent request headers for a profile (only values a real browser sends).
pub fn profile_headers(profile: &ClientProfile) -> BTreeMap<String, String> {
    let mut h = BTreeMap::new();
    h.insert("User-Agent".into(), profile_user_agent(profile));
    match profile.browser {
        ClientBrowser::Chrome => {
            let platform = match profile.platform {
                ClientPlatform::Windows => "\"Windows\"",
                ClientPlatform::Macos => "\"macOS\"",
                ClientPlatform::Linux => "\"Linux\"",
            };
            let major = &profile.version;
            h.insert(
                "sec-ch-ua".into(),
                format!("\"Google Chrome\";v=\"{major}\", \"Chromium\";v=\"{major}\", \"Not_A Brand\";v=\"24\""),
            );
            h.insert("sec-ch-ua-mobile".into(), "?0".into());
            h.insert("sec-ch-ua-platform".into(), platform.into());
            h.insert("Accept".into(), "*/*".into());
            h.insert("Accept-Language".into(), "en-US,en;q=0.9".into());
        }
        ClientBrowser::Firefox => {
            h.insert(
                "Accept".into(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
            );
            h.insert("Accept-Language".into(), "en-US,en;q=0.5".into());
            h.insert("Upgrade-Insecure-Requests".into(), "1".into());
        }
        ClientBrowser::Safari => {
            h.insert(
                "Accept".into(),
                "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8".into(),
            );
            h.insert("Accept-Language".into(), "en-US,en;q=0.9".into());
        }
    }
    // Browser-supplied URL downloads behave like a document navigation, not a fetch().
    h.insert("Sec-Fetch-Dest".into(), "document".into());
    h.insert("Sec-Fetch-Mode".into(), "navigate".into());
    h.insert("Sec-Fetch-Site".into(), "none".into());
    h
}

/// Merges profile headers into an `AuthContext` without overriding explicitly supplied values.
pub fn apply_profile_to_auth(auth: &AuthContext, profile: &ClientProfile) -> AuthContext {
    let mut effective = auth.clone();
    let mut existing: Vec<String> = effective
        .headers
        .keys()
        .map(|k| k.to_ascii_lowercase())
        .collect();
    let profile_headers = profile_headers(profile);
    let profile_ua = profile_headers
        .get("User-Agent")
        .cloned()
        .unwrap_or_default();
    if effective.user_agent.is_none() && !existing.iter().any(|k| k == "user-agent") {
        effective.user_agent = Some(profile_ua);
    }
    for (k, v) in profile_headers {
        if k.eq_ignore_ascii_case("user-agent") {
            continue;
        }
        let lower = k.to_ascii_lowercase();
        if !existing.iter().any(|e| e == &lower) {
            effective.headers.insert(k, v);
            existing.push(lower);
        }
    }
    effective
}

/// Resolves the effective profile: per-download -> per-host remembered -> global default.
pub fn resolve_profile(
    per_download: Option<&str>,
    per_host: Option<&str>,
    global_default: &str,
) -> ClientProfile {
    per_download
        .and_then(|s| s.parse().ok())
        .or_else(|| per_host.and_then(|s| s.parse().ok()))
        .or_else(|| global_default.parse().ok())
        .unwrap_or_default()
}

/// Picks a different browser family for a one-shot retry (never loops).
pub fn next_profile(current: &ClientProfile) -> Option<ClientProfile> {
    let candidates: &[&str] = match current.browser {
        ClientBrowser::Chrome => &["firefox-133-windows", "safari-18-macos"],
        ClientBrowser::Firefox => &["safari-18-macos", "chrome-131-windows"],
        ClientBrowser::Safari => &["chrome-131-windows", "firefox-133-windows"],
    };
    candidates
        .iter()
        .find(|c| **c != current.to_string())
        .and_then(|c| c.parse().ok())
}

struct ClientCache {
    clients: HashMap<String, Client>,
    order: VecDeque<String>,
}

/// Bounded LRU client factory (max 4 cached clients per proxy generation).
#[derive(Clone)]
pub struct HttpClientFactory {
    proxy: magicdown_protocol::ProxyConfig,
    cache: Arc<RwLock<ClientCache>>,
}

impl HttpClientFactory {
    pub async fn new(
        proxy: magicdown_protocol::ProxyConfig,
        default_profile: ClientProfile,
    ) -> Self {
        let client = build_http_client_async(&proxy)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("invalid proxy config ({e}); profile clients fall back to direct");
                build_http_client_fallback()
            });
        let key = default_profile.to_string();
        let mut clients = HashMap::new();
        clients.insert(key.clone(), client);
        Self {
            proxy,
            cache: Arc::new(RwLock::new(ClientCache {
                clients,
                order: VecDeque::from([key]),
            })),
        }
    }

    /// Returns a cached client for the profile, building it with the current proxy config.
    /// Repeated hit promotes the entry; insertion evicts the least-recently-used entry.
    pub async fn client_for(&self, profile: &ClientProfile) -> Result<Client, ProxyError> {
        let key = profile.to_string();
        let cached = {
            let cache = self.cache.read().await;
            cache.clients.get(&key).cloned()
        };
        if let Some(client) = cached {
            let mut cache = self.cache.write().await;
            if let Some(pos) = cache.order.iter().position(|k| *k == key) {
                cache.order.remove(pos);
            }
            cache.order.push_back(key);
            return Ok(client);
        }
        let builder = build_http_client_builder(&self.proxy)?;
        let client = builder.build()?;
        let mut cache = self.cache.write().await;
        while cache.clients.len() >= MAX_CACHED_CLIENTS {
            let Some(victim) = cache.order.pop_front() else {
                cache.clients.clear();
                break;
            };
            if victim != key {
                cache.clients.remove(&victim);
            }
        }
        cache.clients.insert(key.clone(), client.clone());
        cache.order.push_back(key);
        Ok(client)
    }
}

fn build_http_client_fallback() -> Client {
    Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(std::time::Duration::from_secs(20))
        .pool_idle_timeout(std::time::Duration::from_secs(30))
        .build()
        .expect("build fallback reqwest client")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(raw: &str) -> ClientProfile {
        raw.parse().unwrap()
    }

    #[test]
    fn chrome_profile_headers_are_browser_consistent() {
        let p = profile("chrome-131-windows");
        let h = profile_headers(&p);
        assert!(h["User-Agent"].contains("Chrome/131.0.0.0"));
        assert_eq!(h["sec-ch-ua-platform"], "\"Windows\"");
        assert_eq!(h["sec-ch-ua-mobile"], "?0");
        assert_eq!(h["Accept-Language"], "en-US,en;q=0.9");
        assert!(h["sec-ch-ua"].contains("Google Chrome"));
    }

    #[test]
    fn firefox_profile_has_no_client_hints() {
        let h = profile_headers(&profile("firefox-133-windows"));
        assert!(h["User-Agent"].contains("Firefox/133.0"));
        assert!(!h.contains_key("sec-ch-ua"));
        assert_eq!(
            h.get("Accept-Language").map(String::as_str),
            Some("en-US,en;q=0.5")
        );
    }

    #[test]
    fn explicit_auth_headers_win_over_profile_defaults() {
        let mut auth = AuthContext::default();
        auth.user_agent = Some("CustomAgent/1".into());
        auth.headers.insert("accept-language".into(), "vi-VN".into());
        let effective = apply_profile_to_auth(&auth, &profile("chrome-131-windows"));
        assert_eq!(effective.user_agent.as_deref(), Some("CustomAgent/1"));
        assert_eq!(
            effective
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("accept-language"))
                .map(|(_, v)| v.as_str()),
            Some("vi-VN")
        );
        assert!(effective.headers.contains_key("sec-ch-ua"));
    }

    #[test]
    fn resolution_order_and_next_profile() {
        let resolved = resolve_profile(None, Some("firefox-133-windows"), "chrome-131-windows");
        assert_eq!(resolved.to_string(), "firefox-133-windows");
        let resolved = resolve_profile(Some("safari-18-macos"), Some("firefox-133-windows"), "chrome-131-windows");
        assert_eq!(resolved.to_string(), "safari-18-macos");
        let next = next_profile(&profile("chrome-131-windows")).unwrap();
        assert_eq!(next.to_string(), "firefox-133-windows");
        assert_eq!(
            next_profile(&profile("safari-18-macos")).unwrap().to_string(),
            "chrome-131-windows"
        );
    }
}

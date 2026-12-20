use crate::db::{DbError, dpapi_decrypt_hex};
use magicdown_protocol::{CustomProxyKind, ProxyConfig, ProxyMode};
use reqwest::{Client, NoProxy, Proxy};
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::time::Duration;
use thiserror::Error;
use windows_sys::Win32::Foundation::GlobalFree;
use windows_sys::Win32::Networking::WinHttp::{
    WINHTTP_ACCESS_TYPE_NO_PROXY, WINHTTP_AUTOPROXY_AUTO_DETECT, WINHTTP_AUTOPROXY_CONFIG_URL,
    WINHTTP_AUTOPROXY_OPTIONS, WINHTTP_AUTO_DETECT_TYPE_DHCP, WINHTTP_AUTO_DETECT_TYPE_DNS_A,
    WINHTTP_CURRENT_USER_IE_PROXY_CONFIG, WINHTTP_PROXY_INFO, WinHttpCloseHandle,
    WinHttpGetIEProxyConfigForCurrentUser, WinHttpGetProxyForUrl, WinHttpOpen,
};

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("invalid proxy configuration: {0}")]
    InvalidConfig(String),
    #[error("dpapi decrypt error: {0}")]
    Dpapi(#[from] DbError),
    #[error("reqwest client build error: {0}")]
    Reqwest(#[from] reqwest::Error),
}

/// Builds a `reqwest::Client` configured according to `ProxyConfig`.
/// Redirects are always disabled so `probe.rs` and `worker.rs` enforce SSRF checks manually.
pub fn build_http_client(cfg: &ProxyConfig) -> Result<Client, ProxyError> {
    Ok(build_http_client_builder(cfg)?.build()?)
}

/// Builds a configured `reqwest::ClientBuilder` so callers can layer default headers/HTTP2 tuning.
pub fn build_http_client_builder(cfg: &ProxyConfig) -> Result<reqwest::ClientBuilder, ProxyError> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(20))
        .pool_idle_timeout(Duration::from_secs(30))
        .http2_adaptive_window(true)
        .http2_keep_alive_interval(Duration::from_secs(30));

    match cfg.mode {
        ProxyMode::None => {
            builder = builder.no_proxy();
        }
        ProxyMode::Custom => {
            let proxy = build_custom_proxy(cfg)?;
            builder = builder.proxy(proxy);
        }
        ProxyMode::SystemWinHttp => {
            for p in resolve_system_winhttp_proxies() {
                builder = builder.proxy(p);
            }
        }
        ProxyMode::PacScript => {
            if let Some(pac_url) = cfg.pac_url.as_deref().map(str::trim).filter(|s| !s.is_empty())
                && let Some((proxy_str, bypass)) =
                    winhttp_get_proxy_for_url(Some(pac_url), "https://example.com/")
            {
                for p in parse_winhttp_proxy_list_with_bypass(&proxy_str, bypass.as_deref()) {
                    builder = builder.proxy(p);
                }
            }
        }
    }

    Ok(builder)
}

/// Async-safe wrapper around `build_http_client` that offloads blocking WinHTTP WPAD/PAC
/// discovery to Tokio's blocking thread pool so async worker threads are never stalled.
pub async fn build_http_client_async(cfg: &ProxyConfig) -> Result<Client, ProxyError> {
    let cloned = cfg.clone();
    tokio::task::spawn_blocking(move || build_http_client(&cloned))
        .await
        .map_err(|e| ProxyError::InvalidConfig(format!("proxy builder task failed: {e}")))?
}

fn build_custom_proxy(cfg: &ProxyConfig) -> Result<Proxy, ProxyError> {
    let host = cfg
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty())
        .ok_or_else(|| ProxyError::InvalidConfig("custom proxy host is empty".into()))?;
    let port = cfg
        .port
        .filter(|&p| p > 0)
        .ok_or_else(|| ProxyError::InvalidConfig("custom proxy port is missing or 0".into()))?;

    let scheme = match cfg.custom_kind {
        CustomProxyKind::Http => "http",
        CustomProxyKind::Https => "https",
        CustomProxyKind::Socks5 => "socks5h",
    };

    let formatted_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let proxy_url = format!("{scheme}://{formatted_host}:{port}");
    let mut proxy =
        Proxy::all(&proxy_url).map_err(|e| ProxyError::InvalidConfig(e.to_string()))?;

    let username = cfg.username.as_deref().unwrap_or("");
    let password = match cfg.password_dpapi.as_deref() {
        Some(enc) if !enc.is_empty() => dpapi_decrypt_hex(enc)?,
        _ => String::new(),
    };
    if !username.is_empty() || !password.is_empty() {
        proxy = proxy.basic_auth(username, &password);
    }

    Ok(proxy)
}

fn resolve_system_winhttp_proxies() -> Vec<Proxy> {
    let mut ie_cfg = WINHTTP_CURRENT_USER_IE_PROXY_CONFIG {
        fAutoDetect: 0,
        lpszAutoConfigUrl: std::ptr::null_mut(),
        lpszProxy: std::ptr::null_mut(),
        lpszProxyBypass: std::ptr::null_mut(),
    };

    let ok = unsafe { WinHttpGetIEProxyConfigForCurrentUser(&mut ie_cfg) };
    if ok == 0 {
        return Vec::new();
    }

    let proxy_str = unsafe { take_winhttp_pwstr(ie_cfg.lpszProxy) };
    let pac_url = unsafe { take_winhttp_pwstr(ie_cfg.lpszAutoConfigUrl) };
    let bypass = unsafe { take_winhttp_pwstr(ie_cfg.lpszProxyBypass) };
    let auto_detect = ie_cfg.fAutoDetect != 0;

    if let Some(p) = proxy_str.filter(|s| !s.trim().is_empty()) {
        return parse_winhttp_proxy_list_with_bypass(&p, bypass.as_deref());
    }

    if (pac_url.is_some() || auto_detect)
        && let Some((resolved, pac_bypass)) =
            winhttp_get_proxy_for_url(pac_url.as_deref(), "https://example.com/")
    {
        let effective_bypass = pac_bypass.as_deref().or(bypass.as_deref());
        return parse_winhttp_proxy_list_with_bypass(&resolved, effective_bypass);
    }

    Vec::new()
}

fn winhttp_get_proxy_for_url(
    pac_url: Option<&str>,
    target_url: &str,
) -> Option<(String, Option<String>)> {
    let agent_w = to_wide_null("MagicDown/1.0");
    let session = unsafe {
        WinHttpOpen(
            agent_w.as_ptr(),
            WINHTTP_ACCESS_TYPE_NO_PROXY,
            std::ptr::null(),
            std::ptr::null(),
            0,
        )
    };
    if session.is_null() {
        return None;
    }

    let pac_w = pac_url.map(to_wide_null);
    let target_w = to_wide_null(target_url);

    let mut auto_opts = WINHTTP_AUTOPROXY_OPTIONS {
        dwFlags: if pac_w.is_some() {
            WINHTTP_AUTOPROXY_CONFIG_URL
        } else {
            WINHTTP_AUTOPROXY_AUTO_DETECT
        },
        dwAutoDetectFlags: if pac_w.is_some() {
            0
        } else {
            WINHTTP_AUTO_DETECT_TYPE_DHCP | WINHTTP_AUTO_DETECT_TYPE_DNS_A
        },
        lpszAutoConfigUrl: pac_w
            .as_ref()
            .map(|v| v.as_ptr())
            .unwrap_or(std::ptr::null()),
        lpvReserved: std::ptr::null_mut(),
        dwReserved: 0,
        fAutoLogonIfChallenged: 1,
    };

    let mut info = WINHTTP_PROXY_INFO {
        dwAccessType: 0,
        lpszProxy: std::ptr::null_mut(),
        lpszProxyBypass: std::ptr::null_mut(),
    };

    let ok = unsafe {
        WinHttpGetProxyForUrl(session, target_w.as_ptr(), &mut auto_opts, &mut info)
    };

    let result = if ok != 0 {
        let proxy = unsafe { take_winhttp_pwstr(info.lpszProxy) };
        let bypass = unsafe { take_winhttp_pwstr(info.lpszProxyBypass) };
        proxy.map(|p| (p, bypass))
    } else {
        unsafe {
            let _ = take_winhttp_pwstr(info.lpszProxy);
            let _ = take_winhttp_pwstr(info.lpszProxyBypass);
        }
        None
    };
    unsafe {
        WinHttpCloseHandle(session);
    }

    result
}

/// Converts a Windows WinHTTP/IE bypass list (e.g. `"*.corp.local;10.*;<local>"`)
/// into a `reqwest::NoProxy` filter.
pub fn parse_winhttp_bypass_list(bypass: &str) -> Option<NoProxy> {
    let mut rules: Vec<String> = Vec::new();
    for raw_item in bypass.split([';', ',']).map(str::trim).filter(|s| !s.is_empty()) {
        if raw_item.eq_ignore_ascii_case("<local>") {
            rules.push("localhost".into());
            rules.push("127.0.0.1".into());
            rules.push("::1".into());
        } else if let Some(rest) = raw_item.strip_prefix("*.") {
            if !rest.is_empty() {
                rules.push(format!(".{rest}"));
            }
        } else if !raw_item.contains('*') {
            rules.push(raw_item.to_string());
        }
    }
    if rules.is_empty() {
        return None;
    }
    NoProxy::from_string(&rules.join(","))
}

/// Parses WinHTTP/PAC proxy strings like `"127.0.0.1:8888"`, `"PROXY 127.0.0.1:8888; DIRECT"`,
/// `"SOCKS5 127.0.0.1:1080"`, `"HTTPS 127.0.0.1:8443"`,
/// or `"http=127.0.0.1:8080;https=127.0.0.1:8443;socks=127.0.0.1:1080"`.
pub fn parse_winhttp_proxy_list(raw: &str) -> Vec<Proxy> {
    parse_winhttp_proxy_list_with_bypass(raw, None)
}

/// Parses WinHTTP/PAC proxy directives and applies an optional `lpszProxyBypass` list to every proxy.
pub fn parse_winhttp_proxy_list_with_bypass(raw: &str, bypass: Option<&str>) -> Vec<Proxy> {
    let no_proxy = bypass.and_then(parse_winhttp_bypass_list);
    let mut out = Vec::new();
    for entry in raw.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        if entry.eq_ignore_ascii_case("DIRECT") {
            continue;
        }

        // Handle PAC directives: `PROXY host:port`, `HTTPS host:port`, `SOCKS host:port`, `SOCKS5 host:port`
        let mut parts = entry.split_whitespace();
        let first = parts.next().unwrap_or("");
        let rest = parts.next().map(str::trim).filter(|s| !s.is_empty());

        let proxy_opt = match (first.to_ascii_uppercase().as_str(), rest) {
            ("PROXY" | "HTTP", Some(addr)) => {
                let url = if addr.contains("://") {
                    addr.to_string()
                } else {
                    format!("http://{addr}")
                };
                Proxy::all(&url).ok()
            }
            ("HTTPS", Some(addr)) => {
                let url = if addr.contains("://") {
                    addr.to_string()
                } else {
                    format!("https://{addr}")
                };
                Proxy::all(&url).ok()
            }
            ("SOCKS" | "SOCKS5", Some(addr)) => {
                let url = if addr.contains("://") {
                    addr.to_string()
                } else {
                    format!("socks5h://{addr}")
                };
                Proxy::all(&url).ok()
            }
            _ => {
                if let Some((proto, addr)) = entry.split_once('=') {
                    let addr = addr.trim();
                    if addr.is_empty() {
                        None
                    } else {
                        match proto.trim().to_ascii_lowercase().as_str() {
                            "http" => Proxy::http(format!("http://{addr}")).ok(),
                            "https" => Proxy::https(format!("http://{addr}")).ok(),
                            "socks" | "socks5" => Proxy::all(format!("socks5h://{addr}")).ok(),
                            _ => None,
                        }
                    }
                } else {
                    let url = if entry.contains("://") {
                        entry.to_string()
                    } else {
                        format!("http://{entry}")
                    };
                    Proxy::all(&url).ok()
                }
            }
        };

        if let Some(p) = proxy_opt {
            out.push(p.no_proxy(no_proxy.clone()));
        }
    }
    out
}

fn to_wide_null(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

unsafe fn take_winhttp_pwstr(ptr: *mut u16) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let os = OsString::from_wide(slice);
        GlobalFree(ptr as _);
        Some(os.to_string_lossy().into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::dpapi_encrypt_hex;

    #[test]
    fn builds_custom_http_and_socks5_clients_with_dpapi_auth() {
        let enc_pw = dpapi_encrypt_hex("my-proxy-secret").unwrap();

        let http_cfg = ProxyConfig {
            mode: ProxyMode::Custom,
            pac_url: None,
            custom_kind: CustomProxyKind::Http,
            host: Some("127.0.0.1".into()),
            port: Some(8888),
            username: Some("proxyuser".into()),
            password_dpapi: Some(enc_pw.clone()),
            has_password: true,
        };
        assert!(build_http_client(&http_cfg).is_ok());

        let socks_cfg = ProxyConfig {
            mode: ProxyMode::Custom,
            pac_url: None,
            custom_kind: CustomProxyKind::Socks5,
            host: Some("127.0.0.1".into()),
            port: Some(1080),
            username: Some("proxyuser".into()),
            password_dpapi: Some(enc_pw),
            has_password: true,
        };
        assert!(build_http_client(&socks_cfg).is_ok());

        let bad_cfg = ProxyConfig {
            mode: ProxyMode::Custom,
            host: None,
            port: Some(8080),
            ..Default::default()
        };
        assert!(build_http_client(&bad_cfg).is_err());
    }

    #[test]
    fn parses_winhttp_proxy_formats() {
        assert_eq!(parse_winhttp_proxy_list("127.0.0.1:8888").len(), 1);
        assert_eq!(
            parse_winhttp_proxy_list("http=127.0.0.1:8080;https=127.0.0.1:8443;socks=127.0.0.1:1080")
                .len(),
            3
        );
        assert_eq!(parse_winhttp_proxy_list("PROXY 10.0.0.1:3128; DIRECT").len(), 1);
        // PAC SOCKS / SOCKS5 / HTTPS directives must be parsed cleanly
        assert_eq!(parse_winhttp_proxy_list("SOCKS 127.0.0.1:1080").len(), 1);
        assert_eq!(parse_winhttp_proxy_list("SOCKS5 127.0.0.1:1080").len(), 1);
        assert_eq!(parse_winhttp_proxy_list("HTTPS proxy.corp.local:8443").len(), 1);
        assert_eq!(
            parse_winhttp_proxy_list_with_bypass(
                "PROXY 10.0.0.1:3128; SOCKS5 10.0.0.2:1080",
                Some("*.corp.local;<local>;intranet.local"),
            )
            .len(),
            2
        );
        assert!(parse_winhttp_bypass_list("*.corp.local;<local>").is_some());
    }
}

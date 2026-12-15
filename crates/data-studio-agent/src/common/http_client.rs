use serde_json::Value;
use std::{env, time::Duration};

const SUPPORTED_PROXY_SCHEMES: &[&str] =
    &["http", "https", "socks4", "socks4a", "socks5", "socks5h"];

fn is_supported_proxy_url(candidate: &str) -> bool {
    reqwest::Url::parse(candidate)
        .ok()
        .is_some_and(|u| SUPPORTED_PROXY_SCHEMES.contains(&u.scheme()) && u.has_host())
}

fn get_proxy(http_proxy: Option<String>) -> Option<String> {
    if let Some(proxy) = http_proxy {
        let trimmed = proxy.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    env::var("HTTPS_PROXY")
        .ok()
        .or_else(|| env::var("https_proxy").ok())
        .or_else(|| env::var("HTTP_PROXY").ok())
        .or_else(|| env::var("http_proxy").ok())
        .or_else(|| env::var("ALL_PROXY").ok().filter(|p| is_supported_proxy_url(p.trim())))
        .or_else(|| env::var("all_proxy").ok().filter(|p| is_supported_proxy_url(p.trim())))
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
}

/// Scrub embedded `user:pass@` credentials from proxy URLs inside error/log strings.
pub fn sanitize_url_credentials(text: &str) -> String {
    let mut out = text.to_string();
    for scheme in ["http://", "https://", "socks4://", "socks4a://", "socks5://", "socks5h://"] {
        let mut search_start = 0usize;
        while let Some(rel) = out[search_start..].find(scheme) {
            let start = search_start + rel + scheme.len();
            let rest = &out[start..];
            let end_of_authority =
                rest.find(['/', ' ', '\'', '"', ')', ']', '\n', '\r']).unwrap_or(rest.len());
            let authority = &rest[..end_of_authority];
            if let Some(at_pos) = authority.rfind('@') {
                out.replace_range(start..start + at_pos, "[REDACTED]");
                search_start = start + "[REDACTED]".len() + 1;
            } else {
                search_start = start + end_of_authority;
            }
        }
    }
    out
}

/// Redact secret strings (API keys, proxy passwords, custom header values) and
/// any embedded URL credentials from diagnostic/error messages.
pub fn sanitize_secret_text(text: &str, secrets: &[&str]) -> String {
    let mut cleaned = sanitize_url_credentials(text);
    for secret in secrets {
        if secret.len() >= 4 {
            cleaned = cleaned.replace(secret, "[REDACTED]");
        }
    }
    cleaned
}

const CONNECT_TIMEOUT_SECS: u64 = 15;
const MAX_PROVIDER_REDIRECTS: usize = 10;

#[derive(Clone, Copy)]
enum RedirectMode {
    Default,
    SameOrigin,
    None,
}

fn is_safe_provider_redirect(prev: &reqwest::Url, next: &reqwest::Url) -> bool {
    let (Some(prev_host), Some(next_host)) = (prev.host_str(), next.host_str()) else {
        return false;
    };
    if prev_host != next_host {
        return false;
    }
    let same_origin = prev.scheme() == next.scheme()
        && prev.port_or_known_default() == next.port_or_known_default();
    let https_upgrade = prev.scheme() == "http"
        && next.scheme() == "https"
        && prev.port_or_known_default() == Some(80)
        && next.port_or_known_default() == Some(443);
    same_origin || https_upgrade
}

fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= MAX_PROVIDER_REDIRECTS {
            attempt.error("too many redirects")
        } else if attempt
            .previous()
            .last()
            .is_some_and(|prev| is_safe_provider_redirect(prev, attempt.url()))
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

pub fn create_http_client(
    proxy_mode: &str,
    proxy_url: Option<String>,
    ssl: Option<bool>,
    request_timeout: Option<Duration>,
) -> reqwest::Client {
    build_http_client(
        proxy_mode,
        proxy_url,
        None,
        None,
        ssl,
        request_timeout,
        RedirectMode::Default,
    )
}

pub(crate) fn create_provider_http_client(settings: &Value) -> reqwest::Client {
    create_provider_http_client_with_timeout(settings, None)
}

pub(crate) fn create_provider_http_client_with_timeout(
    settings: &Value,
    request_timeout: Option<Duration>,
) -> reqwest::Client {
    try_create_provider_http_client_with_timeout(settings, request_timeout).unwrap_or_else(|_| {
        let proxy_mode = settings.get("proxyMode").and_then(Value::as_str).unwrap_or("system");
        let proxy_url = settings.get("httpProxy").and_then(Value::as_str).map(str::to_owned);
        let skip_tls_verify =
            settings.get("skipTlsVerify").and_then(Value::as_bool).unwrap_or(false);
        let follow_redirects =
            settings.get("followProviderRedirects").and_then(Value::as_bool).unwrap_or(true);
        let redirect_mode =
            if follow_redirects { RedirectMode::SameOrigin } else { RedirectMode::None };
        build_http_client(
            proxy_mode,
            proxy_url,
            None,
            None,
            Some(!skip_tls_verify),
            request_timeout,
            redirect_mode,
        )
    })
}

pub(crate) fn try_create_provider_http_client(settings: &Value) -> Result<reqwest::Client, String> {
    try_create_provider_http_client_with_timeout(settings, None)
}

/// Fail-closed HTTP client builder for LLM requests (`loop_runner`, `compact`, `harness`).
/// Supports `none`, `system`, and `manual` (`http://`, `https://`, `socks4://`,
/// `socks4a://`, `socks5://`, `socks5h://`) with optional proxy auth and
/// `skipTlsVerify`. Invalid manual proxy URLs return an error instead of
/// silently bypassing corporate egress policy.
pub(crate) fn try_create_provider_http_client_with_timeout(
    settings: &Value,
    request_timeout: Option<Duration>,
) -> Result<reqwest::Client, String> {
    let proxy_mode = settings.get("proxyMode").and_then(Value::as_str).unwrap_or("system");
    let proxy_url = settings
        .get("httpProxy")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let proxy_username = settings
        .get("proxyUsername")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let proxy_password = settings
        .get("proxyPassword")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let skip_tls_verify = settings.get("skipTlsVerify").and_then(Value::as_bool).unwrap_or(false);
    let follow_redirects =
        settings.get("followProviderRedirects").and_then(Value::as_bool).unwrap_or(true);
    let redirect_mode =
        if follow_redirects { RedirectMode::SameOrigin } else { RedirectMode::None };

    try_build_http_client(
        proxy_mode,
        proxy_url,
        proxy_username,
        proxy_password,
        Some(!skip_tls_verify),
        request_timeout,
        redirect_mode,
    )
}

fn build_manual_proxy(
    raw_url: &str,
    proxy_username: Option<&str>,
    proxy_password: Option<&str>,
) -> Result<reqwest::Proxy, String> {
    let parsed = reqwest::Url::parse(raw_url).map_err(|_| {
        format!(
            "Invalid proxy URL '{}': expected http://, https://, socks4://, socks4a://, socks5://, or socks5h://",
            sanitize_url_credentials(raw_url)
        )
    })?;

    if !SUPPORTED_PROXY_SCHEMES.contains(&parsed.scheme()) || !parsed.has_host() {
        return Err(format!(
            "Unsupported proxy URL '{}': expected http://, https://, socks4://, socks4a://, socks5://, or socks5h://",
            sanitize_url_credentials(raw_url)
        ));
    }

    let mut clean_url = parsed.clone();
    let embedded_user =
        if !parsed.username().is_empty() { Some(parsed.username().to_string()) } else { None };
    let embedded_pass = parsed.password().map(str::to_string);
    let _ = clean_url.set_username("");
    let _ = clean_url.set_password(None);

    let mut proxy = reqwest::Proxy::all(clean_url.as_str()).map_err(|e| {
        format!(
            "Failed to configure proxy '{}': {}",
            sanitize_url_credentials(raw_url),
            sanitize_url_credentials(&e.to_string())
        )
    })?;

    let effective_user = proxy_username.map(str::to_string).or(embedded_user);
    let effective_pass = proxy_password.map(str::to_string).or(embedded_pass);
    if effective_user.is_some() || effective_pass.is_some() {
        proxy = proxy.basic_auth(
            effective_user.as_deref().unwrap_or(""),
            effective_pass.as_deref().unwrap_or(""),
        );
    }

    Ok(proxy)
}

fn try_build_http_client(
    proxy_mode: &str,
    proxy_url: Option<String>,
    proxy_username: Option<String>,
    proxy_password: Option<String>,
    ssl: Option<bool>,
    request_timeout: Option<Duration>,
    redirect_mode: RedirectMode,
) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::ClientBuilder::new()
        .danger_accept_invalid_certs(!ssl.unwrap_or(true))
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS));

    if let Some(duration) = request_timeout {
        builder = builder.timeout(duration);
    }

    match proxy_mode {
        "manual" => {
            builder = builder.no_proxy();
            let raw = proxy_url.ok_or_else(|| {
                "Manual proxy mode requires a proxy URL (http://, https://, socks5://, or socks5h://)".to_string()
            })?;
            let proxy =
                build_manual_proxy(&raw, proxy_username.as_deref(), proxy_password.as_deref())?;
            builder = builder.proxy(proxy);
        },
        "none" => {
            builder = builder.no_proxy();
        },
        _ => {
            // System proxy mode: reqwest's built-in `system-proxy` + `socks` features
            // honor OS proxy configuration and HTTP_PROXY/HTTPS_PROXY/ALL_PROXY
            // including socks5:// and socks5h://.
        },
    }

    match redirect_mode {
        RedirectMode::Default => {},
        RedirectMode::SameOrigin => {
            builder = builder.redirect(same_origin_redirect_policy());
        },
        RedirectMode::None => {
            builder = builder.redirect(reqwest::redirect::Policy::none());
        },
    }

    builder.build().map_err(|e| {
        format!("Failed to build HTTP client: {}", sanitize_url_credentials(&e.to_string()))
    })
}

fn build_http_client(
    proxy_mode: &str,
    proxy_url: Option<String>,
    proxy_username: Option<String>,
    proxy_password: Option<String>,
    ssl: Option<bool>,
    request_timeout: Option<Duration>,
    redirect_mode: RedirectMode,
) -> reqwest::Client {
    let resolved_manual = if proxy_mode == "manual" { get_proxy(proxy_url) } else { proxy_url };
    if proxy_mode == "manual" && resolved_manual.is_none() {
        return try_build_http_client(
            "none",
            None,
            None,
            None,
            ssl,
            request_timeout,
            redirect_mode,
        )
        .expect("Failed to build HTTP client");
    }
    match try_build_http_client(
        proxy_mode,
        resolved_manual,
        proxy_username,
        proxy_password,
        ssl,
        request_timeout,
        redirect_mode,
    ) {
        Ok(client) => client,
        Err(e) => {
            eprintln!("[agent-lib] {}", sanitize_url_credentials(&e));
            try_build_http_client("none", None, None, None, ssl, request_timeout, redirect_mode)
                .expect("Failed to build HTTP client")
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    #[test]
    fn is_safe_provider_redirect_allows_same_origin_and_https_upgrade() {
        let same_origin = is_safe_provider_redirect(
            &reqwest::Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
            &reqwest::Url::parse("https://api.anthropic.com/v1/messages/").unwrap(),
        );
        assert!(same_origin);

        let https_upgrade = is_safe_provider_redirect(
            &reqwest::Url::parse("http://api.example.com/v1/models").unwrap(),
            &reqwest::Url::parse("https://api.example.com/v1/models").unwrap(),
        );
        assert!(https_upgrade);
    }

    #[test]
    fn is_safe_provider_redirect_blocks_cross_host_cross_port_and_downgrade() {
        assert!(!is_safe_provider_redirect(
            &reqwest::Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
            &reqwest::Url::parse("https://evil.example.com/v1/messages").unwrap(),
        ));
        assert!(!is_safe_provider_redirect(
            &reqwest::Url::parse("http://127.0.0.1:8080/v1/messages").unwrap(),
            &reqwest::Url::parse("http://127.0.0.1:9090/v1/messages").unwrap(),
        ));
        assert!(!is_safe_provider_redirect(
            &reqwest::Url::parse("https://api.anthropic.com/v1/messages").unwrap(),
            &reqwest::Url::parse("http://api.anthropic.com/v1/messages").unwrap(),
        ));
        assert!(!is_safe_provider_redirect(
            &reqwest::Url::parse("http://api.example.com:8080/v1/models").unwrap(),
            &reqwest::Url::parse("https://api.example.com/v1/models").unwrap(),
        ));
    }

    #[tokio::test]
    async fn provider_client_can_refuse_same_origin_redirects() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{address}/target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let client = create_provider_http_client(&serde_json::json!({
            "proxyMode": "none", "followProviderRedirects": false
        }));
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            client.post(format!("http://{address}/provider")).send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn provider_client_follows_same_origin_redirects_by_default() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut first, _) = listener.accept().unwrap();
            let mut first_lines = BufReader::new(&first).lines();
            let first_req = first_lines.next().unwrap().unwrap();
            assert!(first_req.starts_with("POST /old "));
            for line in first_lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                first,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{address}/new\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();

            let (mut second, _) = listener.accept().unwrap();
            let mut second_lines = BufReader::new(&second).lines();
            let second_req = second_lines.next().unwrap().unwrap();
            assert!(second_req.starts_with("POST /new "));
            for line in second_lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(second, "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .unwrap();
        });
        let client = create_provider_http_client(&serde_json::json!({
            "proxyMode": "none"
        }));
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            client.post(format!("http://{address}/old")).send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        assert_eq!(response.text().await.unwrap(), "ok");
        server.join().unwrap();
    }

    #[tokio::test]
    async fn provider_client_blocks_cross_origin_redirects_by_default() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let target = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let location = target.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{location}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        let client = create_provider_http_client(&serde_json::json!({
            "proxyMode": "none"
        }));
        let response = tokio::time::timeout(
            Duration::from_secs(2),
            client
                .post(format!("http://{address}/provider"))
                .header("x-api-key", "secret-key")
                .send(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::TEMPORARY_REDIRECT);
        target.set_nonblocking(true).unwrap();
        assert_eq!(target.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        server.join().unwrap();
    }

    #[test]
    fn test_get_proxy_explicit() {
        assert_eq!(get_proxy(Some("http://proxy:8080".into())), Some("http://proxy:8080".into()));
    }

    #[test]
    fn test_get_proxy_explicit_empty() {
        let result = get_proxy(Some("".into()));
        let _: Option<String> = result;
    }

    #[test]
    fn test_get_proxy_none() {
        let result = get_proxy(None);
        let _: Option<String> = result;
    }

    #[test]
    fn test_create_http_client_default_mode() {
        let client = create_http_client("system", None, None, None);
        let _ = client;
    }

    #[test]
    fn test_create_http_client_no_proxy_mode() {
        let client = create_http_client("none", None, None, None);
        let _ = client;
    }

    #[test]
    fn test_create_http_client_manual_proxy() {
        let client =
            create_http_client("manual", Some("http://proxy:8080".into()), Some(true), None);
        let _ = client;
    }

    #[test]
    fn test_create_http_client_with_timeout() {
        let client = create_http_client("system", None, None, Some(Duration::from_secs(30)));
        let _ = client;
    }

    #[test]
    fn provider_client_supports_socks5_and_fails_closed_on_invalid_manual_proxy() {
        let ok = try_create_provider_http_client(&serde_json::json!({
            "proxyMode": "manual",
            "httpProxy": "socks5h://127.0.0.1:1080",
            "proxyUsername": "corp",
            "proxyPassword": "secret-password",
            "skipTlsVerify": true
        }));
        assert!(ok.is_ok());

        let missing = try_create_provider_http_client(&serde_json::json!({
            "proxyMode": "manual",
            "httpProxy": ""
        }));
        assert!(missing.is_err());

        let bad_scheme = try_create_provider_http_client(&serde_json::json!({
            "proxyMode": "manual",
            "httpProxy": "ftp://user:supersecret@proxy.corp:21"
        }));
        let err = bad_scheme.unwrap_err();
        assert!(err.contains("Unsupported proxy URL"));
    }

    #[test]
    fn sanitize_url_credentials_redacts_embedded_userinfo() {
        let raw = "connect error via socks5h://alice:s3cr3t@proxy.corp:1080/path";
        let clean = sanitize_url_credentials(raw);
        assert_eq!(clean, "connect error via socks5h://[REDACTED]@proxy.corp:1080/path");
        assert!(!clean.contains("s3cr3t"));
    }
}

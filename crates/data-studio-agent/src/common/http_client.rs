use serde_json::Value;
use std::{env, time::Duration};

fn get_proxy(http_proxy: Option<String>) -> Option<String> {
    if let Some(proxy) = http_proxy {
        if !proxy.is_empty() {
            return Some(proxy);
        }
    }
    env::var("HTTPS_PROXY")
        .ok()
        .or_else(|| env::var("https_proxy").ok())
        .or_else(|| env::var("HTTP_PROXY").ok())
        .or_else(|| env::var("http_proxy").ok())
        .or_else(|| env::var("all_proxy").ok().filter(|p| p.starts_with("http://")))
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
    build_http_client(proxy_mode, proxy_url, ssl, request_timeout, RedirectMode::Default)
}

pub(crate) fn create_provider_http_client(settings: &Value) -> reqwest::Client {
    create_provider_http_client_with_timeout(settings, None)
}

pub(crate) fn create_provider_http_client_with_timeout(
    settings: &Value,
    request_timeout: Option<Duration>,
) -> reqwest::Client {
    let proxy_mode = settings.get("proxyMode").and_then(Value::as_str).unwrap_or("system");
    let proxy_url = settings.get("httpProxy").and_then(Value::as_str).map(str::to_owned);
    let follow_redirects =
        settings.get("followProviderRedirects").and_then(Value::as_bool).unwrap_or(true);
    let redirect_mode =
        if follow_redirects { RedirectMode::SameOrigin } else { RedirectMode::None };
    build_http_client(proxy_mode, proxy_url, None, request_timeout, redirect_mode)
}

fn build_http_client(
    proxy_mode: &str,
    proxy_url: Option<String>,
    ssl: Option<bool>,
    request_timeout: Option<Duration>,
    redirect_mode: RedirectMode,
) -> reqwest::Client {
    let mut builder = reqwest::ClientBuilder::new()
        .danger_accept_invalid_certs(!ssl.unwrap_or(true))
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .no_proxy();

    if let Some(duration) = request_timeout {
        builder = builder.timeout(duration);
    }

    match proxy_mode {
        "manual" => {
            if let Some(proxy_url) = get_proxy(proxy_url) {
                match reqwest::Proxy::all(&proxy_url) {
                    Ok(proxy) => {
                        builder = builder.proxy(proxy);
                    },
                    Err(e) => {
                        eprintln!("[agent-lib] Failed to configure proxy '{}': {}", proxy_url, e);
                    },
                };
            }
        },
        "none" => {},
        _ => {
            builder = reqwest::ClientBuilder::new()
                .danger_accept_invalid_certs(!ssl.unwrap_or(true))
                .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS));
            if let Some(duration) = request_timeout {
                builder = builder.timeout(duration);
            }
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
    builder.build().expect("Failed to build HTTP client")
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
}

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

pub fn create_http_client(
    proxy_mode: &str,
    proxy_url: Option<String>,
    ssl: Option<bool>,
    request_timeout: Option<Duration>,
) -> reqwest::Client {
    build_http_client(proxy_mode, proxy_url, ssl, request_timeout, true)
}

pub(crate) fn create_provider_http_client(settings: &Value) -> reqwest::Client {
    let proxy_mode = settings.get("proxyMode").and_then(Value::as_str).unwrap_or("system");
    let proxy_url = settings.get("httpProxy").and_then(Value::as_str).map(str::to_owned);
    let follow_redirects =
        settings.get("followProviderRedirects").and_then(Value::as_bool).unwrap_or(true);
    build_http_client(proxy_mode, proxy_url, None, None, follow_redirects)
}

fn build_http_client(
    proxy_mode: &str,
    proxy_url: Option<String>,
    ssl: Option<bool>,
    request_timeout: Option<Duration>,
    follow_redirects: bool,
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

    if !follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    builder.build().expect("Failed to build HTTP client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn provider_client_can_refuse_redirects() {
        use std::io::{BufRead, BufReader, Write};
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
            write!(stream, "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{location}/target\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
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

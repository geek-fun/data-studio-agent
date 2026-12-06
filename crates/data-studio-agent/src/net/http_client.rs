//! Outbound HTTP CONNECT handshake.
use std::time::Duration;

use base64::Engine;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpStream;
use zeroize::Zeroizing;

use super::{
    dial::{authority, read_head, unbracket, PrefixedStream},
    DuplexStream,
};

/// Establishes a TCP stream through an HTTP CONNECT proxy.
pub async fn connect_via_http_proxy(
    proxy_url: &str,
    target_host: &str,
    target_port: u16,
    timeout: Duration,
) -> Result<Box<dyn DuplexStream>, String> {
    connect_via_http_proxy_with_auth(proxy_url, None, target_host, target_port, timeout).await
}

/// Establishes a TCP stream through an HTTP CONNECT proxy, optionally using a
/// precomputed `Proxy-Authorization` header value (for system proxies where
/// `hyper-util` strips credentials from the URI).
pub(crate) async fn connect_via_http_proxy_with_auth(
    proxy_url: &str,
    precomputed_auth: Option<&str>,
    target_host: &str,
    target_port: u16,
    timeout: Duration,
) -> Result<Box<dyn DuplexStream>, String> {
    let parsed = url::Url::parse(proxy_url).map_err(|e| format!("Invalid proxy URL: {}", e))?;
    if parsed.scheme() != "http" {
        return Err(format!("Only http:// proxy URLs are supported, got '{}'", parsed.scheme()));
    }
    let proxy_host = unbracket(parsed.host_str().ok_or("Proxy URL missing host")?);
    let proxy_port = parsed.port_or_known_default().unwrap_or(80);

    let mut stream = tokio::time::timeout(timeout, TcpStream::connect((proxy_host, proxy_port)))
        .await
        .map_err(|_| format!("HTTP proxy connect timed out ({}s)", timeout.as_secs()))?
        .map_err(|e| {
            format!("Failed to connect to HTTP proxy {}:{}: {}", proxy_host, proxy_port, e)
        })?;
    let _ = stream.set_nodelay(true);

    let authority = authority(target_host, target_port)?;
    let mut request =
        Zeroizing::new(format!("CONNECT {} HTTP/1.1\r\nHost: {}\r\n", authority, authority));
    // url::Url keeps credentials percent-encoded; proxies expect the raw
    // form in Proxy-Authorization, so decode before base64. Both username-only
    // ("user:") and password-only (":token") forms are forwarded.
    let user = parsed.username();
    if !user.is_empty() || parsed.password().is_some() {
        let user = Zeroizing::new(
            percent_encoding::percent_decode_str(user).decode_utf8_lossy().into_owned(),
        );
        let pass = Zeroizing::new(
            parsed
                .password()
                .map(|p| percent_encoding::percent_decode_str(p).decode_utf8_lossy().into_owned())
                .unwrap_or_default(),
        );
        let raw = Zeroizing::new(format!("{}:{}", user.as_str(), pass.as_str()));
        let creds =
            Zeroizing::new(base64::engine::general_purpose::STANDARD.encode(raw.as_bytes()));
        request.push_str("Proxy-Authorization: Basic ");
        request.push_str(creds.as_str());
        request.push_str("\r\n");
    } else if let Some(header_value) = precomputed_auth {
        request.push_str("Proxy-Authorization: ");
        request.push_str(header_value);
        request.push_str("\r\n");
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|e| format!("Failed to send CONNECT request: {}", e))?;

    let (mut buf, consumed) = tokio::time::timeout(timeout, read_head(&mut stream))
        .await
        .map_err(|_| "HTTP proxy response timed out")??;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut response = httparse::Response::new(&mut headers);
    response.parse(&buf[..consumed]).map_err(|error| error.to_string())?;
    let status = response.code.ok_or("Missing HTTP proxy status")?;
    if !(200..300).contains(&status) {
        return Err(format!("HTTP proxy CONNECT failed: {status}"));
    }

    let remainder = buf.split_off(consumed);
    // The SSH server may send its banner in the same segment as the proxy's
    // 200 response — keep those bytes readable by the SSH transport.
    if remainder.is_empty() {
        Ok(Box::new(stream))
    } else {
        Ok(Box::new(PrefixedStream { prefix: remainder, inner: stream }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// Fake HTTP proxy: asserts the CONNECT target, replies 200, then echoes.
    async fn fake_proxy(
        expect_auth: bool,
        status: &'static str,
    ) -> (u16, tokio::sync::oneshot::Receiver<bool>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let has_auth = req.contains("Proxy-Authorization: Basic ");
            let _ = tx.send(has_auth);
            if expect_auth && !has_auth {
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
                    )
                    .await;
                return;
            }
            if !req.starts_with("CONNECT target.corp:22 HTTP/1.1") {
                let _ =
                    sock.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
                return;
            }
            let _ = sock.write_all(status.as_bytes()).await;
            // echo loop
            let mut echo = vec![0u8; 64];
            loop {
                match sock.read(&mut echo).await {
                    Ok(0) | Err(_) => break,
                    Ok(k) => {
                        if sock.write_all(&echo[..k]).await.is_err() {
                            break;
                        }
                    },
                }
            }
        });
        (port, rx)
    }

    #[tokio::test]
    async fn connect_via_http_proxy_sends_proxy_auth_basic() {
        let (port, rx) = fake_proxy(true, "HTTP/1.1 200 Connection established\r\n\r\n").await;
        let result = connect_via_http_proxy(
            &format!("http://user:secret@127.0.0.1:{}", port),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await;
        assert!(result.is_ok(), "auth must be accepted: {:?}", result.err());
        assert!(rx.await.unwrap(), "Proxy-Authorization header must be sent");
    }

    #[tokio::test]
    async fn connect_via_http_proxy_decodes_percent_encoded_credentials() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = tx.send(req);
            let _ = sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
        });
        // url::Url percent-encodes reserved chars; the wire header must carry
        // the decoded form (user%40corp:p%40ss → user@corp:p@ss).
        let result = connect_via_http_proxy(
            &format!("http://user%40corp:p%40ss@127.0.0.1:{}", port),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await;
        assert!(result.is_ok(), "auth must be accepted: {:?}", result.err());
        let req = rx.await.unwrap();
        let header = req
            .lines()
            .find(|l| l.starts_with("Proxy-Authorization: Basic "))
            .expect("Proxy-Authorization header must be sent");
        let creds = header.trim_start_matches("Proxy-Authorization: Basic ").trim();
        use base64::Engine;
        let decoded =
            base64::engine::general_purpose::STANDARD.decode(creds).expect("valid base64");
        assert_eq!(decoded, b"user@corp:p@ss", "credentials must be decoded");
    }

    #[tokio::test]
    async fn connect_via_http_proxy_username_only_still_sends_auth() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            let _ = tx.send(String::from_utf8_lossy(&buf[..n]).to_string());
            let _ = sock.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
        });
        let result = connect_via_http_proxy(
            &format!("http://user@127.0.0.1:{}", port),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await;
        assert!(result.is_ok(), "username-only auth must be accepted: {:?}", result.err());
        let req = rx.await.unwrap();
        let header = req
            .lines()
            .find(|l| l.starts_with("Proxy-Authorization: Basic "))
            .expect("Proxy-Authorization header must be sent for username-only");
        let creds = header.trim_start_matches("Proxy-Authorization: Basic ").trim();
        use base64::Engine;
        let decoded =
            base64::engine::general_purpose::STANDARD.decode(creds).expect("valid base64");
        assert_eq!(decoded, b"user:", "username with empty password");
    }

    #[tokio::test]
    async fn connect_via_http_proxy_rejects_non_200() {
        let (port, _rx) = fake_proxy(
            false,
            "HTTP/1.1 407 Proxy Authentication Required\r\nContent-Length: 0\r\n\r\n",
        )
        .await;
        let result = connect_via_http_proxy(
            &format!("http://127.0.0.1:{}", port),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await;
        match result {
            Err(e) => assert!(e.contains("407"), "expected 407, got: {}", e),
            Ok(_) => panic!("non-200 must fail"),
        }
    }

    #[tokio::test]
    async fn connect_via_http_proxy_keeps_bytes_after_connect_response() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 4096];
            let n = sock.read(&mut buf).await.unwrap();
            // 200 response AND SSH banner in the same write (single segment).
            let _ = sock
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\nSSH-2.0-OpenSSH_9.0\r\n")
                .await;
            let _ = n;
            // echo whatever the client sends afterwards
            let mut echo = vec![0u8; 64];
            loop {
                match sock.read(&mut echo).await {
                    Ok(0) | Err(_) => break,
                    Ok(k) => {
                        if sock.write_all(&echo[..k]).await.is_err() {
                            break;
                        }
                    },
                }
            }
        });

        let mut stream = connect_via_http_proxy(
            &format!("http://127.0.0.1:{}", port),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await
        .expect("CONNECT succeeds with banner bytes");

        // The banner must be readable from the returned stream.
        let mut banner = [0u8; 21]; // "SSH-2.0-OpenSSH_9.0" + CRLF
        stream.read_exact(&mut banner).await.unwrap();
        assert_eq!(&banner[..21], b"SSH-2.0-OpenSSH_9.0\r\n", "banner bytes preserved");
    }

    #[tokio::test]
    async fn connect_via_http_proxy_password_only_and_precomputed_auth() {
        let (port, rx) = fake_proxy(true, "HTTP/1.1 200 Connection established\r\n\r\n").await;
        connect_via_http_proxy(
            &format!("http://:token123@127.0.0.1:{}", port),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await
        .expect("password-only auth must succeed");
        assert!(rx.await.unwrap(), "Proxy-Authorization must be sent for password-only URL");

        let (port, rx) = fake_proxy(true, "HTTP/1.1 200 Connection established\r\n\r\n").await;
        connect_via_http_proxy_with_auth(
            &format!("http://127.0.0.1:{}", port),
            Some("Basic dXNlcjpzZWNyZXQ="),
            "target.corp",
            22,
            Duration::from_secs(5),
        )
        .await
        .expect("precomputed auth must succeed");
        assert!(rx.await.unwrap(), "precomputed Proxy-Authorization must be sent");
    }
}

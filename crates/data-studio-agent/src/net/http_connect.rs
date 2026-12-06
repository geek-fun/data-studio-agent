//! Inbound HTTP CONNECT handling.
use std::time::Duration;

use super::dial::{read_head, unbracket, OutboundFn, PrefixedStream};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::time::timeout;

async fn write_bad_request<S: AsyncWrite + Unpin>(socket: &mut S) {
    let _ = socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n").await;
}

/// Handles a single accepted connection using the HTTP CONNECT protocol.
/// Exposed for the dual-protocol tunnel (first-byte dispatch).
pub async fn handle_http_connect_conn<S>(
    socket: S,
    outbound: &OutboundFn,
    handshake_timeout: Duration,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut socket = socket;
    let (mut buf, header_end) = timeout(handshake_timeout, read_head(&mut socket))
        .await
        .map_err(|_| "HTTP CONNECT handshake timed out".to_string())??;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    if let Err(error) = request.parse(&buf[..header_end]) {
        write_bad_request(&mut socket).await;
        return Err(error.to_string());
    }
    if request.method != Some("CONNECT") {
        let _ =
            socket.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await;
        return Err("Non-CONNECT method".into());
    }
    let Some(raw_authority) = request.path else {
        write_bad_request(&mut socket).await;
        return Err("Missing CONNECT authority".into());
    };
    let Ok(authority) = raw_authority.parse::<http::uri::Authority>() else {
        write_bad_request(&mut socket).await;
        return Err("Invalid CONNECT authority".into());
    };
    if authority.as_str().contains('@') || authority.host().is_empty() {
        write_bad_request(&mut socket).await;
        return Err("Invalid CONNECT authority".into());
    }
    let Some(port) = authority.port_u16().filter(|p| *p != 0) else {
        write_bad_request(&mut socket).await;
        return Err("Invalid CONNECT port".into());
    };
    let host = unbracket(authority.host());
    let mut outbound_stream = match outbound(host, port).await {
        Ok(stream) => stream,
        Err(e) => {
            let _ =
                socket.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            return Err(e);
        },
    };
    if socket.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.is_err() {
        return Err("CONNECT reply failed".to_string());
    }
    let mut socket = PrefixedStream { prefix: buf.split_off(header_end), inner: socket };
    tokio::io::copy_bidirectional(&mut socket, &mut outbound_stream)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn rejects_userinfo_with_400_and_times_out_stalled_client() {
        let outbound: OutboundFn =
            Arc::new(|_, _| Box::pin(async { Err("should not dial".to_string()) }));

        let (mut client, server) = tokio::io::duplex(256);
        client.write_all(b"CONNECT user:pass@example.com:443 HTTP/1.1\r\n\r\n").await.unwrap();
        let err =
            handle_http_connect_conn(server, &outbound, Duration::from_secs(2)).await.unwrap_err();
        assert!(err.contains("Invalid CONNECT authority"));
        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp[..n]).starts_with("HTTP/1.1 400"));

        let (_stalled_client, server) = tokio::io::duplex(64);
        let err = handle_http_connect_conn(server, &outbound, Duration::from_millis(40))
            .await
            .unwrap_err();
        assert!(err.contains("timed out"));
    }
}

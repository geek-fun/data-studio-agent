//! Inbound HTTP CONNECT handling.
use super::dial::{read_head, unbracket, OutboundFn, PrefixedStream};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

/// Handles a single accepted connection using the HTTP CONNECT protocol.
/// Exposed for the dual-protocol tunnel (first-byte dispatch).
pub async fn handle_http_connect_conn<S>(socket: S, outbound: &OutboundFn) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut socket = socket;
    let (mut buf, header_end) = read_head(&mut socket).await?;
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut request = httparse::Request::new(&mut headers);
    request.parse(&buf[..header_end]).map_err(|error| error.to_string())?;
    if request.method != Some("CONNECT") {
        let _ =
            socket.write_all(b"HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\n\r\n").await;
        return Err("Non-CONNECT method".into());
    }
    let authority = request.path.ok_or("Missing CONNECT authority")?;
    let authority: http::uri::Authority =
        authority.parse().map_err(|_| "Invalid CONNECT authority")?;
    let port = authority.port_u16().filter(|p| *p != 0).ok_or("Invalid CONNECT port")?;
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

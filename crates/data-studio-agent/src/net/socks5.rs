//! Local SOCKS5 proxy server bridged into an SSH tunnel (ssh -D equivalent).
//!
//! Drivers keep the real hostname (TLS SNI / certificate validation stay
//! correct) while TCP goes through this proxy into the SSH channel.

use std::net::SocketAddr;
use std::time::Duration;

use fast_socks5::server::Socks5ServerProtocol;
use fast_socks5::util::target_addr::TargetAddr;
use fast_socks5::{ReplyError, Socks5Command};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::timeout;

use super::dial::OutboundFn;

/// Handles a single accepted connection using the SOCKS5 protocol.
/// Exposed for the dual-protocol tunnel (first-byte dispatch).
pub async fn handle_socks5_conn<S>(
    socket: S,
    outbound: &OutboundFn,
    handshake_timeout: Duration,
) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (proto, cmd, target) = timeout(handshake_timeout, async {
        let proto =
            Socks5ServerProtocol::accept_no_auth(socket).await.map_err(|e| e.to_string())?;
        proto.read_command().await.map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "SOCKS5 handshake timed out".to_string())??;
    if !matches!(cmd, Socks5Command::TCPConnect) {
        let _ = proto.reply_error(&ReplyError::CommandNotSupported).await;
        return Err("Unsupported SOCKS5 command".to_string());
    }
    let (host, port) = match target {
        TargetAddr::Domain(h, p) => (h, p),
        TargetAddr::Ip(addr) => (addr.ip().to_string(), addr.port()),
    };
    let mut outbound_stream = match outbound(&host, port).await {
        Ok(stream) => stream,
        Err(e) => {
            // Reply before closing so clients see a failure, not a bare
            // TCP drop (mirrors the HTTP CONNECT path's 502 response).
            let _ = proto.reply_error(&ReplyError::ConnectionRefused).await;
            return Err(e);
        },
    };
    let bind_addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let mut client_stream = proto.reply_success(bind_addr).await.map_err(|e| e.to_string())?;
    tokio::io::copy_bidirectional(&mut client_stream, &mut outbound_stream)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::{
        dial::{Dialer, Direct},
        forward::{start_dynamic, DynamicProtocol, RunningTunnel},
        DuplexStream, NetError,
    };
    use async_trait::async_trait;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    struct FnDialer(OutboundFn);

    #[async_trait]
    impl Dialer for FnDialer {
        async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
            (self.0)(host, port).await.map_err(NetError::Connect)
        }
    }

    async fn echo_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = match listener.accept().await {
                    Ok(pair) => pair,
                    Err(_) => return,
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 1024];
                    loop {
                        match sock.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if sock.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            },
                        }
                    }
                });
            }
        });
        port
    }

    async fn spawn_socks5(dialer: Arc<dyn Dialer>) -> RunningTunnel {
        start_dynamic(dialer, ([127, 0, 0, 1], 0).into(), DynamicProtocol::Socks5).await.unwrap()
    }

    #[tokio::test]
    async fn socks5_connect_forwards_to_injected_outbound() {
        let echo_port = echo_server().await;
        let tunnel = spawn_socks5(Arc::new(Direct)).await;

        let mut client = fast_socks5::client::Socks5Stream::connect(
            tunnel.listen,
            "127.0.0.1".to_string(),
            echo_port,
            fast_socks5::client::Config::default(),
        )
        .await
        .expect("SOCKS5 handshake");

        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        client.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping", "echo round-trip through SOCKS5");
    }

    #[tokio::test]
    async fn socks5_rejects_udp_associate() {
        let tunnel = spawn_socks5(Arc::new(Direct)).await;
        let mut tcp = TcpStream::connect(tunnel.listen).await.unwrap();
        // no-auth greeting, then UDP ASSOCIATE (cmd=3)
        tcp.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut reply = [0u8; 2];
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
        tcp.write_all(&[0x05, 0x03, 0x00, 0x01, 127, 0, 0, 1, 0, 0]).await.unwrap();
        let mut status = [0u8; 2];
        tcp.read_exact(&mut status).await.unwrap();
        assert_eq!(status[1], 0x07, "UDP ASSOCIATE must reply Command not supported");
    }

    #[tokio::test]
    async fn socks5_rejects_tcp_bind() {
        let tunnel = spawn_socks5(Arc::new(Direct)).await;
        let mut tcp = TcpStream::connect(tunnel.listen).await.unwrap();
        tcp.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut reply = [0u8; 2];
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
        tcp.write_all(&[0x05, 0x02, 0x00, 0x01, 127, 0, 0, 1, 0, 0]).await.unwrap();
        let mut status = [0u8; 2];
        tcp.read_exact(&mut status).await.unwrap();
        assert_eq!(status[1], 0x07, "BIND must reply Command not supported");
    }

    #[tokio::test]
    async fn socks5_outbound_failure_replies_connection_refused() {
        let failing: OutboundFn =
            Arc::new(|_h: &str, _p: u16| Box::pin(async { Err("no route".to_string()) }));
        let tunnel = spawn_socks5(Arc::new(FnDialer(failing))).await;
        let mut tcp = TcpStream::connect(tunnel.listen).await.unwrap();
        tcp.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut reply = [0u8; 2];
        tcp.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [0x05, 0x00]);
        let domain = b"db.internal.corp";
        tcp.write_all(&[0x05, 0x01, 0x00, 0x03, domain.len() as u8]).await.unwrap();
        tcp.write_all(domain).await.unwrap();
        tcp.write_all(&[0x69, 0x41]).await.unwrap();
        let mut status = [0u8; 2];
        tcp.read_exact(&mut status).await.unwrap();
        assert_eq!(
            status[1], 0x05,
            "outbound failure must reply Connection refused, got {:?}",
            status
        );
    }

    #[tokio::test]
    async fn dual_proxy_server_serves_both_protocols_on_one_port() {
        let echo_port = echo_server().await;
        let outbound: OutboundFn = Arc::new(move |_h: &str, _p: u16| {
            let target = ("127.0.0.1", echo_port);
            Box::pin(async move {
                let stream = TcpStream::connect(target).await.map_err(|e| e.to_string())?;
                Ok(Box::new(stream) as Box<dyn DuplexStream>)
            })
        });
        // Exercise the production socket.peek dispatch path in forward::start_dynamic.
        let tunnel = start_dynamic(
            Arc::new(FnDialer(outbound)),
            ([127, 0, 0, 1], 0).into(),
            DynamicProtocol::Both,
        )
        .await
        .unwrap();

        let mut socks = fast_socks5::client::Socks5Stream::connect(
            tunnel.listen,
            "127.0.0.1".to_string(),
            echo_port,
            fast_socks5::client::Config::default(),
        )
        .await
        .expect("SOCKS5 handshake on dual port");
        socks.write_all(b"s5").await.unwrap();
        let mut r5 = [0u8; 2];
        socks.read_exact(&mut r5).await.unwrap();
        assert_eq!(&r5, b"s5", "SOCKS5 round-trip on dual port");

        let mut c = TcpStream::connect(tunnel.listen).await.unwrap();
        c.write_all(b"CONNECT t:1 HTTP/1.1\r\nHost: t:1\r\n\r\n").await.unwrap();
        let mut resp = [0u8; 64];
        let n = c.read(&mut resp).await.unwrap();
        assert!(
            String::from_utf8_lossy(&resp[..n]).contains("200"),
            "CONNECT must succeed on dual port, got: {:?}",
            String::from_utf8_lossy(&resp[..n])
        );
        c.write_all(b"hc").await.unwrap();
        let mut r6 = [0u8; 2];
        c.read_exact(&mut r6).await.unwrap();
        assert_eq!(&r6, b"hc", "HTTP CONNECT round-trip on dual port");
    }

    #[tokio::test]
    async fn socks5_target_addr_domain_forwarded_verbatim() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let outbound: OutboundFn = {
            let seen = Arc::clone(&seen);
            Arc::new(move |host: &str, _port: u16| {
                let seen = Arc::clone(&seen);
                let host = host.to_string();
                Box::pin(async move {
                    seen.lock().unwrap().push(host);
                    Err("no real connection in this test".to_string())
                })
            })
        };
        let tunnel = spawn_socks5(Arc::new(FnDialer(outbound))).await;

        let mut tcp = TcpStream::connect(tunnel.listen).await.unwrap();
        tcp.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut reply = [0u8; 2];
        tcp.read_exact(&mut reply).await.unwrap();
        let domain = b"db.internal.corp";
        tcp.write_all(&[0x05, 0x01, 0x00, 0x03, domain.len() as u8]).await.unwrap();
        tcp.write_all(domain).await.unwrap();
        tcp.write_all(&[0x69, 0x41]).await.unwrap(); // 27017

        let mut status = [0u8; 2];
        tcp.read_exact(&mut status).await.unwrap();
        let received = seen.lock().unwrap();
        assert_eq!(
            received.as_slice(),
            &["db.internal.corp".to_string()],
            "domain passed through verbatim"
        );
    }

    #[tokio::test]
    async fn socks5_handshake_times_out_when_client_stalls() {
        let outbound: OutboundFn =
            Arc::new(|_, _| Box::pin(async { Err("should not dial".to_string()) }));
        let (_stalled_client, server) = tokio::io::duplex(64);
        let err =
            handle_socks5_conn(server, &outbound, Duration::from_millis(40)).await.unwrap_err();
        assert!(err.contains("timed out"));
    }
}

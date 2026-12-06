/// A stream that replays buffered prefix bytes before forwarding to the
/// underlying connection (used to preserve bytes read past the CONNECT
/// response header).
pub struct PrefixedStream<S> {
    pub prefix: Vec<u8>,
    pub inner: S,
}

impl<S: AsyncRead + Unpin> AsyncRead for PrefixedStream<S> {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        if !self.prefix.is_empty() && buf.remaining() > 0 {
            let n = std::cmp::min(buf.remaining(), self.prefix.len());
            buf.put_slice(&self.prefix[..n]);
            self.prefix.drain(..n);
            return std::task::Poll::Ready(Ok(()));
        }
        std::pin::Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for PrefixedStream<S> {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

use async_trait::async_trait;
use fast_socks5::client::{Config, Socks5Stream};
use russh::client::{Handle, Handler, Msg};
use std::{
    future::Future,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    net::TcpStream,
    time::timeout,
};

use super::{
    http_client::{connect_via_http_proxy, connect_via_http_proxy_with_auth},
    DuplexStream, NetError,
};

pub(crate) type OutboundFn = Arc<
    dyn Fn(&str, u16) -> Pin<Box<dyn Future<Output = Result<Box<dyn DuplexStream>, String>> + Send>>
        + Send
        + Sync,
>;

#[async_trait]
pub trait Dialer: Send + Sync {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError>;
}

pub struct Direct;

#[async_trait]
impl Dialer for Direct {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
        let socket = TcpStream::connect((unbracket(host), port))
            .await
            .map_err(|e| NetError::Connect(e.to_string()))?;
        socket.set_nodelay(true).map_err(|e| NetError::Connect(e.to_string()))?;
        Ok(Box::new(socket))
    }
}

pub struct HttpConnectClient {
    pub url: String,
    pub timeout: Duration,
}

#[async_trait]
impl Dialer for HttpConnectClient {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
        timeout(self.timeout, connect_via_http_proxy(&self.url, host, port, self.timeout))
            .await
            .map_err(|_| NetError::Connect("HTTP CONNECT negotiation timed out".into()))?
            .map_err(NetError::Connect)
    }
}

pub(crate) struct AuthorizedHttpConnectClient {
    pub url: String,
    pub basic_auth: Option<zeroize::Zeroizing<String>>,
    pub timeout: Duration,
}

#[async_trait]
impl Dialer for AuthorizedHttpConnectClient {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
        timeout(
            self.timeout,
            connect_via_http_proxy_with_auth(
                &self.url,
                self.basic_auth.as_deref().map(String::as_str),
                host,
                port,
                self.timeout,
            ),
        )
        .await
        .map_err(|_| NetError::Connect("HTTP CONNECT negotiation timed out".into()))?
        .map_err(NetError::Connect)
    }
}

pub struct Socks5Client {
    pub proxy_host: String,
    pub proxy_port: u16,
    pub credentials: Option<(String, zeroize::Zeroizing<String>)>,
    pub timeout: Duration,
}

#[async_trait]
impl Dialer for Socks5Client {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
        let proxy = (unbracket(&self.proxy_host), self.proxy_port);
        let host = unbracket(host).to_owned();
        let socket = timeout(self.timeout, async {
            match &self.credentials {
                Some((username, password)) => {
                    Socks5Stream::connect_with_password(
                        proxy,
                        host,
                        port,
                        username.clone(),
                        password.to_string(),
                        Config::default(),
                    )
                    .await
                },
                None => Socks5Stream::connect(proxy, host, port, Config::default()).await,
            }
        })
        .await
        .map_err(|_| NetError::Connect("SOCKS5 negotiation timed out".into()))?
        .map_err(|e| NetError::Connect(e.to_string()))?;
        Ok(Box::new(socket))
    }
}

pub struct SshDialer<H: Handler>(pub Arc<Handle<H>>);

#[async_trait]
impl<H: Handler + Sync + 'static> Dialer for SshDialer<H> {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
        let channel =
            timeout(Duration::from_secs(10), direct_channel(&self.0, host, port, local_origin()))
                .await
                .map_err(|_| NetError::Connect("SSH channel open timed out".into()))?
                .map_err(|e| NetError::Connect(e.to_string()))?;
        Ok(Box::new(channel.into_stream()))
    }
}

pub async fn direct_channel<H: Handler>(
    ssh: &Handle<H>,
    host: &str,
    port: u16,
    origin: SocketAddr,
) -> Result<russh::Channel<Msg>, russh::Error> {
    ssh.channel_open_direct_tcpip(
        unbracket(host),
        u32::from(port),
        origin.ip().to_string(),
        u32::from(origin.port()),
    )
    .await
}

pub fn local_origin() -> SocketAddr {
    ([127, 0, 0, 1], 0).into()
}

pub(crate) fn unbracket(host: &str) -> &str {
    host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
}

pub(crate) fn authority(host: &str, port: u16) -> Result<String, String> {
    let host = unbracket(host);
    let authority = match host.parse::<IpAddr>() {
        Ok(IpAddr::V6(ip)) => format!("[{ip}]:{port}"),
        _ => format!("{host}:{port}"),
    };
    let parsed: http::uri::Authority = authority.parse().map_err(|_| "Invalid host or port")?;
    if parsed.host().is_empty() || parsed.port_u16() != Some(port) || parsed.as_str().contains('@')
    {
        return Err("Invalid host or port".into());
    }
    Ok(authority)
}

pub(crate) async fn read_head<S: AsyncRead + Unpin>(
    stream: &mut S,
) -> Result<(Vec<u8>, usize), String> {
    let mut buffer = vec![0; 8192];
    let mut read = 0;
    while read < buffer.len() {
        let previous = read;
        let count = stream.read(&mut buffer[read..]).await.map_err(|e| e.to_string())?;
        if count == 0 {
            return Err("HTTP proxy closed during headers".into());
        }
        read += count;
        let start = previous.saturating_sub(3);
        if let Some(index) = buffer[start..read].windows(4).position(|w| w == b"\r\n\r\n") {
            buffer.truncate(read);
            return Ok((buffer, start + index + 4));
        }
    }
    Err("HTTP proxy headers exceed 8192 bytes".into())
}

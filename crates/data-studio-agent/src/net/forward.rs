//! Local, dynamic, and remote SSH forwarding.

use std::{
    collections::{hash_map::Entry, HashMap},
    io,
    net::{IpAddr, SocketAddr},
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    task::{Context, Poll},
    time::Duration,
};

use russh::{
    client::{Handle, Msg},
    Channel, ChannelStream,
};
use serde::{Deserialize, Serialize};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    task::{JoinHandle, JoinSet},
    time::{sleep, timeout},
};

use super::{
    dial::{Dialer, OutboundFn},
    http_connect::handle_http_connect_conn,
    route::HostPort,
    socks5::handle_socks5_conn,
    ssh::SshHandler,
    DuplexStream, NetError,
};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const ACCEPT_BACKOFF: Duration = Duration::from_millis(50);

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Traffic {
    pub bytes: u64,
    pub error: Option<String>,
}

#[derive(Default)]
struct TrafficState {
    bytes: AtomicU64,
    error: Mutex<Option<String>>,
}

impl TrafficState {
    fn snapshot(&self) -> Traffic {
        Traffic {
            bytes: self.bytes.load(Ordering::Relaxed),
            error: self.error.lock().unwrap().clone(),
        }
    }
}

type Counters = Arc<TrafficState>;

struct Metered(Box<dyn DuplexStream>, Counters);

impl AsyncRead for Metered {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut *self.0).poll_read(cx, buffer);
        let delta = (buffer.filled().len() - before) as u64;
        if delta > 0 {
            self.1.bytes.fetch_add(delta, Ordering::Relaxed);
        }
        result
    }
}

impl AsyncWrite for Metered {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut *self.0).poll_write(cx, data);
        if let Poll::Ready(Ok(written)) = result {
            self.1.bytes.fetch_add(written as u64, Ordering::Relaxed);
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut *self.0).poll_shutdown(cx)
    }
}

type Incoming = mpsc::Sender<ChannelStream<Msg>>;

/// A connection's handler only accepts forwarded-tcpip channels for its own active listeners.
#[derive(Clone, Default)]
pub struct RemoteRoutes(Arc<Mutex<HashMap<SocketAddr, Incoming>>>);

impl RemoteRoutes {
    pub fn dispatch(&self, address: &str, port: u32, channel: Channel<Msg>) -> bool {
        let Ok(port) = u16::try_from(port) else {
            return false;
        };
        let Ok(ip) = address.parse() else {
            return false;
        };
        let routes = self.0.lock().unwrap();
        let Some(slot) =
            routes.get(&SocketAddr::new(ip, port)).and_then(|route| route.try_reserve().ok())
        else {
            return false;
        };
        slot.send(channel.into_stream());
        true
    }

    fn insert_vacant(&self, addr: SocketAddr, sender: Incoming) -> bool {
        let mut routes = self.0.lock().unwrap();
        match routes.entry(addr) {
            Entry::Vacant(slot) => {
                slot.insert(sender);
                true
            },
            Entry::Occupied(_) => false,
        }
    }

    fn remove_if_same(&self, addr: &SocketAddr, sender: &Incoming) {
        let mut routes = self.0.lock().unwrap();
        if routes.get(addr).is_some_and(|existing| existing.same_channel(sender)) {
            routes.remove(addr);
        }
    }
}

struct RouteReservation {
    routes: RemoteRoutes,
    addr: SocketAddr,
    sender: Incoming,
    armed: bool,
}

impl Drop for RouteReservation {
    fn drop(&mut self) {
        if self.armed {
            self.routes.remove_if_same(&self.addr, &self.sender);
        }
    }
}

async fn remote_loop(
    mut incoming: mpsc::Receiver<ChannelStream<Msg>>,
    target: HostPort,
    counters: Counters,
) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {}
            incoming = incoming.recv() => {
                let Some(mut stream) = incoming else { return };
                let (target, counters) = (target.clone(), counters.clone());
                clients.spawn(async move {
                    let result = match TcpStream::connect((super::dial::unbracket(&target.host), target.port)).await {
                        Ok(socket) => {
                            let mut socket = Metered(Box::new(socket), counters.clone());
                            tokio::io::copy_bidirectional(&mut stream, &mut socket).await
                                .map(|_| ()).map_err(|error| error.to_string())
                        }
                        Err(error) => Err(error.to_string()),
                    };
                    report(&counters, result);
                });
            }
        }
    }
}

fn report(counters: &Counters, result: Result<(), String>) {
    *counters.error.lock().unwrap() = result.err();
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "camelCase")]
pub enum DynamicProtocol {
    Socks5,
    HttpConnect,
    Both,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ForwardSpec {
    Local { listen: SocketAddr, target: HostPort },
    Remote { remote_listen: HostPort, local_target: HostPort },
    Dynamic { listen: SocketAddr, protocol: DynamicProtocol },
}

struct RemoteBinding {
    ssh: Arc<Handle<SshHandler>>,
    routes: RemoteRoutes,
    sender: Incoming,
}

pub struct RunningTunnel {
    pub listen: SocketAddr,
    counters: Counters,
    task: JoinHandle<()>,
    remote: Option<RemoteBinding>,
}

impl RunningTunnel {
    pub fn traffic(&self) -> Traffic {
        self.counters.snapshot()
    }

    pub fn is_running(&self) -> bool {
        !self.task.is_finished()
    }

    pub async fn stop(&mut self) -> Result<(), NetError> {
        if let Some(remote) = &self.remote {
            let result = timeout(
                REQUEST_TIMEOUT,
                remote.ssh.cancel_tcpip_forward(
                    self.listen.ip().to_string(),
                    u32::from(self.listen.port()),
                ),
            )
            .await;
            if !matches!(result, Ok(Ok(()))) && !remote.ssh.is_closed() {
                return Err(NetError::Forward("FORWARD_REMOTE_CANCEL_FAILED".into()));
            }
            remote.routes.remove_if_same(&self.listen, &remote.sender);
            self.remote = None;
        }
        self.task.abort();
        let _ = (&mut self.task).await;
        Ok(())
    }
}

impl Drop for RunningTunnel {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(remote) = self.remote.take() {
            remote.routes.remove_if_same(&self.listen, &remote.sender);
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let listen = self.listen;
                runtime.spawn(async move {
                    let _ = timeout(
                        REQUEST_TIMEOUT,
                        remote.ssh.cancel_tcpip_forward(
                            listen.ip().to_string(),
                            u32::from(listen.port()),
                        ),
                    )
                    .await;
                });
            }
        }
    }
}

/// Request a remote TCP listener on `ssh` and forward accepted channels to `target`.
///
/// If the server does not answer `tcpip-forward` within 10 seconds, `ssh` is disconnected
/// because the remote listening state is ambiguous.
pub async fn start_remote(
    ssh: Arc<Handle<SshHandler>>,
    routes: RemoteRoutes,
    listen: HostPort,
    target: HostPort,
) -> Result<RunningTunnel, NetError> {
    let ip: IpAddr = super::dial::unbracket(&listen.host)
        .parse()
        .map_err(|_| NetError::Forward("FORWARD_INVALID_LISTEN_ADDRESS".into()))?;
    let requested = u32::from(listen.port);
    let (send, receive) = mpsc::channel(32);
    // Pre-register fixed ports before requesting tcpip-forward so immediate
    // forwarded-tcpip opens are not rejected during the registration window.
    let mut reservation = if listen.port != 0 {
        let addr = SocketAddr::new(ip, listen.port);
        if !routes.insert_vacant(addr, send.clone()) {
            return Err(NetError::Forward(format!("FORWARD_PORT_IN_USE: {addr}")));
        }
        Some(RouteReservation { routes: routes.clone(), addr, sender: send.clone(), armed: true })
    } else {
        None
    };

    let allocated = match timeout(REQUEST_TIMEOUT, ssh.tcpip_forward(ip.to_string(), requested))
        .await
    {
        Ok(Ok(allocated)) => allocated,
        Ok(Err(error)) => return Err(NetError::Forward(format!("FORWARD_REMOTE_BIND: {error}"))),
        Err(_) => {
            // Dropping an unanswered request leaves the server-side bind ambiguous.
            let _ = timeout(
                REQUEST_TIMEOUT,
                ssh.disconnect(russh::Disconnect::ByApplication, "", "en"),
            )
            .await;
            return Err(NetError::Forward("FORWARD_REMOTE_TIMEOUT".into()));
        },
    };
    let actual = if requested == 0 { allocated } else { requested };
    let actual = u16::try_from(actual)
        .ok()
        .filter(|port| *port != 0)
        .ok_or_else(|| NetError::Forward("FORWARD_REMOTE_BIND".into()))?;
    let listen = SocketAddr::new(ip, actual);
    if let Some(reservation) = reservation.as_mut() {
        reservation.armed = false;
    } else if !routes.insert_vacant(listen, send.clone()) {
        let _ =
            timeout(REQUEST_TIMEOUT, ssh.cancel_tcpip_forward(ip.to_string(), u32::from(actual)))
                .await;
        return Err(NetError::Forward(format!("FORWARD_PORT_IN_USE: {listen}")));
    }
    let counters = Counters::default();
    let task = tokio::spawn(remote_loop(receive, target, counters.clone()));
    Ok(RunningTunnel {
        listen,
        counters,
        task,
        remote: Some(RemoteBinding { ssh, routes, sender: send }),
    })
}

#[derive(Clone)]
enum Inbound {
    Local(HostPort),
    Dynamic(DynamicProtocol),
}

pub async fn start_local(
    dialer: Arc<dyn Dialer>,
    listen: SocketAddr,
    target: HostPort,
) -> Result<RunningTunnel, NetError> {
    start_inbound(dialer, listen, Inbound::Local(target)).await
}

pub async fn start_dynamic(
    dialer: Arc<dyn Dialer>,
    listen: SocketAddr,
    protocol: DynamicProtocol,
) -> Result<RunningTunnel, NetError> {
    start_inbound(dialer, listen, Inbound::Dynamic(protocol)).await
}

async fn start_inbound(
    dialer: Arc<dyn Dialer>,
    listen: SocketAddr,
    inbound: Inbound,
) -> Result<RunningTunnel, NetError> {
    let listener = TcpListener::bind(listen).await.map_err(|error| {
        let message = if error.kind() == io::ErrorKind::AddrInUse {
            format!("FORWARD_PORT_IN_USE: {listen}")
        } else {
            format!("FORWARD_LOCAL_BIND: {error}")
        };
        NetError::Forward(message)
    })?;
    let listen = listener.local_addr().map_err(|e| NetError::Forward(e.to_string()))?;
    let counters = Counters::default();
    let task = tokio::spawn(local_loop(listener, dialer, inbound, counters.clone()));
    Ok(RunningTunnel { listen, counters, task, remote: None })
}

async fn local_loop(
    listener: TcpListener,
    dialer: Arc<dyn Dialer>,
    inbound: Inbound,
    counters: Counters,
) {
    let mut clients = JoinSet::new();
    loop {
        tokio::select! {
            _ = clients.join_next(), if !clients.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((socket, _)) => {
                    let dialer = Arc::clone(&dialer);
                    let inbound = inbound.clone();
                    let counters = counters.clone();
                    clients.spawn(async move {
                        let meter = counters.clone();
                        let outbound: OutboundFn = Arc::new(move |host, port| {
                            let (dialer, counters, host) = (Arc::clone(&dialer), meter.clone(), host.to_owned());
                            Box::pin(async move {
                                let stream = dialer.dial(&host, port).await.map_err(|e| e.to_string())?;
                                Ok(Box::new(Metered(stream, counters)) as Box<dyn DuplexStream>)
                            })
                        });
                        report(&counters, relay_inbound(socket, inbound, &outbound).await);
                    });
                }
                Err(error) => {
                    report(&counters, Err(error.to_string()));
                    if is_transient_accept_error(&error) {
                        sleep(ACCEPT_BACKOFF).await;
                        continue;
                    }
                    return;
                }
            },
        }
    }
}

fn is_transient_accept_error(error: &io::Error) -> bool {
    if matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::Interrupted
            | io::ErrorKind::WouldBlock
            | io::ErrorKind::TimedOut
            | io::ErrorKind::OutOfMemory
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(23 | 24)) {
        // ENFILE / EMFILE: back off instead of terminating the bound listener.
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(10024 | 10055)) {
        // WSAEMFILE / WSAENOBUFS
        return true;
    }
    false
}

async fn relay_inbound(
    mut socket: TcpStream,
    inbound: Inbound,
    outbound: &OutboundFn,
) -> Result<(), String> {
    let mut protocol = match inbound {
        Inbound::Local(target) => {
            let mut upstream = outbound(&target.host, target.port).await?;
            return tokio::io::copy_bidirectional(&mut socket, &mut upstream)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string());
        },
        Inbound::Dynamic(protocol) => protocol,
    };
    if protocol == DynamicProtocol::Both {
        let mut first = [0];
        let received = timeout(REQUEST_TIMEOUT, socket.peek(&mut first))
            .await
            .map_err(|_| "Proxy handshake timed out")?
            .map_err(|e| e.to_string())?;
        protocol = match (received, first[0]) {
            (0, _) => return Ok(()),
            (_, 0x05) => DynamicProtocol::Socks5,
            (_, b'C') => DynamicProtocol::HttpConnect,
            _ => return Err("Unsupported proxy protocol".into()),
        };
    }
    if protocol == DynamicProtocol::Socks5 {
        handle_socks5_conn(socket, outbound, REQUEST_TIMEOUT).await
    } else {
        handle_http_connect_conn(socket, outbound, REQUEST_TIMEOUT).await
    }
}

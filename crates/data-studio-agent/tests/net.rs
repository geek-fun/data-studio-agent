#![cfg(feature = "net")]

use data_studio_agent::net::{
    auth::{Credentials, StoredAuth},
    dial::{Dialer, HttpConnectClient, Socks5Client},
    forward::{DynamicProtocol, ForwardSpec},
    known_hosts::{HostKeyVerifier, KnownHosts},
    pool::TunnelPool,
    route::{AuthScope, Endpoint, HostPort, ProxyHop, Route},
    russh,
    ssh::SshChain,
};
use russh::{
    keys::{key::safe_rng, Algorithm, PrivateKey},
    server::{self, Auth, Server},
    Channel,
};
use std::{collections::HashMap, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

struct Fixture {
    password: &'static str,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
    forwards: HashMap<SocketAddr, JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for task in self.forwards.values() {
            task.abort();
        }
    }
}

impl Server for Fixture {
    type Handler = Self;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self {
        Self { password: self.password, attempts: self.attempts.clone(), forwards: HashMap::new() }
    }
}

impl server::Handler for Fixture {
    type Error = russh::Error;

    async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
        self.attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(if password == self.password { Auth::Accept } else { Auth::reject() })
    }

    async fn channel_open_direct_tcpip(
        &mut self,
        channel: Channel<server::Msg>,
        host: &str,
        port: u32,
        _: &str,
        _: u32,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Result<(), Self::Error> {
        let addr = SocketAddr::new(host.parse().unwrap(), port.try_into().unwrap());
        assert!(addr.ip().is_loopback());
        if let Ok(mut socket) = TcpStream::connect(addr).await {
            reply.accept().await;
            tokio::spawn(async move {
                let mut channel = channel.into_stream();
                let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel).await;
            });
        }
        Ok(())
    }

    async fn tcpip_forward(
        &mut self,
        address: &str,
        port: &mut u32,
        session: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        let Ok(listener) = TcpListener::bind((address, *port as u16)).await else {
            return Ok(false);
        };
        let addr = listener.local_addr().unwrap();
        *port = addr.port().into();
        let ssh = session.handle();
        self.forwards.insert(addr, tokio::spawn(async move {
            let mut clients = JoinSet::new();
            loop {
                tokio::select! {
                    _ = clients.join_next(), if !clients.is_empty() => {}
                    Ok((mut socket, peer)) = listener.accept() => {
                        let ssh = ssh.clone();
                        clients.spawn(async move {
                            let Ok(channel) = ssh.channel_open_forwarded_tcpip(
                                addr.ip().to_string(), addr.port().into(),
                                peer.ip().to_string(), peer.port().into(),
                            ).await else { return };
                            let mut channel = channel.into_stream();
                            let _ = tokio::io::copy_bidirectional(&mut socket, &mut channel).await;
                        });
                    }
                }
            }
        }));
        Ok(true)
    }

    async fn cancel_tcpip_forward(
        &mut self,
        address: &str,
        port: u32,
        _: &mut server::Session,
    ) -> Result<bool, Self::Error> {
        let addr = SocketAddr::new(address.parse().unwrap(), port.try_into().unwrap());
        let Some(task) = self.forwards.remove(&addr) else {
            return Ok(false);
        };
        task.abort();
        let _ = task.await;
        Ok(true)
    }
}

async fn server(
    listener: TcpListener,
    password: &'static str,
    key: PrivateKey,
) -> (server::RunningServerHandle, JoinHandle<()>, Arc<std::sync::atomic::AtomicUsize>) {
    let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut fixture = Fixture { password, attempts: attempts.clone(), forwards: HashMap::new() };
    let config = Arc::new(server::Config {
        keys: vec![key],
        auth_rejection_time: Duration::ZERO,
        ..Default::default()
    });
    let (control, receiver) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let running = fixture.run_on_socket(config, &listener);
        control.send(running.handle()).ok().unwrap();
        running.await.unwrap();
    });
    (receiver.await.unwrap(), task, attempts)
}

async fn listen() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").await.unwrap()
}

fn key() -> PrivateKey {
    PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap()
}

fn endpoint(port: u16) -> Endpoint {
    Endpoint {
        address: HostPort::new("127.0.0.1", port),
        username: "fixture".into(),
        auth_method: "password".into(),
        auth_scope: Default::default(),
        timeout: Duration::from_secs(4),
        keepalive: Duration::from_secs(5),
        verify_host_key: true,
    }
}

fn auth(passwords: &[&str]) -> Arc<StoredAuth> {
    Arc::new(StoredAuth(
        passwords
            .iter()
            .map(|password| Credentials::Password((*password).to_owned().into()))
            .collect(),
    ))
}

async fn echo() -> (HostPort, JoinHandle<()>) {
    let listener = listen().await;
    let address = HostPort::new("127.0.0.1", listener.local_addr().unwrap().port());
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let (mut read, mut write) = socket.into_split();
                tokio::io::copy(&mut read, &mut write).await.unwrap();
            });
        }
    });
    (address, task)
}

async fn exchange<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
    stream: &mut S,
    payload: &[u8],
) {
    stream.write_all(payload).await.unwrap();
    let mut reply = vec![0; payload.len()];
    stream.read_exact(&mut reply).await.unwrap();
    assert_eq!(reply, payload);
}

#[tokio::test]
async fn multihop_with_http_proxy_and_all_forwarding_modes() {
    timeout(Duration::from_secs(15), async {
        let first = listen().await;
        let last = listen().await;
        let ports = [first.local_addr().unwrap().port(), last.local_addr().unwrap().port()];
        let (_, first, _) = server(first, "first password", key()).await;
        let (_, last, _) = server(last, "last password", key()).await;
        let (target, echo) = echo().await;

        let direct_proxy = data_studio_agent::net::forward::start_dynamic(
            Arc::new(data_studio_agent::net::dial::Direct),
            ([127, 0, 0, 1], 0).into(),
            DynamicProtocol::HttpConnect,
        )
        .await
        .unwrap();
        let route = Route {
            proxy: Some(ProxyHop::HttpConnect(format!("http://{}", direct_proxy.listen))),
            hops: ports.into_iter().map(endpoint).collect(),
        };
        let dir = tempfile::tempdir().unwrap();
        let trust = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
        let auth = auth(&["first password", "last password"]);
        let chain = SshChain::connect(&route, trust.clone(), auth.as_ref(), None).await.unwrap();
        for endpoint in &route.hops {
            assert!(trust.fingerprint(&endpoint.address).unwrap().is_some());
        }

        let listen = ([127, 0, 0, 1], 0).into();
        let mut local =
            chain.forward(ForwardSpec::Local { listen, target: target.clone() }).await.unwrap();
        let mut remote = chain
            .forward(ForwardSpec::Remote {
                remote_listen: HostPort::new("127.0.0.1", 0),
                local_target: target.clone(),
            })
            .await
            .unwrap();
        let mut either = chain
            .forward(ForwardSpec::Dynamic { listen, protocol: DynamicProtocol::Both })
            .await
            .unwrap();

        for listener in [&local, &remote] {
            exchange(&mut TcpStream::connect(listener.listen).await.unwrap(), b"forwarded").await;
            assert!(listener.traffic().bytes >= 18);
        }

        let mut http = HttpConnectClient {
            url: format!("http://{}", either.listen),
            timeout: Duration::from_secs(2),
        }
        .dial(&target.host, target.port)
        .await
        .unwrap();
        exchange(&mut http, b"http connect").await;
        let mut socks = Socks5Client {
            proxy_host: either.listen.ip().to_string(),
            proxy_port: either.listen.port(),
            credentials: None,
            timeout: Duration::from_secs(2),
        }
        .dial(&target.host, target.port)
        .await
        .unwrap();
        exchange(&mut socks, b"socks5 connect").await;
        assert!(either.traffic().bytes >= 48);

        for listener in [&mut local, &mut remote, &mut either] {
            listener.stop().await.unwrap();
            assert!(TcpStream::connect(listener.listen).await.is_err());
        }
        chain.disconnect().await;
        for task in [first, last, echo] {
            task.abort();
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn tofu_refuses_a_replacement_before_authentication_and_unpin_relearns() {
    let listener = listen().await;
    let port = listener.local_addr().unwrap().port();
    let address = endpoint(port).address;
    let server_key = key();
    let wrong_key = key();
    let (_, server, attempts) = server(listener, "password", server_key.clone()).await;
    let dir = tempfile::tempdir().unwrap();
    let legacy = dir.path().join("ssh_known_hosts.json");
    let standard = dir.path().join("known_hosts");
    let legacy_entry = (
        address.to_string(),
        wrong_key.public_key().fingerprint(russh::keys::HashAlg::Sha256).to_string(),
        0u64,
    );
    std::fs::write(&legacy, serde_json::to_vec(&[legacy_entry]).unwrap()).unwrap();
    let trust = Arc::new(KnownHosts::with_legacy(standard.clone(), legacy));
    let route = Route { proxy: None, hops: vec![endpoint(port)] };
    let auth = auth(&["password"]);
    let failure =
        SshChain::connect(&route, trust.clone(), auth.as_ref(), None).await.err().unwrap();
    assert!(failure.host_key_changed());
    assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 0);
    trust.unpin(&address).unwrap();

    let chain = SshChain::connect(&route, trust.clone(), auth.as_ref(), None).await.unwrap();
    assert!(standard.is_file());
    assert!(trust.verify(&address, wrong_key.public_key()).unwrap_err().host_key_changed());
    chain.disconnect().await;
    server.abort();
}

#[tokio::test]
async fn pool_reuses_concurrent_connections_reconnects_and_releases_last_owner() {
    timeout(Duration::from_secs(20), async {
        let listener = listen().await;
        let addr = listener.local_addr().unwrap();
        let server_key = key();
        let (control, server_task, attempts) =
            server(listener, "password", server_key.clone()).await;
        let (target, echo_task) = echo().await;
        let dir = tempfile::tempdir().unwrap();
        let trust = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
        let auth = auth(&["password"]);
        let mut ep = endpoint(addr.port());
        ep.auth_scope = AuthScope::from_config("password");
        let route = Route { proxy: None, hops: vec![ep] };
        let forward =
            ForwardSpec::Local { listen: ([127, 0, 0, 1], 0).into(), target: target.clone() };
        let pool = TunnelPool::new();
        let open = |owner| {
            pool.start(
                owner,
                route.clone(),
                target.clone(),
                forward.clone(),
                trust.clone(),
                auth.clone(),
            )
        };
        let (left, right) = tokio::join!(open("left"), open("right"));
        let port = left.unwrap();
        assert_eq!(port, right.unwrap());
        assert_eq!(attempts.load(std::sync::atomic::Ordering::Relaxed), 1);
        let listener = ("127.0.0.1", port);
        pool.release("left");
        exchange(&mut TcpStream::connect(listener).await.unwrap(), b"before").await;

        control.shutdown("test reconnect".into());
        server_task.await.unwrap();
        let (_, restarted, _) =
            server(TcpListener::bind(addr).await.unwrap(), "password", server_key).await;
        // The local listener remains bound while the session dials again.
        loop {
            let mut stream = TcpStream::connect(listener).await.unwrap();
            if stream.write_all(b"new").await.is_ok() {
                let mut reply = [0; 3];
                if matches!(
                    timeout(Duration::from_millis(250), stream.read_exact(&mut reply)).await,
                    Ok(Ok(_))
                ) {
                    assert_eq!(&reply, b"new");
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(pool.local_port("right"), Some(port));
        pool.release("right");
        tokio::task::yield_now().await;
        assert!(TcpStream::connect(listener).await.is_err());
        restarted.abort();
        echo_task.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unscoped_routes_do_not_share_sessions_and_failed_start_preserves_existing_owner() {
    timeout(Duration::from_secs(15), async {
        let listener = listen().await;
        let port = listener.local_addr().unwrap().port();
        let (_, server_task, _) = server(listener, "secret", key()).await;
        let (target, echo_task) = echo().await;
        let dir = tempfile::tempdir().unwrap();
        let trust = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
        let route = Route { proxy: None, hops: vec![endpoint(port)] };
        let forward =
            ForwardSpec::Local { listen: ([127, 0, 0, 1], 0).into(), target: target.clone() };
        let pool = TunnelPool::new();

        let owner_port = pool
            .start(
                "owner-a",
                route.clone(),
                target.clone(),
                forward.clone(),
                trust.clone(),
                auth(&["secret"]),
            )
            .await
            .unwrap();

        // A second caller with AuthScope::default() and wrong credentials must not reuse owner-a's session.
        assert!(pool
            .start(
                "owner-b",
                route.clone(),
                target.clone(),
                forward.clone(),
                trust.clone(),
                auth(&["wrong"])
            )
            .await
            .is_err());
        assert_eq!(pool.local_port("owner-b"), None);

        // A failed re-start for owner-a must leave its existing active tunnel intact.
        assert!(pool
            .start("owner-a", route, target, forward, trust, auth(&["wrong"]))
            .await
            .is_err());
        assert_eq!(pool.local_port("owner-a"), Some(owner_port));
        exchange(&mut TcpStream::connect(("127.0.0.1", owner_port)).await.unwrap(), b"still-live")
            .await;

        pool.clear();
        server_task.abort();
        echo_task.abort();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn duplicate_fixed_remote_forward_is_rejected_without_breaking_active_listener() {
    timeout(Duration::from_secs(15), async {
        let listener = listen().await;
        let port = listener.local_addr().unwrap().port();
        let (_, server_task, _) = server(listener, "password", key()).await;
        let (target, echo_task) = echo().await;
        let dir = tempfile::tempdir().unwrap();
        let trust = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
        let route = Route { proxy: None, hops: vec![endpoint(port)] };
        let chain =
            SshChain::connect(&route, trust, auth(&["password"]).as_ref(), None).await.unwrap();

        let mut first = chain
            .forward(ForwardSpec::Remote {
                remote_listen: HostPort::new("127.0.0.1", 0),
                local_target: target.clone(),
            })
            .await
            .unwrap();

        let duplicate = chain
            .forward(ForwardSpec::Remote {
                remote_listen: HostPort::new("127.0.0.1", first.listen.port()),
                local_target: target,
            })
            .await
            .err()
            .expect("duplicate remote port must fail");
        assert!(duplicate.to_string().contains("FORWARD_PORT_IN_USE"));

        exchange(&mut TcpStream::connect(first.listen).await.unwrap(), b"ok").await;
        first.stop().await.unwrap();
        chain.disconnect().await;
        server_task.abort();
        echo_task.abort();
    })
    .await
    .unwrap();
}

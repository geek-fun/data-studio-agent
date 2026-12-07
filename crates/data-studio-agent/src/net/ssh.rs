//! Establish ordered SSH chains without intermediate listeners.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use russh::client::{self, DisconnectReason, Handle};
use tokio::time::timeout;

use super::{
    auth::{AuthProvider, HopConnector},
    dial::{
        AuthorizedHttpConnectClient, Dialer, Direct, HttpConnectClient, Socks5Client, SshDialer,
    },
    forward::{self, ForwardSpec, RemoteRoutes, RunningTunnel},
    known_hosts::HostKeyVerifier,
    proxy::resolve_system_proxy,
    route::{Endpoint, HostPort, ProxyHop, Route},
    NetError,
};

pub type OnDisconnect = Arc<dyn Fn() + Send + Sync>;

pub struct SshHandler {
    endpoint: HostPort,
    verifier: Option<Arc<dyn HostKeyVerifier>>,
    verification_error: Arc<Mutex<Option<NetError>>>,
    routes: RemoteRoutes,
    on_disconnect: Option<OnDisconnect>,
}

impl client::Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        if let Some(verifier) = &self.verifier {
            let verifier = Arc::clone(verifier);
            let endpoint = self.endpoint.clone();
            let public_key = key.public_key();
            let outcome =
                tokio::task::spawn_blocking(move || verifier.verify(&endpoint, &public_key))
                    .await
                    .unwrap_or_else(|error| Err(NetError::HostTrust(error.to_string())));
            if let Err(error) = outcome {
                *self.verification_error.lock().unwrap() = Some(error);
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn server_channel_open_forwarded_tcpip(
        &mut self,
        channel: russh::Channel<client::Msg>,
        address: &str,
        port: u32,
        _originator_address: &str,
        _originator_port: u32,
        reply: client::ChannelOpenHandle,
        _session: &mut client::Session,
    ) -> Result<(), Self::Error> {
        if self.routes.dispatch(address, port, channel) {
            reply.accept().await;
        }
        Ok(())
    }

    async fn disconnected(
        &mut self,
        reason: DisconnectReason<Self::Error>,
    ) -> Result<(), Self::Error> {
        if let Some(close) = &self.on_disconnect {
            close();
        }
        match reason {
            DisconnectReason::ReceivedDisconnect(_) => Ok(()),
            DisconnectReason::Error(error) => Err(error),
        }
    }
}

fn client_config(keepalive: Duration) -> client::Config {
    // Retain interoperability with older SSH servers after modern defaults.
    let mut preferred = russh::Preferred::default();
    let mut kex = preferred.kex.into_owned();
    for algorithm in [
        russh::kex::CURVE25519,
        russh::kex::ECDH_SHA2_NISTP256,
        russh::kex::ECDH_SHA2_NISTP384,
        russh::kex::ECDH_SHA2_NISTP521,
        russh::kex::DH_G14_SHA1,
    ] {
        if !kex.contains(&algorithm) {
            kex.push(algorithm);
        }
    }
    preferred.kex = kex.into();
    let mut macs = preferred.mac.into_owned();
    for algorithm in [russh::mac::HMAC_SHA1_ETM, russh::mac::HMAC_SHA1] {
        if !macs.contains(&algorithm) {
            macs.push(algorithm);
        }
    }
    preferred.mac = macs.into();
    client::Config {
        nodelay: true,
        keepalive_interval: Some(keepalive.max(Duration::from_secs(5))),
        keepalive_max: 3,
        preferred,
        ..Default::default()
    }
}

pub async fn connect_hop(
    endpoint: &Endpoint,
    dialer: &dyn Dialer,
    verifier: Arc<dyn HostKeyVerifier>,
    routes: RemoteRoutes,
    on_disconnect: Option<OnDisconnect>,
) -> Result<Handle<SshHandler>, NetError> {
    let verification_error = Arc::new(Mutex::new(None));
    let handler = SshHandler {
        endpoint: endpoint.address.clone(),
        verifier: endpoint.verify_host_key.then_some(verifier),
        verification_error: Arc::clone(&verification_error),
        routes,
        on_disconnect,
    };
    timeout(endpoint.timeout, async {
        let stream = dialer.dial(&endpoint.address.host, endpoint.address.port).await?;
        client::connect_stream(Arc::new(client_config(endpoint.keepalive)), stream, handler)
            .await
            .map_err(|error| {
                verification_error
                    .lock()
                    .unwrap()
                    .take()
                    .unwrap_or_else(|| NetError::Connect(error.to_string()))
            })
    })
    .await
    .map_err(|_| NetError::Connect("SSH handshake timed out".into()))?
}

pub struct SshChain {
    handles: Vec<Arc<Handle<SshHandler>>>,
    routes: RemoteRoutes,
}

impl SshChain {
    pub async fn connect(
        route: &Route,
        verifier: Arc<dyn HostKeyVerifier>,
        auth: &dyn AuthProvider,
        on_disconnect: Option<OnDisconnect>,
    ) -> Result<Self, NetError> {
        let first = route
            .hops
            .first()
            .ok_or_else(|| NetError::Connect("No SSH endpoints configured".into()))?;
        let mut dialer = route_dialer(route.proxy.as_ref(), &first.address, first.timeout);
        let mut chain =
            Self { handles: Vec::with_capacity(route.hops.len()), routes: RemoteRoutes::default() };
        for (index, endpoint) in route.hops.iter().enumerate() {
            let final_hop = index + 1 == route.hops.len();
            let at_hop = |source| NetError::Hop {
                number: index + 1,
                address: endpoint.address.clone(),
                source: Box::new(source),
            };
            let connector = ChainHopConnector {
                endpoint,
                dialer: dialer.as_ref(),
                verifier: Arc::clone(&verifier),
                routes: if final_hop { chain.routes.clone() } else { RemoteRoutes::default() },
                on_disconnect: on_disconnect.clone().filter(|_| final_hop),
                latest_gate: Mutex::new(None),
            };
            let mut handle = match connector.connect().await {
                Ok(handle) => handle,
                Err(error) => {
                    chain.disconnect().await;
                    return Err(at_hop(error));
                },
            };
            if let Err(error) =
                auth.authenticate_with_reconnect(index, endpoint, &mut handle, &connector).await
            {
                end_connection(&handle).await;
                chain.disconnect().await;
                return Err(at_hop(error));
            }
            connector.arm_disconnect();
            let handle = Arc::new(handle);
            dialer = Arc::new(SshDialer(Arc::clone(&handle)));
            chain.handles.push(handle);
        }
        Ok(chain)
    }

    pub fn session(&self) -> Arc<Handle<SshHandler>> {
        Arc::clone(self.handles.last().expect("authenticated SSH chain"))
    }

    pub fn dialer(&self) -> Arc<dyn Dialer> {
        Arc::new(SshDialer(self.session()))
    }

    pub async fn forward(&self, spec: ForwardSpec) -> Result<RunningTunnel, NetError> {
        match spec {
            ForwardSpec::Local { listen, target } => {
                forward::start_local(self.dialer(), listen, target).await
            },
            ForwardSpec::Dynamic { listen, protocol } => {
                forward::start_dynamic(self.dialer(), listen, protocol).await
            },
            ForwardSpec::Remote { remote_listen, local_target } => {
                forward::start_remote(
                    self.session(),
                    self.routes.clone(),
                    remote_listen,
                    local_target,
                )
                .await
            },
        }
    }

    pub async fn disconnect(&self) {
        for handle in self.handles.iter().rev() {
            end_connection(handle).await;
        }
    }

    pub(crate) async fn healthy(&self, limit: Duration) -> bool {
        !self.handles.iter().any(|handle| handle.is_closed())
            && timeout(limit, self.session().send_ping()).await.is_ok_and(|result| result.is_ok())
            && !self.handles.iter().any(|handle| handle.is_closed())
    }
}

pub fn route_dialer(
    proxy: Option<&ProxyHop>,
    target: &HostPort,
    timeout: Duration,
) -> Arc<dyn Dialer> {
    match proxy {
        Some(ProxyHop::HttpConnect(url)) => {
            Arc::new(HttpConnectClient { url: url.clone(), timeout })
        },
        Some(ProxyHop::Socks5(address)) => Arc::new(Socks5Client {
            proxy_host: address.host.clone(),
            proxy_port: address.port,
            credentials: None,
            timeout,
        }),
        Some(ProxyHop::System) => match resolve_system_proxy(&target.host, target.port) {
            Some(proxy) => Arc::new(AuthorizedHttpConnectClient {
                url: proxy.uri,
                basic_auth: proxy.basic_auth,
                timeout,
            }),
            None => Arc::new(Direct),
        },
        None => Arc::new(Direct),
    }
}

struct DisconnectGate {
    callback: OnDisconnect,
    state: Mutex<DisconnectGateState>,
}

struct DisconnectGateState {
    armed: bool,
    fired: bool,
}

impl DisconnectGate {
    fn new(callback: OnDisconnect) -> Arc<Self> {
        Arc::new(Self {
            callback,
            state: Mutex::new(DisconnectGateState { armed: false, fired: false }),
        })
    }

    fn hook(self: &Arc<Self>) -> OnDisconnect {
        let gate = Arc::clone(self);
        Arc::new(move || {
            let should_call = {
                let mut state = gate.state.lock().unwrap();
                if state.fired {
                    return;
                }
                state.fired = true;
                state.armed
            };
            if should_call {
                (gate.callback)();
            }
        })
    }

    fn arm(&self) {
        let should_call = {
            let mut state = self.state.lock().unwrap();
            state.armed = true;
            state.fired
        };
        if should_call {
            (self.callback)();
        }
    }
}

struct ChainHopConnector<'a> {
    endpoint: &'a Endpoint,
    dialer: &'a dyn Dialer,
    verifier: Arc<dyn HostKeyVerifier>,
    routes: RemoteRoutes,
    on_disconnect: Option<OnDisconnect>,
    latest_gate: Mutex<Option<Arc<DisconnectGate>>>,
}

impl ChainHopConnector<'_> {
    async fn connect(&self) -> Result<Handle<SshHandler>, NetError> {
        let gate =
            self.on_disconnect.as_ref().map(|callback| DisconnectGate::new(Arc::clone(callback)));
        let hook = gate.as_ref().map(DisconnectGate::hook);
        let handle = connect_hop(
            self.endpoint,
            self.dialer,
            Arc::clone(&self.verifier),
            self.routes.clone(),
            hook,
        )
        .await?;
        *self.latest_gate.lock().unwrap() = gate;
        Ok(handle)
    }

    fn arm_disconnect(&self) {
        if let Some(gate) = self.latest_gate.lock().unwrap().take() {
            gate.arm();
        }
    }
}

#[async_trait]
impl HopConnector for ChainHopConnector<'_> {
    async fn reconnect(&self) -> Result<Handle<SshHandler>, NetError> {
        self.connect().await
    }
}

pub(crate) async fn end_connection(handle: &Handle<SshHandler>) {
    let _ = timeout(
        Duration::from_secs(2),
        handle.disconnect(russh::Disconnect::ByApplication, "", "en"),
    )
    .await;
}

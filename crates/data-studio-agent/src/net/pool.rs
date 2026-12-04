//! Reuse authenticated routes and bound listeners for managed connections.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use async_trait::async_trait;
use tokio::{
    sync::{watch, OnceCell},
    task::JoinHandle,
    time::{interval, sleep, MissedTickBehavior},
};

use super::{
    auth::AuthProvider,
    dial::Dialer,
    forward::{self, ForwardSpec, RunningTunnel},
    known_hosts::HostKeyVerifier,
    route::{HostPort, Route, RouteFingerprint},
    ssh::SshChain,
    DuplexStream, NetError,
};

const PING_TIMEOUT: Duration = Duration::from_secs(10);
const INITIAL_DELAY: Duration = Duration::from_secs(5);
const MAX_DELAY: Duration = Duration::from_secs(60);
const MAX_RECONNECT_ATTEMPTS: usize = 10;

type SessionSlot = OnceCell<Session>;
type TunnelSlot = OnceCell<Tunnel>;

#[derive(Default)]
pub struct SessionPool {
    routes: Mutex<HashMap<Route, Weak<SessionSlot>>>,
}

struct Session {
    current: watch::Receiver<Option<Arc<SshChain>>>,
    task: JoinHandle<()>,
}

impl Drop for Session {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl SessionPool {
    async fn session(
        &self,
        route: Route,
        verifier: Arc<dyn HostKeyVerifier>,
        auth: Arc<dyn AuthProvider>,
    ) -> Result<Arc<SessionSlot>, NetError> {
        let slot = {
            let mut routes = self.routes.lock().unwrap();
            routes.retain(|_, weak| weak.strong_count() > 0);
            let existing = routes
                .get(&route)
                .and_then(Weak::upgrade)
                .filter(|slot| slot.get().is_none_or(|session| !session.task.is_finished()));
            existing.unwrap_or_else(|| {
                let slot = Arc::new(OnceCell::new());
                routes.insert(route.clone(), Arc::downgrade(&slot));
                slot
            })
        };
        slot.get_or_try_init(|| async {
            let chain = SshChain::connect(&route, verifier.clone(), auth.as_ref(), None).await?;
            let (sender, current) = watch::channel(Some(Arc::new(chain)));
            let task = tokio::spawn(maintain(route, verifier, auth, sender));
            Ok(Session { current, task })
        })
        .await?;
        Ok(slot)
    }
}

struct SessionDialer(Arc<SessionSlot>);

#[async_trait]
impl Dialer for SessionDialer {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError> {
        let session = self.0.get().expect("initialized SSH route");
        let chain = session
            .current
            .borrow()
            .clone()
            .ok_or_else(|| NetError::Connect("SSH route is reconnecting".into()))?;
        chain.dialer().dial(host, port).await
    }
}

async fn maintain(
    route: Route,
    verifier: Arc<dyn HostKeyVerifier>,
    auth: Arc<dyn AuthProvider>,
    current: watch::Sender<Option<Arc<SshChain>>>,
) {
    let keepalive = route.hops.last().expect("authenticated route").keepalive;
    let mut ticker = interval(keepalive.max(Duration::from_secs(5)));
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let chain = current.borrow().clone().expect("connected SSH route");
        if chain.healthy(PING_TIMEOUT).await {
            continue;
        }
        current.send_replace(None);
        chain.disconnect().await;
        let mut delay = INITIAL_DELAY;
        for _ in 0..MAX_RECONNECT_ATTEMPTS {
            sleep(delay).await;
            match SshChain::connect(&route, verifier.clone(), auth.as_ref(), None).await {
                Ok(chain) => {
                    current.send_replace(Some(Arc::new(chain)));
                    ticker.reset();
                    break;
                },
                Err(error) => {
                    log::warn!("SSH route reconnect failed: {error}");
                    if error.host_key_changed() {
                        return;
                    }
                },
            }
            delay = (delay * 2).min(MAX_DELAY);
        }
        if current.borrow().is_none() {
            return;
        }
    }
}

struct Tunnel {
    forward: RunningTunnel,
    session: Arc<SessionSlot>,
}

impl Tunnel {
    fn alive(&self) -> bool {
        self.forward.is_running()
            && self.session.get().is_some_and(|session| !session.task.is_finished())
    }
}

#[derive(Default)]
struct Tunnels {
    routes: HashMap<RouteFingerprint, Weak<TunnelSlot>>,
    owners: HashMap<String, Arc<TunnelSlot>>,
}

#[derive(Default)]
pub struct TunnelPool {
    state: Mutex<Tunnels>,
    sessions: SessionPool,
}

impl TunnelPool {
    pub fn new() -> Self {
        Self::default()
    }

    pub async fn start(
        &self,
        owner: &str,
        route: Route,
        target: HostPort,
        forward: ForwardSpec,
        verifier: Arc<dyn HostKeyVerifier>,
        auth: Arc<dyn AuthProvider>,
    ) -> Result<u16, NetError> {
        let key = RouteFingerprint::new(route.clone(), target, forward.clone());
        let slot = {
            let mut state = self.state.lock().unwrap();
            state.routes.retain(|_, weak| weak.strong_count() > 0);
            let existing = state
                .routes
                .get(&key)
                .and_then(Weak::upgrade)
                .filter(|slot| slot.get().is_none_or(Tunnel::alive));
            let slot = existing.unwrap_or_else(|| {
                let slot = Arc::new(OnceCell::new());
                state.routes.insert(key, Arc::downgrade(&slot));
                slot
            });
            state.owners.insert(owner.to_owned(), Arc::clone(&slot));
            slot
        };

        let entry = slot
            .get_or_try_init(|| async {
                let session = self.sessions.session(route, verifier, auth).await?;
                let dialer = Arc::new(SessionDialer(Arc::clone(&session)));
                let forward = match forward {
                    ForwardSpec::Local { listen, target } => {
                        forward::start_local(dialer, listen, target).await?
                    },
                    ForwardSpec::Dynamic { listen, protocol } => {
                        forward::start_dynamic(dialer, listen, protocol).await?
                    },
                    ForwardSpec::Remote { .. } => {
                        return Err(NetError::Forward(
                            "Managed tunnels require a local listener".into(),
                        ))
                    },
                };
                Ok(Tunnel { forward, session })
            })
            .await?;
        if !self
            .state
            .lock()
            .unwrap()
            .owners
            .get(owner)
            .is_some_and(|active| Arc::ptr_eq(active, &slot))
        {
            return Err(NetError::Forward("SSH tunnel start was superseded".into()));
        }
        Ok(entry.forward.listen.port())
    }

    pub fn local_port(&self, owner: &str) -> Option<u16> {
        self.state
            .lock()
            .unwrap()
            .owners
            .get(owner)?
            .get()
            .filter(|entry| entry.alive())
            .map(|entry| entry.forward.listen.port())
    }

    pub fn release(&self, owner: &str) {
        self.state.lock().unwrap().owners.remove(owner);
    }

    /// Commit a provisional connection and release the destination's previous lease.
    pub fn transfer_owner(&self, provisional: &str, owner: &str) {
        let mut state = self.state.lock().unwrap();
        let next = state.owners.remove(provisional);
        if let Some(next) = next {
            state.owners.insert(owner.to_owned(), next);
        } else {
            state.owners.remove(owner);
        }
    }

    pub fn clear(&self) {
        self.state.lock().unwrap().owners.clear();
    }
}

//! Reuse authenticated routes and bound listeners for managed connections.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use async_trait::async_trait;
use tokio::{
    sync::{watch, Notify, OnceCell},
    task::JoinHandle,
    time::{interval_at, sleep, Instant, MissedTickBehavior},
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

fn disconnect_signal(notify: &Arc<Notify>) -> super::ssh::OnDisconnect {
    let notify = Arc::clone(notify);
    Arc::new(move || notify.notify_one())
}

impl SessionPool {
    async fn session(
        &self,
        route: Route,
        verifier: Arc<dyn HostKeyVerifier>,
        auth: Arc<dyn AuthProvider>,
    ) -> Result<Arc<SessionSlot>, NetError> {
        let slot = if route.is_scoped() {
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
        } else {
            Arc::new(OnceCell::new())
        };
        slot.get_or_try_init(|| async {
            let disconnected = Arc::new(Notify::new());
            let chain = SshChain::connect(
                &route,
                verifier.clone(),
                auth.as_ref(),
                Some(disconnect_signal(&disconnected)),
            )
            .await?;
            let (sender, current) = watch::channel(Some(Arc::new(chain)));
            let task = tokio::spawn(maintain(route, verifier, auth, sender, disconnected));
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
    mut disconnected: Arc<Notify>,
) {
    let keepalive = route
        .hops
        .iter()
        .map(|hop| hop.keepalive)
        .min()
        .unwrap_or(Duration::from_secs(30))
        .max(Duration::from_secs(5));
    let mut ticker = interval_at(Instant::now() + keepalive, keepalive);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = ticker.tick() => {},
            _ = disconnected.notified() => {},
        }
        let chain = current.borrow().clone().expect("connected SSH route");
        if chain.healthy(PING_TIMEOUT).await {
            continue;
        }
        current.send_replace(None);
        chain.disconnect().await;
        let mut delay = INITIAL_DELAY;
        for _ in 0..MAX_RECONNECT_ATTEMPTS {
            sleep(delay).await;
            let next_disconnect = Arc::new(Notify::new());
            match SshChain::connect(
                &route,
                verifier.clone(),
                auth.as_ref(),
                Some(disconnect_signal(&next_disconnect)),
            )
            .await
            {
                Ok(chain) => {
                    disconnected = next_disconnect;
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
    next_generation: u64,
    pending: HashMap<String, u64>,
    routes: HashMap<RouteFingerprint, Weak<TunnelSlot>>,
    owners: HashMap<String, Arc<TunnelSlot>>,
}

struct PendingGuard<'a> {
    state: &'a Mutex<Tunnels>,
    owner: String,
    generation: u64,
    committed: bool,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut state = self.state.lock().unwrap();
        if state.pending.get(&self.owner) == Some(&self.generation) {
            state.pending.remove(&self.owner);
        }
    }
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
        let shared = route.is_scoped();
        let key = RouteFingerprint::new(route.clone(), target, forward.clone());
        let (slot, generation) = {
            let mut state = self.state.lock().unwrap();
            state.next_generation = state.next_generation.wrapping_add(1);
            let generation = state.next_generation;
            state.pending.insert(owner.to_owned(), generation);
            let slot = if shared {
                state.routes.retain(|_, weak| weak.strong_count() > 0);
                let existing = state
                    .routes
                    .get(&key)
                    .and_then(Weak::upgrade)
                    .filter(|slot| slot.get().is_none_or(Tunnel::alive));
                existing.unwrap_or_else(|| {
                    let slot = Arc::new(OnceCell::new());
                    state.routes.insert(key, Arc::downgrade(&slot));
                    slot
                })
            } else {
                Arc::new(OnceCell::new())
            };
            (slot, generation)
        };
        let mut guard = PendingGuard {
            state: &self.state,
            owner: owner.to_owned(),
            generation,
            committed: false,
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

        let mut state = self.state.lock().unwrap();
        if state.pending.get(owner) != Some(&generation) {
            return Err(NetError::Forward("SSH tunnel start was superseded".into()));
        }
        state.pending.remove(owner);
        state.owners.insert(owner.to_owned(), Arc::clone(&slot));
        guard.committed = true;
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
        let mut state = self.state.lock().unwrap();
        state.pending.remove(owner);
        state.owners.remove(owner);
    }

    /// Commit a provisional connection and release the destination's previous lease.
    pub fn transfer_owner(&self, provisional: &str, owner: &str) {
        let mut state = self.state.lock().unwrap();
        state.pending.remove(provisional);
        state.pending.remove(owner);
        let next = state.owners.remove(provisional);
        if let Some(next) = next {
            state.owners.insert(owner.to_owned(), next);
        } else {
            state.owners.remove(owner);
        }
    }

    pub fn clear(&self) {
        let mut state = self.state.lock().unwrap();
        state.pending.clear();
        state.owners.clear();
    }
}

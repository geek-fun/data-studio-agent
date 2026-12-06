use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hash},
    sync::LazyLock,
    time::Duration,
};

use serde::{Deserialize, Serialize};

use super::{dial::authority, forward::ForwardSpec};

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, Hash)]
pub struct HostPort {
    pub host: String,
    pub port: u16,
}

impl HostPort {
    pub fn new(host: impl Into<String>, port: u16) -> Self {
        Self { host: host.into(), port }
    }
}

impl fmt::Display for HostPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            &authority(&self.host, self.port)
                .unwrap_or_else(|_| format!("{}:{}", self.host, self.port)),
        )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Endpoint {
    pub address: HostPort,
    pub username: String,
    pub auth_method: String,
    pub auth_scope: AuthScope,
    pub timeout: Duration,
    pub keepalive: Duration,
    pub verify_host_key: bool,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct AuthScope(Option<u64>);

impl AuthScope {
    pub fn from_config(config: impl Hash) -> Self {
        static HASHER: LazyLock<RandomState> = LazyLock::new(RandomState::new);
        Self(Some(HASHER.hash_one(config)))
    }

    pub fn is_scoped(self) -> bool {
        self.0.is_some()
    }
}

impl fmt::Debug for AuthScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthScope(..)")
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ProxyHop {
    System,
    HttpConnect(String),
    Socks5(HostPort),
}

impl fmt::Debug for ProxyHop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::System => f.write_str("System"),
            Self::HttpConnect(_) => f.write_str("HttpConnect(..)"),
            Self::Socks5(_) => f.write_str("Socks5(..)"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Hop {
    Proxy(ProxyHop),
    SshHost(Endpoint),
}

/// The SSH endpoints are in dial order. An optional proxy applies to the first connection only.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Route {
    pub proxy: Option<ProxyHop>,
    pub hops: Vec<Endpoint>,
}

impl Route {
    /// Returns true only when every SSH hop has an explicit `AuthScope`.
    /// Unscoped routes are never shared across callers in `SessionPool` / `TunnelPool`.
    pub fn is_scoped(&self) -> bool {
        !self.hops.is_empty() && self.hops.iter().all(|hop| hop.auth_scope.is_scoped())
    }
}

#[derive(Clone, Copy)]
pub struct FeatureSet {
    pub proxy: bool,
    pub ssh_jumps: bool,
    pub forwarding: bool,
}

impl FeatureSet {
    pub const ALL: Self = Self { proxy: true, ssh_jumps: true, forwarding: true };
    pub const DIRECT: Self = Self { proxy: false, ssh_jumps: false, forwarding: false };
}

pub struct RoutePlan {
    pub active: Route,
    pub skipped: Vec<Hop>,
}

pub fn plan_route(mut route: Route, allowed: FeatureSet) -> RoutePlan {
    let mut skipped = Vec::new();
    if !allowed.proxy {
        skipped.extend(route.proxy.take().map(Hop::Proxy));
    }
    if !allowed.ssh_jumps {
        skipped.extend(route.hops.drain(..).map(Hop::SshHost));
    }
    RoutePlan { active: route, skipped }
}

#[derive(Clone, Eq, PartialEq, Hash)]
pub struct RouteFingerprint {
    route: Route,
    target: HostPort,
    forward: ForwardSpec,
}

impl RouteFingerprint {
    pub fn new(route: Route, target: HostPort, forward: ForwardSpec) -> Self {
        Self { route, target, forward }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net::forward::DynamicProtocol;

    fn endpoint(host: &str, method: &str) -> Endpoint {
        Endpoint {
            address: HostPort::new(host, 22),
            username: "test".into(),
            auth_method: method.into(),
            auth_scope: Default::default(),
            timeout: Duration::from_secs(10),
            keepalive: Duration::from_secs(30),
            verify_host_key: true,
        }
    }

    #[test]
    fn fingerprint_separates_dial_order_credentials_proxy_and_forward() {
        let a = endpoint("a", "password");
        let b = endpoint("b", "agent");
        let route = Route { proxy: None, hops: vec![a.clone(), b.clone()] };
        let target = HostPort::new("db.example.test", 5432);
        let listen = ([127, 0, 0, 1], 0).into();
        let dynamic = ForwardSpec::Dynamic { listen, protocol: DynamicProtocol::Both };
        let key = |route| RouteFingerprint::new(route, target.clone(), dynamic.clone());
        let initial = key(route.clone());
        assert!(initial != key(Route { proxy: None, hops: vec![b.clone(), a.clone()] }));
        assert!(initial != key(Route { proxy: Some(ProxyHop::System), ..route.clone() }));
        assert!(initial != key(Route { proxy: None, hops: vec![endpoint("a", "key"), b] }));
        assert!(
            initial
                != RouteFingerprint::new(
                    route,
                    target.clone(),
                    ForwardSpec::Local { listen, target }
                )
        );
    }

    #[test]
    fn downgrade_reports_skipped_hops_in_dial_order() {
        let first = endpoint("a", "password");
        let second = endpoint("b", "agent");
        let plan = plan_route(
            Route { proxy: Some(ProxyHop::System), hops: vec![first.clone(), second.clone()] },
            FeatureSet::DIRECT,
        );
        assert_eq!(plan.active, Route::default());
        assert_eq!(
            plan.skipped,
            vec![Hop::Proxy(ProxyHop::System), Hop::SshHost(first), Hop::SshHost(second)]
        );
    }
}

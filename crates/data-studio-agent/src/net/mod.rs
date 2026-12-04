//! SSH routes and forwarding for desktop hosts. Applications own credential storage and policy.

mod http_client;
mod http_connect;
mod socks5;

pub mod auth;
pub mod dial;
pub mod forward;
pub mod known_hosts;
pub mod pool;
pub mod proxy;
pub mod route;
pub mod ssh;
pub mod ssh_config;

use tokio::io::{AsyncRead, AsyncWrite};

pub use russh;

pub trait DuplexStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> DuplexStream for T {}

#[derive(Debug)]
pub enum NetError {
    HostKeyChanged(String),
    HostTrust(String),
    Connect(String),
    Authentication(String),
    Forward(String),
    Hop { number: usize, address: route::HostPort, source: Box<NetError> },
}

impl std::fmt::Display for NetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HostKeyChanged(message) => write!(f, "HOST_KEY_CHANGED: {message}"),
            Self::HostTrust(message) => write!(f, "SSH_HOST_TRUST_FAILED: {message}"),
            Self::Connect(message) => write!(f, "SSH_CONNECT_FAILED: {message}"),
            Self::Authentication(message) | Self::Forward(message) => f.write_str(message),
            Self::Hop { number, address, source } => {
                write!(f, "SSH hop {number} ({address}): {source}")
            },
        }
    }
}

impl std::error::Error for NetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Hop { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl NetError {
    pub fn host_key_changed(&self) -> bool {
        match self {
            Self::HostKeyChanged(_) => true,
            Self::Hop { source, .. } => source.host_key_changed(),
            _ => false,
        }
    }
}

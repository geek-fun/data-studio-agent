//! Non-interactive SSH authentication for applications with their own credential storage.

use std::{ffi::OsStr, path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use russh::{
    client::Handle,
    keys::{
        agent::{client::AgentClient, AgentIdentity},
        key::PrivateKeyWithHashAlg,
    },
};
use tokio::time::{timeout, Instant};
use zeroize::Zeroizing;

use super::{route::Endpoint, ssh::SshHandler, NetError};

#[async_trait]
pub trait HopConnector: Send + Sync {
    async fn reconnect(&self) -> Result<Handle<SshHandler>, NetError>;
}

#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn authenticate(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
    ) -> Result<(), NetError>;

    async fn authenticate_with_reconnect(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
        _connector: &dyn HopConnector,
    ) -> Result<(), NetError> {
        self.authenticate(index, endpoint, session).await
    }
}

pub enum Credentials {
    None,
    Password(Zeroizing<String>),
    KeyFile { path: PathBuf, passphrase: Option<Zeroizing<String>> },
    Agent { socket: String },
    Unknown(String),
}

pub struct StoredAuth(pub Vec<Credentials>);

impl StoredAuth {
    async fn authenticate_inner(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
        connector: Option<&dyn HopConnector>,
    ) -> Result<(), NetError> {
        let credentials = self
            .0
            .get(index)
            .ok_or_else(|| NetError::Authentication("Missing SSH credentials".into()))?;
        authenticate_session(session, &endpoint.username, credentials, endpoint.timeout, connector)
            .await
    }
}

#[async_trait]
impl AuthProvider for StoredAuth {
    async fn authenticate(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
    ) -> Result<(), NetError> {
        self.authenticate_inner(index, endpoint, session, None).await
    }

    async fn authenticate_with_reconnect(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
        connector: &dyn HopConnector,
    ) -> Result<(), NetError> {
        self.authenticate_inner(index, endpoint, session, Some(connector)).await
    }
}

async fn run_budgeted<T>(
    budget: &mut Duration,
    future: impl std::future::Future<Output = T>,
) -> Result<T, NetError> {
    if budget.is_zero() {
        return Err(NetError::Authentication("SSH authentication timed out".into()));
    }
    let started = Instant::now();
    let result = timeout(*budget, future).await;
    *budget = budget.saturating_sub(started.elapsed());
    result.map_err(|_| NetError::Authentication("SSH authentication timed out".into()))
}

async fn authenticate_session(
    session: &mut Handle<SshHandler>,
    username: &str,
    credentials: &Credentials,
    limit: Duration,
    connector: Option<&dyn HopConnector>,
) -> Result<(), NetError> {
    let mut budget = limit;
    if run_budgeted(&mut budget, session.authenticate_none(username))
        .await?
        .map_err(|e| NetError::Authentication(format!("SSH auth probe failed: {e}")))?
        .success()
    {
        return Ok(());
    }
    match credentials {
        Credentials::None => {
            Err(NetError::Authentication("SSH authentication failed: credentials required".into()))
        },
        Credentials::Unknown(method) => {
            Err(NetError::Authentication(format!("Unknown SSH auth method: {method}")))
        },
        Credentials::Password(password) => {
            if run_budgeted(&mut budget, session.authenticate_password(username, password.as_str()))
                .await?
                .map_err(|e| NetError::Authentication(e.to_string()))?
                .success()
            {
                Ok(())
            } else {
                Err(NetError::Authentication("Password authentication failed".into()))
            }
        },
        Credentials::KeyFile { path, passphrase } => {
            let (path, passphrase) = (path.clone(), passphrase.clone());
            run_budgeted(&mut budget, async {
                let key = tokio::task::spawn_blocking(move || {
                    load_ssh_private_key(&path, passphrase.as_ref().map(|p| p.as_str()))
                })
                .await
                .map_err(|e| NetError::Authentication(e.to_string()))?
                .map_err(NetError::Authentication)?;
                let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
                if session
                    .authenticate_publickey(
                        username,
                        PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                    )
                    .await
                    .map_err(|e| NetError::Authentication(e.to_string()))?
                    .success()
                {
                    Ok(())
                } else {
                    Err(NetError::Authentication("Public key authentication failed".into()))
                }
            })
            .await?
        },
        Credentials::Agent { socket } => {
            authenticate_with_agent(session, username, socket, &mut budget, connector).await
        },
    }
}

// ── SSH agent authentication ──

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
const MAX_FIRST_AGENT_LOOKUP: Duration = Duration::from_secs(2);

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn first_agent_lookup_budget(remaining: Duration) -> Duration {
    if remaining.is_zero() {
        return Duration::ZERO;
    }
    (remaining / 3).min(MAX_FIRST_AGENT_LOOKUP).max(Duration::from_millis(1)).min(remaining)
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn first_agent_total_budget(remaining: Duration) -> Duration {
    if remaining.is_zero() {
        return Duration::ZERO;
    }
    (remaining / 2).max(Duration::from_millis(1)).min(remaining)
}

#[derive(Debug)]
struct AgentAttemptFailure {
    message: String,
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    tried_on_session: bool,
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    disconnected: bool,
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    timed_out_during_auth: bool,
}

impl AgentAttemptFailure {
    fn pre_auth(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            tried_on_session: false,
            disconnected: false,
            timed_out_during_auth: false,
        }
    }

    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    fn needs_reconnect(&self, session: &Handle<SshHandler>) -> bool {
        session.is_closed() || self.disconnected || self.timed_out_during_auth
    }
}

async fn try_agent_with_budget<S, F, Fut>(
    connect: F,
    session: &mut Handle<SshHandler>,
    username: &str,
    lookup_limit: Duration,
    total_limit: Duration,
) -> Result<(), AgentAttemptFailure>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<AgentClient<S>, String>>,
{
    if total_limit.is_zero() {
        return Err(AgentAttemptFailure::pre_auth("SSH agent auth timed out"));
    }

    let started = Instant::now();
    let effective_lookup = lookup_limit.min(total_limit);

    let (mut agent, identities) = timeout(effective_lookup, async {
        let mut agent = connect().await?;
        let identities = agent
            .request_identities()
            .await
            .map_err(|e| format!("SSH agent request failed: {e}"))?;
        Ok::<_, String>((agent, identities))
    })
    .await
    .map_err(|_| AgentAttemptFailure::pre_auth("SSH agent lookup timed out"))?
    .map_err(AgentAttemptFailure::pre_auth)?;

    if identities.is_empty() {
        return Err(AgentAttemptFailure::pre_auth("SSH agent has no identities"));
    }

    let remaining = total_limit.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(AgentAttemptFailure::pre_auth("SSH agent auth timed out"));
    }

    let hash_alg = timeout(remaining, session.best_supported_rsa_hash())
        .await
        .map_err(|_| AgentAttemptFailure::pre_auth("SSH agent auth timed out"))?
        .ok()
        .flatten()
        .flatten();

    let remaining = total_limit.saturating_sub(started.elapsed());
    if remaining.is_zero() {
        return Err(AgentAttemptFailure::pre_auth("SSH agent auth timed out"));
    }

    let mut tried_on_session = false;
    let auth_result = timeout(remaining, async {
        for identity in &identities {
            tried_on_session = true;
            let result = match identity {
                AgentIdentity::PublicKey { key, .. } => {
                    session
                        .authenticate_publickey_with(username, key.clone(), hash_alg, &mut agent)
                        .await
                },
                AgentIdentity::Certificate { certificate, .. } => {
                    session
                        .authenticate_certificate_with(
                            username,
                            certificate.clone(),
                            hash_alg,
                            &mut agent,
                        )
                        .await
                },
            };

            match result {
                Ok(auth_res) if auth_res.success() => return Ok(()),
                Ok(russh::client::AuthResult::Failure { remaining_methods, .. })
                    if session.is_closed() || remaining_methods == russh::MethodSet::empty() =>
                {
                    return Err((true, "SSH session disconnected during agent auth".to_string()));
                },
                Ok(_) => continue,
                Err(e) => {
                    log::debug!("SSH agent identity auth failed: {e}");
                    if session.is_closed() {
                        return Err((true, format!("SSH session disconnected: {e}")));
                    }
                    continue;
                },
            }
        }
        Err((session.is_closed(), "No SSH agent identity was accepted".to_string()))
    })
    .await;

    match auth_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err((disconnected, message))) => Err(AgentAttemptFailure {
            message,
            tried_on_session,
            disconnected,
            timed_out_during_auth: false,
        }),
        Err(_) => Err(AgentAttemptFailure {
            message: "SSH agent auth timed out".to_string(),
            tried_on_session,
            disconnected: session.is_closed(),
            timed_out_during_auth: true,
        }),
    }
}

#[cfg(unix)]
async fn authenticate_with_agent(
    session: &mut Handle<SshHandler>,
    username: &str,
    ssh_agent_sock_path: &str,
    budget: &mut Duration,
    _connector: Option<&dyn HopConnector>,
) -> Result<(), NetError> {
    let started = Instant::now();
    let result = try_agent_with_budget(
        || async {
            if ssh_agent_sock_path.is_empty() {
                AgentClient::connect_env().await.map_err(|e| format!("SSH agent unavailable: {e}"))
            } else {
                AgentClient::connect_uds(ssh_agent_sock_path)
                    .await
                    .map_err(|e| format!("SSH agent at '{ssh_agent_sock_path}' unavailable: {e}"))
            }
        },
        session,
        username,
        *budget,
        *budget,
    )
    .await
    .map_err(|err| NetError::Authentication(err.message));
    *budget = budget.saturating_sub(started.elapsed());
    result
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WindowsAgentOrder {
    ExplicitPipe,
    PageantThenOpenSsh,
    OpenSshThenPageant,
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn windows_agent_order(socket: &str, ssh_auth_sock: Option<&OsStr>) -> WindowsAgentOrder {
    if !socket.is_empty() {
        WindowsAgentOrder::ExplicitPipe
    } else if ssh_auth_sock.is_some_and(|value| !value.is_empty()) {
        WindowsAgentOrder::OpenSshThenPageant
    } else {
        WindowsAgentOrder::PageantThenOpenSsh
    }
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
#[async_trait]
trait AgentBackend: Send + Sync {
    fn label(&self) -> &'static str;
    async fn authenticate(
        &self,
        session: &mut Handle<SshHandler>,
        username: &str,
        lookup_limit: Duration,
        total_limit: Duration,
    ) -> Result<(), AgentAttemptFailure>;
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
async fn reconnect_session(
    session: &mut Handle<SshHandler>,
    connector: &dyn HopConnector,
    first_label: &str,
    first_err: &str,
) -> Result<(), NetError> {
    let fresh = match connector.reconnect().await {
        Ok(handle) => handle,
        Err(error @ (NetError::HostKeyChanged(_) | NetError::HostTrust(_))) => {
            return Err(error);
        },
        Err(NetError::Connect(reason)) => {
            return Err(NetError::Connect(format!(
                "SSH reconnect failed before fallback agent after {first_label} ({first_err}): {reason}"
            )));
        },
        Err(other) => return Err(other),
    };
    let old = std::mem::replace(session, fresh);
    if !old.is_closed() {
        tokio::spawn(async move {
            super::ssh::end_connection(&old).await;
        });
    }
    Ok(())
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
async fn authenticate_with_agent_fallback(
    session: &mut Handle<SshHandler>,
    username: &str,
    first: &dyn AgentBackend,
    second: &dyn AgentBackend,
    budget: &mut Duration,
    connector: Option<&dyn HopConnector>,
) -> Result<(), NetError> {
    let lookup_limit = first_agent_lookup_budget(*budget);
    let total_limit = first_agent_total_budget(*budget);
    let started = Instant::now();
    let first_err = match first.authenticate(session, username, lookup_limit, total_limit).await {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    *budget = budget.saturating_sub(started.elapsed());
    if budget.is_zero() {
        return Err(NetError::Authentication("SSH authentication timed out".into()));
    }

    log::debug!(
        "Windows {} auth failed ({}); falling back to {}",
        first.label(),
        first_err.message,
        second.label()
    );

    let mut reconnected = false;
    if first_err.needs_reconnect(session) {
        let Some(connector) = connector else {
            return Err(NetError::Authentication(format!(
                "SSH agent failed ({}: {}; {}: SSH session closed and cannot reconnect)",
                first.label(),
                first_err.message,
                second.label(),
            )));
        };
        log::debug!(
            "Reconnecting SSH hop for {} fallback after {} closed or stalled session",
            second.label(),
            first.label()
        );
        reconnect_session(session, connector, first.label(), &first_err.message).await?;
        reconnected = true;
    }

    let started = Instant::now();
    let second_err = match second.authenticate(session, username, *budget, *budget).await {
        Ok(()) => return Ok(()),
        Err(err) => err,
    };
    *budget = budget.saturating_sub(started.elapsed());

    if let Some(connector) = connector.filter(|_| {
        !reconnected
            && first_err.tried_on_session
            && (session.is_closed() || second_err.disconnected)
            && !budget.is_zero()
    }) {
        log::debug!(
            "SSH hop disconnected during {} fallback after {} attempts; reconnecting once",
            second.label(),
            first.label()
        );
        reconnect_session(session, connector, first.label(), &first_err.message).await?;
        let retry_started = Instant::now();
        match second.authenticate(session, username, *budget, *budget).await {
            Ok(()) => return Ok(()),
            Err(retry_err) => {
                *budget = budget.saturating_sub(retry_started.elapsed());
                return Err(NetError::Authentication(format!(
                    "SSH agent failed ({}: {}; {}: {})",
                    first.label(),
                    first_err.message,
                    second.label(),
                    retry_err.message,
                )));
            },
        }
    }

    Err(NetError::Authentication(format!(
        "SSH agent failed ({}: {}; {}: {})",
        first.label(),
        first_err.message,
        second.label(),
        second_err.message,
    )))
}

#[cfg(windows)]
struct PageantAgent;

#[cfg(windows)]
#[async_trait]
impl AgentBackend for PageantAgent {
    fn label(&self) -> &'static str {
        "Pageant"
    }

    async fn authenticate(
        &self,
        session: &mut Handle<SshHandler>,
        username: &str,
        lookup_limit: Duration,
        total_limit: Duration,
    ) -> Result<(), AgentAttemptFailure> {
        try_agent_with_budget(
            || async {
                AgentClient::connect_pageant().await.map_err(|e| format!("unavailable: {e}"))
            },
            session,
            username,
            lookup_limit,
            total_limit,
        )
        .await
    }
}

#[cfg(windows)]
struct NamedPipeAgent(std::ffi::OsString);

#[cfg(windows)]
#[async_trait]
impl AgentBackend for NamedPipeAgent {
    fn label(&self) -> &'static str {
        "OpenSSH pipe"
    }

    async fn authenticate(
        &self,
        session: &mut Handle<SshHandler>,
        username: &str,
        lookup_limit: Duration,
        total_limit: Duration,
    ) -> Result<(), AgentAttemptFailure> {
        let pipe = self.0.as_os_str();
        try_agent_with_budget(
            || async {
                AgentClient::connect_named_pipe(pipe).await.map_err(|e| format!("unavailable: {e}"))
            },
            session,
            username,
            lookup_limit,
            total_limit,
        )
        .await
    }
}

#[cfg(windows)]
async fn authenticate_with_agent(
    session: &mut Handle<SshHandler>,
    username: &str,
    ssh_agent_sock_path: &str,
    budget: &mut Duration,
    connector: Option<&dyn HopConnector>,
) -> Result<(), NetError> {
    const DEFAULT_WINDOWS_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

    let ssh_auth_sock = std::env::var_os("SSH_AUTH_SOCK");
    match windows_agent_order(ssh_agent_sock_path, ssh_auth_sock.as_deref()) {
        WindowsAgentOrder::ExplicitPipe => {
            let started = Instant::now();
            let result = try_agent_with_budget(
                || async {
                    AgentClient::connect_named_pipe(ssh_agent_sock_path).await.map_err(|e| {
                        format!("SSH agent at '{ssh_agent_sock_path}' unavailable: {e}")
                    })
                },
                session,
                username,
                *budget,
                *budget,
            )
            .await
            .map_err(|err| NetError::Authentication(err.message));
            *budget = budget.saturating_sub(started.elapsed());
            result
        },
        WindowsAgentOrder::PageantThenOpenSsh => {
            let pipe = NamedPipeAgent(DEFAULT_WINDOWS_AGENT_PIPE.into());
            authenticate_with_agent_fallback(
                session,
                username,
                &PageantAgent,
                &pipe,
                budget,
                connector,
            )
            .await
        },
        WindowsAgentOrder::OpenSshThenPageant => {
            let pipe = NamedPipeAgent(
                ssh_auth_sock
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| DEFAULT_WINDOWS_AGENT_PIPE.into()),
            );
            authenticate_with_agent_fallback(
                session,
                username,
                &pipe,
                &PageantAgent,
                budget,
                connector,
            )
            .await
        },
    }
}

// ── Private key loading ──

fn load_ssh_private_key(
    path: &std::path::Path,
    passphrase: Option<&str>,
) -> Result<russh::keys::PrivateKey, String> {
    let secret = Zeroizing::new(
        std::fs::read_to_string(path).map_err(|e| format!("Cannot read SSH key file: {e}"))?,
    );
    // ssh-key 0.7 (russh 0.65) stores OpenSSH comments as raw bytes, so non-UTF-8
    // comments decode directly without rewriting the private key blob.
    russh::keys::decode_secret_key(&secret, passphrase)
        .map_err(|e| format!("SSH key decode failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use russh::keys::{key::safe_rng, Algorithm, PrivateKey};

    fn read_u32(bytes: &[u8], pos: &mut usize) -> u32 {
        let value = u32::from_be_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
        *pos += 4;
        value
    }

    fn read_ssh_string<'a>(bytes: &'a [u8], pos: &mut usize) -> &'a [u8] {
        let len = read_u32(bytes, pos) as usize;
        let value = &bytes[*pos..*pos + len];
        *pos += len;
        value
    }

    fn replace_ed25519_comment(pem: &str, raw_comment: &[u8]) -> String {
        let body: String = pem
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with("-----"))
            .collect();
        let mut bytes = base64::engine::general_purpose::STANDARD.decode(body.as_bytes()).unwrap();
        let mut pos = b"openssh-key-v1\0".len();
        for _ in 0..3 {
            read_ssh_string(&bytes, &mut pos);
        }
        assert_eq!(read_u32(&bytes, &mut pos), 1);
        read_ssh_string(&bytes, &mut pos);
        let blob_len_pos = pos;
        let blob = read_ssh_string(&bytes, &mut pos);

        let mut bpos = 8; // checkint1 + checkint2
        assert_eq!(read_ssh_string(blob, &mut bpos), b"ssh-ed25519");
        read_ssh_string(blob, &mut bpos); // public key
        read_ssh_string(blob, &mut bpos); // private key
        let mut patched = blob[..bpos].to_vec();
        patched.extend_from_slice(&(raw_comment.len() as u32).to_be_bytes());
        patched.extend_from_slice(raw_comment);
        let rem = patched.len() % 8;
        if rem != 0 {
            for b in 1..=((8 - rem) as u8) {
                patched.push(b);
            }
        }
        bytes.splice(
            blob_len_pos..pos,
            (patched.len() as u32).to_be_bytes().into_iter().chain(patched),
        );
        format!(
            "-----BEGIN OPENSSH PRIVATE KEY-----\n{}\n-----END OPENSSH PRIVATE KEY-----\n",
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    }

    #[test]
    fn loads_openssh_key_with_non_utf8_comment_padded_and_unpadded() {
        let original = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let pem = original.to_openssh(russh::keys::ssh_key::LineEnding::LF).unwrap();
        let dir = tempfile::tempdir().unwrap();

        // Cover every 8-byte block remainder (including zero-length padding).
        for len in 1..=10 {
            let mut comment = vec![b'a'; len - 1];
            comment.push(0xff);
            let bad_pem = replace_ed25519_comment(&pem, &comment);
            let path = dir.path().join(format!("id_ed25519_{len}"));
            std::fs::write(&path, &bad_pem).unwrap();
            let loaded = load_ssh_private_key(&path, None)
                .unwrap_or_else(|e| panic!("failed to load comment len {len}: {e}"));
            assert_eq!(loaded.public_key().key_data(), original.public_key().key_data());
        }
    }

    #[test]
    fn windows_agent_order_preserves_pageant_default_and_respects_overrides() {
        assert_eq!(windows_agent_order("", None), WindowsAgentOrder::PageantThenOpenSsh);
        assert_eq!(
            windows_agent_order("", Some(OsStr::new(""))),
            WindowsAgentOrder::PageantThenOpenSsh
        );
        assert_eq!(
            windows_agent_order("", Some(OsStr::new(r"\\.\pipe\custom-agent"))),
            WindowsAgentOrder::OpenSshThenPageant
        );
        assert_eq!(
            windows_agent_order(r"\\.\pipe\1password", None),
            WindowsAgentOrder::ExplicitPipe
        );
        assert_eq!(
            windows_agent_order(r"\\.\pipe\1password", Some(OsStr::new(r"\\.\pipe\other"))),
            WindowsAgentOrder::ExplicitPipe
        );
    }

    #[test]
    fn first_agent_budget_reserves_time_for_fallback() {
        assert_eq!(first_agent_lookup_budget(Duration::ZERO), Duration::ZERO);
        assert_eq!(first_agent_total_budget(Duration::ZERO), Duration::ZERO);

        for remaining in [
            Duration::from_micros(500),
            Duration::from_millis(1),
            Duration::from_millis(300),
            Duration::from_secs(1),
            Duration::from_secs(4),
            Duration::from_secs(10),
            Duration::from_secs(30),
        ] {
            let lookup = first_agent_lookup_budget(remaining);
            let total = first_agent_total_budget(remaining);
            assert!(lookup > Duration::ZERO, "lookup must be non-zero for {remaining:?}");
            assert!(lookup <= total, "lookup {lookup:?} exceeded total {total:?}");
            assert!(total <= remaining, "total {total:?} exceeded remaining {remaining:?}");
            assert!(lookup <= MAX_FIRST_AGENT_LOOKUP);
            if remaining >= Duration::from_millis(2) {
                assert!(
                    remaining.saturating_sub(total) >= remaining / 2,
                    "fallback budget too small for {remaining:?}: total={total:?}"
                );
            }
        }
        assert_eq!(first_agent_lookup_budget(Duration::from_secs(10)), Duration::from_secs(2));
        assert_eq!(first_agent_total_budget(Duration::from_secs(10)), Duration::from_secs(5));
        assert_eq!(
            first_agent_lookup_budget(Duration::from_millis(900)),
            Duration::from_millis(300)
        );
        assert_eq!(
            first_agent_total_budget(Duration::from_millis(900)),
            Duration::from_millis(450)
        );
    }

    use russh::{
        keys::{
            agent::server::{self as agent_server, Agent as ServerAgent, MessageType},
            PublicKey,
        },
        server::{self, Auth, Server},
        Channel,
    };
    use std::{
        net::SocketAddr,
        sync::atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::DuplexStream as TokioDuplex,
        net::{TcpListener, TcpStream},
        sync::mpsc,
        task::JoinHandle,
    };

    use super::super::{
        known_hosts::{HostKeyVerifier, KnownHosts},
        route::{HostPort, Route},
        ssh::SshChain,
    };

    #[derive(Clone, Copy)]
    enum MockAgentStall {
        None,
        OnRequestKeys,
        OnSign,
    }

    #[derive(Clone)]
    struct MockAgentPolicy(MockAgentStall);

    impl ServerAgent for MockAgentPolicy {
        async fn confirm_request(&self, msg: MessageType) -> bool {
            match (self.0, msg) {
                (MockAgentStall::OnRequestKeys, MessageType::RequestKeys)
                | (MockAgentStall::OnSign, MessageType::Sign) => {
                    std::future::pending::<()>().await;
                },
                _ => {},
            }
            true
        }
    }

    struct MockAgent {
        label: &'static str,
        tx: mpsc::UnboundedSender<TokioDuplex>,
        connects: Arc<AtomicUsize>,
        stall_connect: bool,
        task: JoinHandle<()>,
    }

    impl Drop for MockAgent {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    impl MockAgent {
        async fn with_keys(
            label: &'static str,
            keys: &[PrivateKey],
            stall: MockAgentStall,
        ) -> Self {
            let (tx, rx) = mpsc::unbounded_channel::<TokioDuplex>();
            let stream = futures::stream::unfold(rx, |mut rx| async {
                rx.recv().await.map(|socket| (Ok(socket), rx))
            });
            let task = tokio::spawn(async move {
                let _ = agent_server::serve(Box::pin(stream), MockAgentPolicy(stall)).await;
            });
            let (client_io, server_io) = tokio::io::duplex(16 * 1024);
            tx.send(server_io).unwrap();
            let mut admin = AgentClient::connect(client_io);
            for key in keys {
                admin.add_identity(key, &[]).await.unwrap();
            }
            Self { label, tx, connects: Arc::new(AtomicUsize::new(0)), stall_connect: false, task }
        }

        fn stalling_connect(label: &'static str) -> Self {
            let (tx, _rx) = mpsc::unbounded_channel();
            Self {
                label,
                tx,
                connects: Arc::new(AtomicUsize::new(0)),
                stall_connect: true,
                task: tokio::spawn(std::future::pending()),
            }
        }

        fn connect_count(&self) -> usize {
            self.connects.load(Ordering::SeqCst)
        }
    }

    #[async_trait]
    impl AgentBackend for MockAgent {
        fn label(&self) -> &'static str {
            self.label
        }

        async fn authenticate(
            &self,
            session: &mut Handle<SshHandler>,
            username: &str,
            lookup_limit: Duration,
            total_limit: Duration,
        ) -> Result<(), AgentAttemptFailure> {
            self.connects.fetch_add(1, Ordering::SeqCst);
            try_agent_with_budget(
                || async {
                    if self.stall_connect {
                        std::future::pending::<()>().await;
                    }
                    let (client_io, server_io) = tokio::io::duplex(16 * 1024);
                    self.tx.send(server_io).map_err(|_| "mock agent closed".to_string())?;
                    Ok(AgentClient::connect(client_io))
                },
                session,
                username,
                lookup_limit,
                total_limit,
            )
            .await
        }
    }

    struct PubkeyTestServer {
        allowed_key: Option<PublicKey>,
        password: Option<&'static str>,
        accepts: Arc<AtomicUsize>,
    }

    impl Server for PubkeyTestServer {
        type Handler = Self;

        fn new_client(&mut self, _: Option<SocketAddr>) -> Self {
            self.accepts.fetch_add(1, Ordering::SeqCst);
            Self {
                allowed_key: self.allowed_key.clone(),
                password: self.password,
                accepts: Arc::clone(&self.accepts),
            }
        }
    }

    impl server::Handler for PubkeyTestServer {
        type Error = russh::Error;

        async fn auth_password(&mut self, _: &str, password: &str) -> Result<Auth, Self::Error> {
            Ok(if self.password == Some(password) { Auth::Accept } else { Auth::reject() })
        }

        async fn auth_publickey_offered(
            &mut self,
            _: &str,
            offer: server::PublicKeyOffer<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(if self.allowed_key.as_ref() == Some(offer.public_key) {
                Auth::Accept
            } else {
                Auth::reject()
            })
        }

        async fn auth_publickey(
            &mut self,
            _: &str,
            key: server::VerifiedPublicKey<'_>,
        ) -> Result<Auth, Self::Error> {
            Ok(if self.allowed_key.as_ref() == Some(key.public_key) {
                Auth::Accept
            } else {
                Auth::reject()
            })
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
    }

    async fn start_pubkey_server(
        allowed_key: PublicKey,
        max_auth_attempts: usize,
    ) -> (u16, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let host_key = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let mut fixture = PubkeyTestServer {
            allowed_key: Some(allowed_key),
            password: None,
            accepts: Arc::clone(&accepts),
        };
        let config = Arc::new(server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::ZERO,
            max_auth_attempts,
            ..Default::default()
        });
        let task = tokio::spawn(async move {
            let _ = fixture.run_on_socket(config, &listener).await;
        });
        (port, accepts, task)
    }

    async fn start_password_jump_server(
        password: &'static str,
    ) -> (u16, Arc<AtomicUsize>, JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let host_key = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let mut fixture = PubkeyTestServer {
            allowed_key: None,
            password: Some(password),
            accepts: Arc::clone(&accepts),
        };
        let config = Arc::new(server::Config {
            keys: vec![host_key],
            auth_rejection_time: Duration::ZERO,
            ..Default::default()
        });
        let task = tokio::spawn(async move {
            let _ = fixture.run_on_socket(config, &listener).await;
        });
        (port, accepts, task)
    }

    struct CountingVerifier {
        inner: KnownHosts,
        calls: Arc<AtomicUsize>,
    }

    impl HostKeyVerifier for CountingVerifier {
        fn verify(&self, host: &HostPort, key: &PublicKey) -> Result<(), NetError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.inner.verify(host, key)
        }
    }

    struct FallbackTestAuth {
        hop_index: usize,
        jump_password: Option<&'static str>,
        first: Arc<MockAgent>,
        second: Arc<MockAgent>,
    }

    #[async_trait]
    impl AuthProvider for FallbackTestAuth {
        async fn authenticate(
            &self,
            index: usize,
            endpoint: &Endpoint,
            session: &mut Handle<SshHandler>,
        ) -> Result<(), NetError> {
            self.run(index, endpoint, session, None).await
        }

        async fn authenticate_with_reconnect(
            &self,
            index: usize,
            endpoint: &Endpoint,
            session: &mut Handle<SshHandler>,
            connector: &dyn HopConnector,
        ) -> Result<(), NetError> {
            self.run(index, endpoint, session, Some(connector)).await
        }
    }

    impl FallbackTestAuth {
        async fn run(
            &self,
            index: usize,
            endpoint: &Endpoint,
            session: &mut Handle<SshHandler>,
            connector: Option<&dyn HopConnector>,
        ) -> Result<(), NetError> {
            if index != self.hop_index {
                let password = self.jump_password.expect("jump password");
                let creds = Credentials::Password(password.to_owned().into());
                return authenticate_session(
                    session,
                    &endpoint.username,
                    &creds,
                    endpoint.timeout,
                    connector,
                )
                .await;
            }
            let mut budget = endpoint.timeout;
            if run_budgeted(&mut budget, session.authenticate_none(&endpoint.username))
                .await?
                .map_err(|e| NetError::Authentication(format!("SSH auth probe failed: {e}")))?
                .success()
            {
                return Ok(());
            }
            authenticate_with_agent_fallback(
                session,
                &endpoint.username,
                self.first.as_ref(),
                self.second.as_ref(),
                &mut budget,
                connector,
            )
            .await
        }
    }

    fn test_endpoint(port: u16, limit: Duration) -> Endpoint {
        Endpoint {
            address: HostPort::new("127.0.0.1", port),
            username: "tester".into(),
            auth_method: "agent".into(),
            auth_scope: Default::default(),
            timeout: limit,
            keepalive: Duration::from_secs(5),
            verify_host_key: true,
        }
    }

    #[tokio::test]
    async fn fallback_reconnects_after_max_auth_attempts_disconnect_during_first_or_second_agent() {
        for wrong_key_count in [3usize, 1usize] {
            let valid = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
            let wrong: Vec<PrivateKey> = (0..wrong_key_count)
                .map(|_| PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap())
                .collect();
            let (port, accepts, server_task) =
                start_pubkey_server(valid.public_key().clone(), 2).await;
            let first =
                Arc::new(MockAgent::with_keys("Pageant", &wrong, MockAgentStall::None).await);
            let second = Arc::new(
                MockAgent::with_keys("OpenSSH pipe", &[valid], MockAgentStall::None).await,
            );
            let dir = tempfile::tempdir().unwrap();
            let verify_calls = Arc::new(AtomicUsize::new(0));
            let verifier = Arc::new(CountingVerifier {
                inner: KnownHosts::new(dir.path().join("known_hosts")),
                calls: Arc::clone(&verify_calls),
            });
            let disconnects = Arc::new(AtomicUsize::new(0));
            let on_disconnect = {
                let disconnects = Arc::clone(&disconnects);
                Arc::new(move || {
                    disconnects.fetch_add(1, Ordering::SeqCst);
                })
            };
            let route =
                Route { proxy: None, hops: vec![test_endpoint(port, Duration::from_secs(4))] };
            let auth = FallbackTestAuth { hop_index: 0, jump_password: None, first, second };

            let chain = SshChain::connect(&route, verifier, &auth, Some(on_disconnect))
                .await
                .unwrap_or_else(|e| {
                    panic!("expected fallback success for {wrong_key_count} wrong keys: {e}")
                });
            assert!(!chain.session().is_closed());
            assert_eq!(accepts.load(Ordering::SeqCst), 2, "wrong_key_count={wrong_key_count}");
            assert_eq!(verify_calls.load(Ordering::SeqCst), 2, "wrong_key_count={wrong_key_count}");
            assert_eq!(
                disconnects.load(Ordering::SeqCst),
                0,
                "discarded first attempt must not fire on_disconnect (wrong_key_count={wrong_key_count})"
            );

            chain.disconnect().await;
            server_task.abort();
        }
    }

    #[tokio::test]
    async fn fallback_reconnect_enforces_host_key_verification() {
        let valid = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let wrong: Vec<PrivateKey> = (0..3)
            .map(|_| PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap())
            .collect();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let host_key_1 = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let host_key_2 = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let allowed = valid.public_key().clone();
        let accepts = Arc::new(AtomicUsize::new(0));
        let server_accepts = Arc::clone(&accepts);
        let server_task = tokio::spawn(async move {
            for key in [host_key_1, host_key_2] {
                let Ok((stream, _)) = listener.accept().await else { break };
                server_accepts.fetch_add(1, Ordering::SeqCst);
                let config = Arc::new(server::Config {
                    keys: vec![key],
                    auth_rejection_time: Duration::ZERO,
                    max_auth_attempts: 2,
                    ..Default::default()
                });
                let handler = PubkeyTestServer {
                    allowed_key: Some(allowed.clone()),
                    password: None,
                    accepts: Arc::clone(&server_accepts),
                };
                tokio::spawn(async move {
                    let _ = server::run_stream(config, stream, handler).await;
                });
            }
        });

        let first = Arc::new(MockAgent::with_keys("Pageant", &wrong, MockAgentStall::None).await);
        let second =
            Arc::new(MockAgent::with_keys("OpenSSH pipe", &[valid], MockAgentStall::None).await);
        let dir = tempfile::tempdir().unwrap();
        let verifier = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
        let route = Route { proxy: None, hops: vec![test_endpoint(port, Duration::from_secs(4))] };
        let auth = FallbackTestAuth {
            hop_index: 0,
            jump_password: None,
            first,
            second: Arc::clone(&second),
        };

        let err = match SshChain::connect(&route, verifier, &auth, None).await {
            Ok(_) => panic!("expected host key mismatch on reconnect"),
            Err(err) => err,
        };
        assert!(err.host_key_changed(), "expected HostKeyChanged, got {err:?}");
        assert_eq!(accepts.load(Ordering::SeqCst), 2);
        assert_eq!(second.connect_count(), 0, "second agent must not run after host key change");

        server_task.abort();
    }

    #[tokio::test]
    async fn fallback_reconnects_second_hop_through_existing_jump_session() {
        let valid = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let wrong: Vec<PrivateKey> = (0..3)
            .map(|_| PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap())
            .collect();
        let (jump_port, jump_accepts, jump_task) = start_password_jump_server("jump-pass").await;
        let (target_port, target_accepts, target_task) =
            start_pubkey_server(valid.public_key().clone(), 2).await;

        let first = Arc::new(MockAgent::with_keys("Pageant", &wrong, MockAgentStall::None).await);
        let second =
            Arc::new(MockAgent::with_keys("OpenSSH pipe", &[valid], MockAgentStall::None).await);
        let dir = tempfile::tempdir().unwrap();
        let verify_calls = Arc::new(AtomicUsize::new(0));
        let verifier = Arc::new(CountingVerifier {
            inner: KnownHosts::new(dir.path().join("known_hosts")),
            calls: Arc::clone(&verify_calls),
        });
        let route = Route {
            proxy: None,
            hops: vec![
                test_endpoint(jump_port, Duration::from_secs(4)),
                test_endpoint(target_port, Duration::from_secs(4)),
            ],
        };
        let auth =
            FallbackTestAuth { hop_index: 1, jump_password: Some("jump-pass"), first, second };

        let chain = SshChain::connect(&route, verifier, &auth, None).await.unwrap();
        assert_eq!(jump_accepts.load(Ordering::SeqCst), 1);
        assert_eq!(target_accepts.load(Ordering::SeqCst), 2);
        assert_eq!(verify_calls.load(Ordering::SeqCst), 3);

        chain.disconnect().await;
        jump_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn fallback_runs_when_first_agent_stalls_on_connect_or_identity_lookup() {
        for stall_connect in [false, true] {
            let valid = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
            let (port, accepts, server_task) =
                start_pubkey_server(valid.public_key().clone(), 6).await;
            let first = if stall_connect {
                Arc::new(MockAgent::stalling_connect("Pageant"))
            } else {
                Arc::new(MockAgent::with_keys("Pageant", &[], MockAgentStall::OnRequestKeys).await)
            };
            let second = Arc::new(
                MockAgent::with_keys("OpenSSH pipe", &[valid], MockAgentStall::None).await,
            );
            let dir = tempfile::tempdir().unwrap();
            let verifier = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
            let limit = Duration::from_millis(900);
            let route = Route { proxy: None, hops: vec![test_endpoint(port, limit)] };
            let auth = FallbackTestAuth { hop_index: 0, jump_password: None, first, second };

            let started = Instant::now();
            let chain =
                SshChain::connect(&route, verifier, &auth, None).await.unwrap_or_else(|e| {
                    panic!("expected fallback success (stall_connect={stall_connect}): {e}")
                });
            assert!(
                started.elapsed() < limit,
                "fallback exceeded endpoint timeout (stall_connect={stall_connect}): {:?}",
                started.elapsed()
            );
            assert_eq!(
                accepts.load(Ordering::SeqCst),
                1,
                "untouched session should be reused (stall_connect={stall_connect})"
            );

            chain.disconnect().await;
            server_task.abort();
        }
    }

    #[tokio::test]
    async fn fallback_reconnects_when_first_agent_stalls_signing() {
        let valid = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let (port, accepts, server_task) = start_pubkey_server(valid.public_key().clone(), 6).await;
        let first = Arc::new(
            MockAgent::with_keys("Pageant", std::slice::from_ref(&valid), MockAgentStall::OnSign)
                .await,
        );
        let second =
            Arc::new(MockAgent::with_keys("OpenSSH pipe", &[valid], MockAgentStall::None).await);
        let dir = tempfile::tempdir().unwrap();
        let verifier = Arc::new(KnownHosts::new(dir.path().join("known_hosts")));
        let route =
            Route { proxy: None, hops: vec![test_endpoint(port, Duration::from_millis(900))] };
        let auth = FallbackTestAuth { hop_index: 0, jump_password: None, first, second };

        let chain =
            timeout(Duration::from_secs(3), SshChain::connect(&route, verifier, &auth, None))
                .await
                .expect("fallback should finish promptly after reconnect")
                .unwrap();
        assert_eq!(accepts.load(Ordering::SeqCst), 2);

        chain.disconnect().await;
        server_task.abort();
    }
}

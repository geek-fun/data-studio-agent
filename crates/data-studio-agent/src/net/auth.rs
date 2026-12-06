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
use tokio::time::timeout;
use zeroize::Zeroizing;

use super::{route::Endpoint, ssh::SshHandler, NetError};

#[async_trait]
pub trait AuthProvider: Send + Sync {
    async fn authenticate(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
    ) -> Result<(), NetError>;
}

pub enum Credentials {
    None,
    Password(Zeroizing<String>),
    KeyFile { path: PathBuf, passphrase: Option<Zeroizing<String>> },
    Agent { socket: String },
    Unknown(String),
}

pub struct StoredAuth(pub Vec<Credentials>);

#[async_trait]
impl AuthProvider for StoredAuth {
    async fn authenticate(
        &self,
        index: usize,
        endpoint: &Endpoint,
        session: &mut Handle<SshHandler>,
    ) -> Result<(), NetError> {
        let credentials = self
            .0
            .get(index)
            .ok_or_else(|| NetError::Authentication("Missing SSH credentials".into()))?;
        timeout(
            endpoint.timeout,
            authenticate_session(session, &endpoint.username, credentials, endpoint.timeout),
        )
        .await
        .map_err(|_| NetError::Authentication("SSH authentication timed out".into()))?
        .map_err(NetError::Authentication)
    }
}

async fn authenticate_session(
    session: &mut Handle<SshHandler>,
    username: &str,
    credentials: &Credentials,
    limit: Duration,
) -> Result<(), String> {
    if session
        .authenticate_none(username)
        .await
        .map_err(|e| format!("SSH auth probe failed: {e}"))?
        .success()
    {
        return Ok(());
    }
    match credentials {
        Credentials::None => Err("SSH authentication failed: credentials required".into()),
        Credentials::Unknown(method) => Err(format!("Unknown SSH auth method: {method}")),
        Credentials::Password(password) => {
            if session
                .authenticate_password(username, password.as_str())
                .await
                .map_err(|e| e.to_string())?
                .success()
            {
                Ok(())
            } else {
                Err("Password authentication failed".into())
            }
        },
        Credentials::KeyFile { path, passphrase } => {
            let (path, passphrase) = (path.clone(), passphrase.clone());
            let key = tokio::task::spawn_blocking(move || {
                load_ssh_private_key(&path, passphrase.as_ref().map(|p| p.as_str()))
            })
            .await
            .map_err(|e| e.to_string())??;
            let hash = session.best_supported_rsa_hash().await.ok().flatten().flatten();
            if session
                .authenticate_publickey(username, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
                .await
                .map_err(|e| e.to_string())?
                .success()
            {
                Ok(())
            } else {
                Err("Public key authentication failed".into())
            }
        },
        Credentials::Agent { socket } => {
            authenticate_with_agent(session, username, socket, &limit).await
        },
    }
}

// ── SSH agent authentication ──

async fn authenticate_with_agent_inner(
    mut agent: AgentClient<
        impl tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
    >,
    session: &mut Handle<SshHandler>,
    username: &str,
    timeout: &Duration,
) -> Result<(), String> {
    let identities =
        agent.request_identities().await.map_err(|e| format!("SSH agent request failed: {}", e))?;

    if identities.is_empty() {
        return Err("SSH agent has no identities".to_string());
    }

    let hash_alg = session.best_supported_rsa_hash().await.ok().flatten().flatten();

    let auth_result = tokio::time::timeout(*timeout, async {
        for identity in &identities {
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
                Ok(_) => continue,
                Err(e) => {
                    log::debug!("SSH agent identity auth failed: {}", e);
                    continue;
                },
            }
        }
        Err("No SSH agent identity was accepted".to_string())
    })
    .await;

    match auth_result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e),
        Err(_) => Err("SSH agent auth timed out".to_string()),
    }
}

#[cfg(unix)]
async fn authenticate_with_agent(
    session: &mut Handle<SshHandler>,
    username: &str,
    ssh_agent_sock_path: &str,
    timeout: &Duration,
) -> Result<(), String> {
    let agent = if ssh_agent_sock_path.is_empty() {
        AgentClient::connect_env().await.map_err(|e| format!("SSH agent unavailable: {}", e))?
    } else {
        AgentClient::connect_uds(ssh_agent_sock_path)
            .await
            .map_err(|e| format!("SSH agent at '{}' unavailable: {}", ssh_agent_sock_path, e))?
    };

    authenticate_with_agent_inner(agent, session, username, timeout).await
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

#[cfg(windows)]
async fn try_pageant(
    session: &mut Handle<SshHandler>,
    username: &str,
    timeout: &Duration,
) -> Result<(), String> {
    let agent = AgentClient::connect_pageant().await.map_err(|e| format!("unavailable: {e}"))?;
    authenticate_with_agent_inner(agent, session, username, timeout).await
}

#[cfg(windows)]
async fn try_named_pipe(
    pipe: &OsStr,
    session: &mut Handle<SshHandler>,
    username: &str,
    timeout: &Duration,
) -> Result<(), String> {
    let agent =
        AgentClient::connect_named_pipe(pipe).await.map_err(|e| format!("unavailable: {e}"))?;
    authenticate_with_agent_inner(agent, session, username, timeout).await
}

#[cfg(windows)]
async fn authenticate_with_agent(
    session: &mut Handle<SshHandler>,
    username: &str,
    ssh_agent_sock_path: &str,
    timeout: &Duration,
) -> Result<(), String> {
    const DEFAULT_WINDOWS_AGENT_PIPE: &str = r"\\.\pipe\openssh-ssh-agent";

    let ssh_auth_sock = std::env::var_os("SSH_AUTH_SOCK");
    match windows_agent_order(ssh_agent_sock_path, ssh_auth_sock.as_deref()) {
        WindowsAgentOrder::ExplicitPipe => {
            let agent = AgentClient::connect_named_pipe(ssh_agent_sock_path)
                .await
                .map_err(|e| format!("SSH agent at '{ssh_agent_sock_path}' unavailable: {e}"))?;
            authenticate_with_agent_inner(agent, session, username, timeout).await
        },
        WindowsAgentOrder::PageantThenOpenSsh => {
            match try_pageant(session, username, timeout).await {
                Ok(()) => Ok(()),
                Err(pageant_err) => {
                    log::debug!(
                        "Windows Pageant auth failed ({pageant_err}); falling back to OpenSSH pipe"
                    );
                    try_named_pipe(
                        OsStr::new(DEFAULT_WINDOWS_AGENT_PIPE),
                        session,
                        username,
                        timeout,
                    )
                    .await
                    .map_err(|pipe_err| {
                        format!(
                            "SSH agent failed (Pageant: {pageant_err}; OpenSSH pipe: {pipe_err})"
                        )
                    })
                },
            }
        },
        WindowsAgentOrder::OpenSshThenPageant => {
            let pipe = ssh_auth_sock
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| OsStr::new(DEFAULT_WINDOWS_AGENT_PIPE));
            match try_named_pipe(pipe, session, username, timeout).await {
                Ok(()) => Ok(()),
                Err(pipe_err) => {
                    log::debug!(
                        "Windows OpenSSH pipe auth failed ({pipe_err}); falling back to Pageant"
                    );
                    try_pageant(session, username, timeout).await.map_err(|pageant_err| {
                        format!(
                            "SSH agent failed (OpenSSH pipe: {pipe_err}; Pageant: {pageant_err})"
                        )
                    })
                },
            }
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
}

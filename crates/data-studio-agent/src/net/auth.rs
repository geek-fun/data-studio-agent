//! Non-interactive SSH authentication for applications with their own credential storage.

use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use base64::Engine;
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

#[cfg(windows)]
async fn authenticate_with_agent(
    session: &mut Handle<SshHandler>,
    username: &str,
    _ssh_agent_sock_path: &str,
    timeout: &Duration,
) -> Result<(), String> {
    let agent = AgentClient::connect_pageant()
        .await
        .map_err(|e| format!("SSH agent (Pageant) unavailable: {e}"))?;

    authenticate_with_agent_inner(agent, session, username, timeout).await
}

// ── Private key loading ──

fn load_ssh_private_key(
    path: &std::path::Path,
    passphrase: Option<&str>,
) -> Result<russh::keys::PrivateKey, String> {
    let secret = Zeroizing::new(
        std::fs::read_to_string(path).map_err(|e| format!("Cannot read SSH key file: {e}"))?,
    );

    match russh::keys::decode_secret_key(&secret, passphrase) {
        Ok(key) => Ok(key),
        Err(err) if err.to_string().contains("character encoding invalid") => {
            let sanitized = Zeroizing::new(sanitize_openssh_key_comment(&secret)?);
            russh::keys::decode_secret_key(&sanitized, passphrase)
                .map_err(|e| format!("SSH key decode failed (after comment sanitization): {}", e))
        },
        Err(err) => Err(format!("SSH key decode failed: {}", err)),
    }
}

// ── OpenSSH private key comment sanitization ──

fn sanitize_openssh_key_comment(secret: &str) -> Result<String, String> {
    const OPENSSH_BEGIN: &str = "-----BEGIN OPENSSH PRIVATE KEY-----";
    const OPENSSH_END: &str = "-----END OPENSSH PRIVATE KEY-----";

    if !secret.contains(OPENSSH_BEGIN) {
        return Err("Key is not an OpenSSH format private key".to_string());
    }

    let body: String = secret.lines().filter(|line| !line.starts_with("-----")).collect();

    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(body.as_bytes())
        .map_err(|e| format!("Base64 decode failed: {}", e))?;

    strip_openssh_comment(&mut bytes)?;

    let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Ok(format!("{}\n{}\n{}\n", OPENSSH_BEGIN, encoded, OPENSSH_END))
}

fn strip_openssh_comment(bytes: &mut Vec<u8>) -> Result<(), String> {
    const AUTH_MAGIC: &[u8] = b"openssh-key-v1\0";

    if !bytes.starts_with(AUTH_MAGIC) {
        return Err("Invalid OpenSSH key header".to_string());
    }

    let mut pos = AUTH_MAGIC.len();

    let cipher_name = read_ssh_string(bytes, &mut pos)?;
    if cipher_name != b"none" {
        return Err("Cannot sanitize encrypted OpenSSH keys".to_string());
    }

    let _kdf_name = read_ssh_string(bytes, &mut pos)?;
    let _kdf_options = read_ssh_string(bytes, &mut pos)?;
    let key_count = read_u32(bytes, &mut pos)?;

    if key_count == 0 {
        return Err("No private keys found in OpenSSH key file".to_string());
    }

    for _ in 0..key_count {
        let _public_key = read_ssh_string(bytes, &mut pos)?;
        let private_blob = read_ssh_string(bytes, &mut pos)?;
        let patched = zero_out_comment_in_blob(private_blob)?;

        let blob_start = pos - private_blob.len() - 4;
        let blob_len_pos = blob_start;
        let patched_len = patched.len();
        bytes.splice(
            blob_len_pos..pos,
            (patched_len as u32).to_be_bytes().into_iter().chain(patched),
        );
        pos = blob_len_pos + 4 + patched_len;
    }

    Ok(())
}

fn zero_out_comment_in_blob(blob: &[u8]) -> Result<Vec<u8>, String> {
    let unpadded_end = blob
        .len()
        .checked_sub(find_padding_len(blob)?)
        .ok_or_else(|| "Invalid padding in private key blob".to_string())?;

    let comment_pos = find_comment_position(&blob[..unpadded_end])
        .ok_or_else(|| "Could not locate comment field in private key".to_string())?;

    let mut patched = blob.to_vec();
    patched[comment_pos..comment_pos + 4].copy_from_slice(&0u32.to_be_bytes());
    Ok(patched)
}

fn find_comment_position(bytes: &[u8]) -> Option<usize> {
    for pos in (8..bytes.len().saturating_sub(3)).rev() {
        let len_bytes = bytes.get(pos..pos + 4)?;
        let len = u32::from_be_bytes(len_bytes.try_into().ok()?) as usize;
        if pos.checked_add(4)?.checked_add(len)? == bytes.len() {
            return Some(pos);
        }
    }
    None
}

fn find_padding_len(bytes: &[u8]) -> Result<usize, String> {
    for len in (1..=16).rev() {
        if bytes.len() >= len
            && bytes[bytes.len() - len..].iter().enumerate().all(|(i, &b)| b == (i + 1) as u8)
        {
            return Ok(len);
        }
    }
    Err("Invalid private key padding".to_string())
}

fn read_ssh_string<'a>(bytes: &'a [u8], pos: &mut usize) -> Result<&'a [u8], String> {
    let len = read_u32(bytes, pos)? as usize;
    let end = pos.checked_add(len).ok_or_else(|| "Invalid SSH string length".to_string())?;
    if end > bytes.len() {
        return Err("SSH string exceeds buffer".to_string());
    }
    let value = &bytes[*pos..end];
    *pos = end;
    Ok(value)
}

fn read_u32(bytes: &[u8], pos: &mut usize) -> Result<u32, String> {
    let end = pos.checked_add(4).ok_or_else(|| "Unexpected end of SSH key data".to_string())?;
    if end > bytes.len() {
        return Err("Key data truncated".to_string());
    }
    let value = u32::from_be_bytes(bytes[*pos..end].try_into().unwrap());
    *pos = end;
    Ok(value)
}

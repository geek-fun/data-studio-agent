//! Application-local OpenSSH known_hosts with trust on first use.

use std::{
    collections::HashMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

use russh::keys::{known_hosts::known_host_keys_path, HashAlg, PublicKey};

use super::{dial::unbracket, route::HostPort, NetError};

pub trait HostKeyVerifier: Send + Sync {
    fn verify(&self, endpoint: &HostPort, key: &PublicKey) -> Result<(), NetError>;
}

static STORE_ACCESS: Mutex<()> = Mutex::new(());

#[derive(Clone)]
pub struct KnownHosts {
    path: PathBuf,
    legacy: Option<PathBuf>,
}

impl KnownHosts {
    pub fn new(path: PathBuf) -> Self {
        Self { path, legacy: None }
    }

    pub fn with_legacy(path: PathBuf, legacy: PathBuf) -> Self {
        Self { path, legacy: Some(legacy) }
    }

    pub fn fingerprint(&self, endpoint: &HostPort) -> Result<Option<String>, NetError> {
        let _guard = STORE_ACCESS.lock().unwrap();
        if let Some((_, key)) = self.keys(endpoint)?.first() {
            return Ok(Some(key.fingerprint(HashAlg::Sha256).to_string()));
        }
        Ok(self.legacy_entries()?.remove(&legacy_name(endpoint)))
    }

    pub fn unpin(&self, endpoint: &HostPort) -> Result<(), NetError> {
        let _guard = STORE_ACCESS.lock().unwrap();
        let key_lines = self.keys(endpoint)?;
        let mut legacy = self.legacy_entries()?;
        if let Some(path) = &self.legacy {
            if legacy.remove(&legacy_name(endpoint)).is_some() {
                let entries: Vec<_> = legacy
                    .into_iter()
                    .map(|(name, fingerprint)| (name, fingerprint, 0u64))
                    .collect();
                let bytes = serde_json::to_vec(&entries).map_err(trust_error)?;
                write_atomic(path, &bytes)?;
            }
        }
        if !key_lines.is_empty() {
            let original = fs::read_to_string(&self.path).map_err(trust_error)?;
            // russh counts key and blank lines, excluding comment lines.
            let mut number = 0;
            let new: String = original
                .split_inclusive('\n')
                .filter(|line| {
                    if line.starts_with('#') {
                        return true;
                    }
                    number += 1;
                    !key_lines.iter().any(|(removed, _)| *removed == number)
                })
                .collect();
            write_atomic(&self.path, new.as_bytes())?;
        }
        Ok(())
    }

    fn keys(&self, endpoint: &HostPort) -> Result<Vec<(usize, PublicKey)>, NetError> {
        // Surface permission failures before using russh's lookup helper.
        read_optional(&self.path)?;
        known_host_keys_path(unbracket(&endpoint.host), endpoint.port, &self.path)
            .map_err(trust_error)
    }

    fn legacy_entries(&self) -> Result<HashMap<String, String>, NetError> {
        let Some(path) = &self.legacy else { return Ok(HashMap::new()) };
        let Some(bytes) = read_optional(path)? else { return Ok(HashMap::new()) };
        if let Ok(entries) = serde_json::from_slice::<Vec<(String, String, u64)>>(&bytes) {
            return Ok(entries
                .into_iter()
                .map(|(name, fingerprint, _)| (name, fingerprint))
                .collect());
        }
        #[derive(serde::Deserialize)]
        struct Entry {
            fingerprint: String,
        }
        let map: HashMap<String, Entry> = serde_json::from_slice(&bytes).map_err(trust_error)?;
        Ok(map.into_iter().map(|(name, entry)| (name, entry.fingerprint)).collect())
    }
}

impl HostKeyVerifier for KnownHosts {
    fn verify(&self, endpoint: &HostPort, key: &PublicKey) -> Result<(), NetError> {
        let _guard = STORE_ACCESS.lock().unwrap();
        let keys = self.keys(endpoint)?;
        let changed = || NetError::HostKeyChanged(endpoint.to_string());
        if !keys.is_empty() {
            return if keys.iter().any(|(_, known)| known.key_data() == key.key_data()) {
                Ok(())
            } else {
                Err(changed())
            };
        }
        if let Some(legacy) = self.legacy_entries()?.get(&legacy_name(endpoint)) {
            if legacy != &key.fingerprint(HashAlg::Sha256).to_string() {
                return Err(changed());
            }
        }
        let mut data = read_optional(&self.path)?.unwrap_or_default();
        if data.last().is_some_and(|last| *last != b'\n') {
            data.push(b'\n');
        }
        let host = unbracket(&endpoint.host);
        let name = if endpoint.port == 22 {
            host.to_owned()
        } else {
            format!("[{host}]:{}", endpoint.port)
        };
        if name.bytes().any(|byte| byte.is_ascii_whitespace() || matches!(byte, b',' | b'#' | b'|'))
        {
            return Err(NetError::HostTrust("Invalid known_hosts endpoint".into()));
        }
        let mut key = key.clone();
        key.set_comment("");
        writeln!(data, "{name} {}", key.to_openssh().map_err(trust_error)?).map_err(trust_error)?;
        write_atomic(&self.path, &data)
    }
}

fn legacy_name(endpoint: &HostPort) -> String {
    format!("{}:{}", unbracket(&endpoint.host), endpoint.port)
}

fn trust_error(error: impl std::fmt::Display) -> NetError {
    NetError::HostTrust(error.to_string())
}

fn read_optional(path: &Path) -> Result<Option<Vec<u8>>, NetError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(trust_error(error)),
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), NetError> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(trust_error)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(trust_error)?;
    temp.write_all(bytes).map_err(trust_error)?;
    temp.as_file().sync_all().map_err(trust_error)?;
    temp.persist(path).map_err(trust_error)?;
    Ok(())
}

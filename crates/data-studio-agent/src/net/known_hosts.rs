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
        Ok(self
            .legacy_entries()?
            .into_iter()
            .find(|(name, _, _)| legacy_matches(name, endpoint))
            .map(|(_, fingerprint, _)| fingerprint))
    }

    pub fn unpin(&self, endpoint: &HostPort) -> Result<(), NetError> {
        let _guard = STORE_ACCESS.lock().unwrap();
        let mut legacy = self.legacy_entries()?;
        if let Some(path) = &self.legacy {
            let before = legacy.len();
            legacy.retain(|(name, _, _)| !legacy_matches(name, endpoint));
            if legacy.len() != before {
                let bytes = serde_json::to_vec(&legacy).map_err(trust_error)?;
                write_atomic(path, &bytes)?;
            }
        }
        let Some(bytes) = read_optional(&self.path)? else {
            return Ok(());
        };
        let original = String::from_utf8(bytes).map_err(trust_error)?;
        // Tolerate corrupted public keys so `unpin` can still recover the file.
        let hashed_lines: Vec<usize> =
            self.keys(endpoint).unwrap_or_default().into_iter().map(|(line, _)| line).collect();
        let target = openssh_host_pattern(endpoint);
        let mut number = 0usize;
        let mut changed = false;
        let mut updated = String::with_capacity(original.len());
        for line in original.split_inclusive('\n') {
            if line.starts_with('#') {
                updated.push_str(line);
                continue;
            }
            number += 1;
            if let Some(rewritten) = strip_host_from_line(line, &target) {
                changed = true;
                if let Some(kept) = rewritten {
                    updated.push_str(&kept);
                }
                continue;
            }
            if hashed_lines.contains(&number) {
                changed = true;
                continue;
            }
            updated.push_str(line);
        }
        if changed {
            write_atomic(&self.path, updated.as_bytes())?;
        }
        Ok(())
    }

    fn keys(&self, endpoint: &HostPort) -> Result<Vec<(usize, PublicKey)>, NetError> {
        // Surface permission failures before using russh's lookup helper.
        read_optional(&self.path)?;
        let raw_host = unbracket(&endpoint.host);
        let lower_host = raw_host.to_ascii_lowercase();
        let mut keys =
            known_host_keys_path(&lower_host, endpoint.port, &self.path).map_err(trust_error)?;
        // Match existing mixed-case entries written before host normalization.
        if keys.is_empty() && raw_host != lower_host {
            keys =
                known_host_keys_path(raw_host, endpoint.port, &self.path).map_err(trust_error)?;
        }
        Ok(keys)
    }

    fn legacy_entries(&self) -> Result<Vec<(String, String, u64)>, NetError> {
        let Some(path) = &self.legacy else { return Ok(Vec::new()) };
        let Some(bytes) = read_optional(path)? else { return Ok(Vec::new()) };
        if let Ok(entries) = serde_json::from_slice::<Vec<(String, String, u64)>>(&bytes) {
            return Ok(entries);
        }
        #[derive(serde::Deserialize)]
        struct Entry {
            fingerprint: String,
            #[serde(default)]
            added_at: u64,
        }
        let map: HashMap<String, Entry> = serde_json::from_slice(&bytes).map_err(trust_error)?;
        Ok(map.into_iter().map(|(name, entry)| (name, entry.fingerprint, entry.added_at)).collect())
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
        let legacy = self.legacy_entries()?;
        if let Some((_, pinned, _)) =
            legacy.iter().find(|(name, _, _)| legacy_matches(name, endpoint))
        {
            if pinned != &key.fingerprint(HashAlg::Sha256).to_string() {
                return Err(changed());
            }
        }
        let mut data = read_optional(&self.path)?.unwrap_or_default();
        if data.last().is_some_and(|last| *last != b'\n') {
            data.push(b'\n');
        }
        let name = openssh_host_pattern(endpoint);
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

fn openssh_host_pattern(endpoint: &HostPort) -> String {
    let host = unbracket(&endpoint.host).to_ascii_lowercase();
    if endpoint.port == 22 {
        host
    } else {
        format!("[{host}]:{}", endpoint.port)
    }
}

/// Remove `target` (case-insensitive) from a known_hosts line's host column.
/// Returns `None` if the line does not list `target`, `Some(None)` to drop the
/// whole line, or `Some(Some(rewritten))` to preserve sibling hosts on the line.
fn strip_host_from_line(line: &str, target: &str) -> Option<Option<String>> {
    let (hosts, rest) = line.split_once(' ')?;
    let patterns: Vec<&str> = hosts.split(',').collect();
    let kept: Vec<&str> =
        patterns.iter().copied().filter(|entry| !entry.eq_ignore_ascii_case(target)).collect();
    if kept.len() == patterns.len() {
        return None;
    }
    if kept.is_empty() {
        Some(None)
    } else {
        Some(Some(format!("{} {rest}", kept.join(","))))
    }
}

fn legacy_matches(stored: &str, endpoint: &HostPort) -> bool {
    let host = unbracket(&endpoint.host);
    let plain = format!("{host}:{}", endpoint.port);
    let bracketed = format!("[{host}]:{}", endpoint.port);
    stored.eq_ignore_ascii_case(&plain) || stored.eq_ignore_ascii_case(&bracketed)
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

#[cfg(test)]
mod tests {
    use super::*;
    use russh::keys::{key::safe_rng, Algorithm, PrivateKey};

    #[test]
    fn normalizes_hostname_case_preserves_siblings_and_recovers_corrupt_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("known_hosts");
        let legacy = dir.path().join("ssh_known_hosts.json");
        let key_a = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();
        let key_b = PrivateKey::random(&mut safe_rng(), Algorithm::Ed25519).unwrap();

        let store = KnownHosts::with_legacy(path.clone(), legacy.clone());
        store.verify(&HostPort::new("Bastion.Example.COM", 22), key_a.public_key()).unwrap();
        assert!(store
            .verify(&HostPort::new("bastion.example.com", 22), key_b.public_key())
            .unwrap_err()
            .host_key_changed());

        // Multi-host line: unpinning host1 keeps host2 pinned.
        let line = format!("host1,host2 {}\n", key_a.public_key().to_openssh().unwrap());
        fs::write(&path, format!("{line}corrupt.test ssh-ed25519 NOT_VALID_BASE64!!!\n")).unwrap();
        store.unpin(&HostPort::new("HOST1", 22)).unwrap();
        assert!(store.fingerprint(&HostPort::new("host1", 22)).unwrap().is_none());
        assert!(store.fingerprint(&HostPort::new("host2", 22)).unwrap().is_some());

        // Corrupted line can still be cleared by unpin.
        store.unpin(&HostPort::new("corrupt.test", 22)).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("corrupt.test"));

        // Legacy timestamps on untouched hosts are preserved.
        let legacy_data = vec![
            ("remove.test:22".to_string(), "SHA256:aaa".to_string(), 111u64),
            ("keep.test:22".to_string(), "SHA256:bbb".to_string(), 999u64),
        ];
        fs::write(&legacy, serde_json::to_vec(&legacy_data).unwrap()).unwrap();
        store.unpin(&HostPort::new("REMOVE.TEST", 22)).unwrap();
        let remaining: Vec<(String, String, u64)> =
            serde_json::from_slice(&fs::read(&legacy).unwrap()).unwrap();
        assert_eq!(remaining, vec![("keep.test:22".to_string(), "SHA256:bbb".to_string(), 999)]);
    }
}

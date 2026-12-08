use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const TOKEN_HEX_LEN: usize = 64;
pub const DISCOVERY_FILE_NAME: &str = "mcp-discovery.json";
const LEGACY_PORT_FILE_NAME: &str = "mcp-port";
const LEGACY_TOKEN_FILE_NAME: &str = "mcp-token";
pub const UNAUTHORIZED_MESSAGE: &str =
    "Unauthorized: missing or invalid MCP bridge token. Update @geek-fun/data-studio-mcp and restart your MCP client.";

#[derive(Deserialize, Serialize)]
pub struct BridgeDiscovery {
    pub port: u16,
    pub token: String,
}

/// Generate a 256-bit cryptographically random token encoded as 64 lowercase hex characters.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut out = String::with_capacity(TOKEN_HEX_LEN);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub fn is_valid_token_format(token: &str) -> bool {
    token.len() == TOKEN_HEX_LEN && token.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Compare two strings in constant time with respect to `expected`'s byte contents.
pub fn constant_time_eq(expected: &str, candidate: &str) -> bool {
    let expected = expected.as_bytes();
    let candidate = candidate.as_bytes();
    let mut diff = expected.len() ^ candidate.len();
    for (idx, &byte) in expected.iter().enumerate() {
        let other = candidate.get(idx).copied().unwrap_or(0);
        diff |= usize::from(byte ^ other);
    }
    diff == 0
}

/// Require a single `Host` header equal to `127.0.0.1:<port>` or ASCII case-insensitive
/// `localhost:<port>` to block DNS rebinding requests.
pub fn is_valid_loopback_host(hosts: &[&str], bound_port: u16) -> bool {
    let [host] = hosts else {
        return false;
    };
    let ipv4 = format!("127.0.0.1:{bound_port}");
    let localhost = format!("localhost:{bound_port}");
    *host == ipv4 || host.eq_ignore_ascii_case(&localhost)
}

pub fn extract_bearer_token(auth_header: Option<&str>) -> Option<&str> {
    auth_header?.strip_prefix("Bearer ")
}

pub fn ensure_private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn lock_discovery(dir: &Path) -> io::Result<File> {
    // Keep the lock file in place so all writers lock the same file across replacements.
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(dir.join(".mcp-discovery.lock"))?;
    lock.lock()?;
    Ok(lock)
}

/// Publish the port and token together with mode `0600` inside a `0700` directory on Unix.
/// On Windows the record inherits the app data directory's ACL.
pub fn write_discovery_file(dir: &Path, port: u16, token: &str) -> io::Result<()> {
    if port == 0 || !is_valid_token_format(token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid MCP bridge port or token format",
        ));
    }
    let contents = serde_json::to_vec(&BridgeDiscovery { port, token: token.to_owned() })?;
    ensure_private_dir(dir)?;
    let _lock = lock_discovery(dir)?;
    let temp = dir.join(format!(".{DISCOVERY_FILE_NAME}-{}", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| {
        let mut file = options.open(&temp)?;
        file.write_all(&contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, dir.join(DISCOVERY_FILE_NAME))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    } else {
        // Clear pre-upgrade split files under the lock so shutdown does not expose stale leftovers.
        let _ = fs::remove_file(dir.join(LEGACY_PORT_FILE_NAME));
        let _ = fs::remove_file(dir.join(LEGACY_TOKEN_FILE_NAME));
    }
    write_result
}

pub fn read_discovery_file(dir: &Path) -> io::Result<BridgeDiscovery> {
    let contents = fs::read(dir.join(DISCOVERY_FILE_NAME))?;
    let discovery: BridgeDiscovery = serde_json::from_slice(&contents)?;
    if discovery.port == 0 || !is_valid_token_format(&discovery.token) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid MCP bridge port or token format",
        ));
    }
    Ok(discovery)
}

/// Remove the record only if it still describes the instance being stopped or cleaned up.
pub fn clear_discovery_file(dir: &Path, port: u16, token: &str) -> io::Result<()> {
    let _lock = match lock_discovery(dir) {
        Ok(lock) => lock,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let saved = match read_discovery_file(dir) {
        Ok(saved) => saved,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    if saved.port == port && constant_time_eq(token, &saved.token) {
        fs::remove_file(dir.join(DISCOVERY_FILE_NAME))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_tokens_are_valid_and_unique() {
        let first = generate_token();
        let second = generate_token();
        assert!(is_valid_token_format(&first));
        assert!(is_valid_token_format(&second));
        assert_ne!(first, second);
        assert!(!is_valid_token_format(&first.to_uppercase()));
        assert!(!is_valid_token_format("short"));
    }

    #[test]
    fn constant_time_eq_handles_matches_mismatches_and_lengths() {
        let token = "a".repeat(64);
        assert!(constant_time_eq(&token, &token));
        assert!(!constant_time_eq(&token, &format!("{}b", "a".repeat(63))));
        assert!(!constant_time_eq(&token, &"a".repeat(63)));
        assert!(!constant_time_eq(&token, &"a".repeat(65)));
        assert!(!constant_time_eq(&token, ""));
    }

    #[test]
    fn validates_exact_loopback_host_and_port() {
        assert!(is_valid_loopback_host(&["127.0.0.1:9120"], 9120));
        assert!(is_valid_loopback_host(&["localhost:9120"], 9120));
        assert!(is_valid_loopback_host(&["LOCALHOST:9120"], 9120));

        assert!(!is_valid_loopback_host(&[], 9120));
        assert!(!is_valid_loopback_host(&["127.0.0.1:9120", "127.0.0.1:9120"], 9120));
        assert!(!is_valid_loopback_host(&["a1.rebind.test:9120"], 9120));
        assert!(!is_valid_loopback_host(&["127.0.0.1.evil.test:9120"], 9120));
        assert!(!is_valid_loopback_host(&["localhost.evil.test:9120"], 9120));
        assert!(!is_valid_loopback_host(&["127.0.0.1:9999"], 9120));
        assert!(!is_valid_loopback_host(&["127.0.0.1"], 9120));
        assert!(!is_valid_loopback_host(&["127.0.0.1:9120@evil.test"], 9120));
    }

    #[test]
    fn extracts_only_bearer_scheme() {
        assert_eq!(extract_bearer_token(Some("Bearer abc")), Some("abc"));
        assert_eq!(extract_bearer_token(Some("Basic abc")), None);
        assert_eq!(extract_bearer_token(Some("bearer abc")), None);
        assert_eq!(extract_bearer_token(None), None);
    }

    #[test]
    fn writes_private_discovery_record_and_clears_only_matching_instance() {
        let dir = std::env::temp_dir().join(format!("dsa-bridge-auth-{}", Uuid::new_v4()));
        let token_one = generate_token();
        let token_two = generate_token();

        write_discovery_file(&dir, 9120, &token_one).unwrap();
        let first = read_discovery_file(&dir).unwrap();
        assert_eq!(first.port, 9120);
        assert_eq!(first.token, token_one);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let record_mode =
                fs::metadata(dir.join(DISCOVERY_FILE_NAME)).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(record_mode, 0o600);
        }

        write_discovery_file(&dir, 9125, &token_two).unwrap();
        clear_discovery_file(&dir, first.port, &first.token).unwrap();
        let second = read_discovery_file(&dir).unwrap();
        assert_eq!(second.port, 9125);
        assert_eq!(second.token, token_two);

        clear_discovery_file(&dir, second.port, &second.token).unwrap();
        assert!(!dir.join(DISCOVERY_FILE_NAME).exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn concurrent_cleanup_keeps_the_replacement_record() {
        let dir = std::env::temp_dir().join(format!("dsa-bridge-auth-{}", Uuid::new_v4()));
        let old_token = generate_token();
        let new_token = generate_token();
        write_discovery_file(&dir, 9120, &old_token).unwrap();

        let ready = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                ready.wait();
                clear_discovery_file(&dir, 9120, &old_token).unwrap();
            });
            ready.wait();
            write_discovery_file(&dir, 9120, &new_token).unwrap();
        });

        let saved = read_discovery_file(&dir).unwrap();
        assert_eq!(saved.port, 9120);
        assert_eq!(saved.token, new_token);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_discovery_file_removes_legacy_split_files() {
        let dir = std::env::temp_dir().join(format!("dsa-bridge-legacy-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(LEGACY_PORT_FILE_NAME), "9120").unwrap();
        fs::write(dir.join(LEGACY_TOKEN_FILE_NAME), "a".repeat(64)).unwrap();

        let token = generate_token();
        write_discovery_file(&dir, 9121, &token).unwrap();
        assert!(!dir.join(LEGACY_PORT_FILE_NAME).exists());
        assert!(!dir.join(LEGACY_TOKEN_FILE_NAME).exists());
        let saved = read_discovery_file(&dir).unwrap();
        assert_eq!(saved.port, 9121);
        assert_eq!(saved.token, token);

        fs::remove_dir_all(&dir).unwrap();
    }
}

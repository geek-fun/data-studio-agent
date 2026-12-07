use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

use rand::rngs::OsRng;
use rand::RngCore;
use uuid::Uuid;

pub const TOKEN_HEX_LEN: usize = 64;
pub const TOKEN_FILE_NAME: &str = "mcp-token";
pub const PORT_FILE_NAME: &str = "mcp-port";
pub const UNAUTHORIZED_MESSAGE: &str =
    "Unauthorized: missing or invalid MCP bridge token. Update @geek-fun/data-studio-mcp and restart your MCP client.";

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

fn write_private_atomic(dir: &Path, file_name: &str, contents: &str) -> io::Result<()> {
    let temp = dir.join(format!(".{file_name}-{}", Uuid::new_v4()));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let write_result = (|| {
        let mut file = options.open(&temp)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, dir.join(file_name))
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    write_result
}

/// Atomically write `mcp-token` (mode `0600` on Unix) before `mcp-port` inside a `0700` dir.
/// On Windows, files inherit `%APPDATA%` user-profile ACLs restricted to the current user.
pub fn write_discovery_files(dir: &Path, port: u16, token: &str) -> io::Result<()> {
    ensure_private_dir(dir)?;
    write_private_atomic(dir, TOKEN_FILE_NAME, token)?;
    if let Err(err) = write_private_atomic(dir, PORT_FILE_NAME, &port.to_string()) {
        clear_discovery_files(dir, port, token);
        return Err(err);
    }
    Ok(())
}

/// Remove `mcp-token` and `mcp-port` only when they still belong to this bridge instance.
pub fn clear_discovery_files(dir: &Path, port: u16, token: &str) {
    let token_path = dir.join(TOKEN_FILE_NAME);
    if fs::read_to_string(&token_path).is_ok_and(|saved| constant_time_eq(token, saved.trim())) {
        let _ = fs::remove_file(&token_path);
        let port_path = dir.join(PORT_FILE_NAME);
        if fs::read_to_string(&port_path).is_ok_and(|saved| saved.trim().parse::<u16>() == Ok(port))
        {
            let _ = fs::remove_file(&port_path);
        }
    }
}

pub fn remove_stale_discovery_files(dir: &Path) {
    let _ = fs::remove_file(dir.join(PORT_FILE_NAME));
    let _ = fs::remove_file(dir.join(TOKEN_FILE_NAME));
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
    fn writes_private_discovery_files_and_clears_only_matching_instance() {
        let dir = std::env::temp_dir().join(format!("dsa-bridge-auth-{}", Uuid::new_v4()));
        let token_one = generate_token();
        let token_two = generate_token();

        write_discovery_files(&dir, 9120, &token_one).unwrap();
        assert_eq!(fs::read_to_string(dir.join(TOKEN_FILE_NAME)).unwrap(), token_one);
        assert_eq!(fs::read_to_string(dir.join(PORT_FILE_NAME)).unwrap(), "9120");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            let token_mode =
                fs::metadata(dir.join(TOKEN_FILE_NAME)).unwrap().permissions().mode() & 0o777;
            let port_mode =
                fs::metadata(dir.join(PORT_FILE_NAME)).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(token_mode, 0o600);
            assert_eq!(port_mode, 0o600);
        }

        // Overwrite with a newer instance; old instance cleanup must leave new files alone.
        write_discovery_files(&dir, 9125, &token_two).unwrap();
        clear_discovery_files(&dir, 9120, &token_one);
        assert_eq!(fs::read_to_string(dir.join(TOKEN_FILE_NAME)).unwrap(), token_two);
        assert_eq!(fs::read_to_string(dir.join(PORT_FILE_NAME)).unwrap(), "9125");

        clear_discovery_files(&dir, 9125, &token_two);
        assert!(!dir.join(TOKEN_FILE_NAME).exists());
        assert!(!dir.join(PORT_FILE_NAME).exists());

        write_discovery_files(&dir, 9130, &token_one).unwrap();
        remove_stale_discovery_files(&dir);
        assert!(!dir.join(TOKEN_FILE_NAME).exists());
        assert!(!dir.join(PORT_FILE_NAME).exists());

        let _ = fs::remove_dir_all(&dir);
    }
}

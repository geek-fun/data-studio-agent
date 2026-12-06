//! SSH config file (~/.ssh/config) parser and resolver.
//!
//! Parses a subset of OpenSSH client config: Host, HostName, Port, User, IdentityFile.
//! Imports explicit aliases and applies matching Host defaults. Match and Include are ignored.

use serde::{Deserialize, Serialize};

/// SSH config host entry from ~/.ssh/config parsing.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SshConfigHostEntry {
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identity_file: Option<String>,
}

/// Read ~/.ssh/config from the user's home directory.
/// Returns empty list if file doesn't exist (normal state for users without SSH config).
pub fn read_ssh_config() -> Result<Vec<SshConfigHostEntry>, String> {
    let Some(home) = std::env::home_dir() else { return Ok(Vec::new()) };
    let path = home.join(".ssh").join("config");

    match std::fs::read_to_string(&path) {
        Ok(content) => Ok(parse_ssh_config(&content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("Failed to read {}: {}", path.display(), e)),
    }
}

/// Parse SSH config file content into a list of host entries.
pub fn parse_ssh_config(content: &str) -> Vec<SshConfigHostEntry> {
    let directives: Vec<_> = content
        .lines()
        .filter_map(|line| split_directive(strip_comment(line)))
        .map(|(keyword, value)| (keyword.to_ascii_lowercase(), unquote(value)))
        .collect();
    let mut aliases = Vec::new();
    for (_, value) in directives.iter().filter(|(keyword, _)| keyword == "host") {
        for alias in value.split_whitespace().filter(|alias| !alias.contains(['*', '?', '!'])) {
            if !aliases.iter().any(|entry: &&str| entry.eq_ignore_ascii_case(alias)) {
                aliases.push(alias);
            }
        }
    }
    aliases
        .into_iter()
        .map(|alias| {
            let mut entry = SshConfigHostEntry {
                host: alias.to_owned(),
                host_name: None,
                port: None,
                user: None,
                identity_file: None,
            };
            let mut applies = true;
            for (keyword, value) in &directives {
                match keyword.as_str() {
                    "host" => applies = matches_host(alias, value),
                    "match" => applies = false,
                    "hostname" if applies && entry.host_name.is_none() => {
                        entry.host_name = Some(value.replace("%h", alias));
                    },
                    "port" if applies && entry.port.is_none() => {
                        entry.port = value.parse().ok().filter(|port| *port != 0)
                    },
                    "user" if applies && entry.user.is_none() => {
                        entry.user = Some((*value).to_owned())
                    },
                    "identityfile" if applies && entry.identity_file.is_none() => {
                        entry.identity_file =
                            Some(value.replace("%h", entry.host_name.as_deref().unwrap_or(alias)));
                    },
                    _ => {},
                }
            }
            entry
        })
        .collect()
}

/// Expand OpenSSH's home-relative identity file path.
pub fn expand_home(path: &str) -> std::path::PathBuf {
    if let Some(relative) = path.strip_prefix("~/").or_else(|| path.strip_prefix("~\\")) {
        if let Some(home) = std::env::home_dir() {
            return home.join(relative);
        }
    }
    path.into()
}

pub fn find_host(alias: &str) -> Option<SshConfigHostEntry> {
    read_ssh_config().ok()?.into_iter().find(|e| e.host.eq_ignore_ascii_case(alias))
}

fn matches_host(alias: &str, patterns: &str) -> bool {
    let mut matched = false;
    for pattern in patterns.split_whitespace() {
        if let Some(pattern) = pattern.strip_prefix('!') {
            if wildcard_match(alias, pattern) {
                return false;
            }
        } else {
            matched |= wildcard_match(alias, pattern);
        }
    }
    matched
}

fn wildcard_match(value: &str, pattern: &str) -> bool {
    let value: Vec<char> = value.chars().collect();
    let mut positions = vec![true];
    positions.resize(value.len() + 1, false);
    for pattern in pattern.chars() {
        let mut previous = positions[0];
        positions[0] &= pattern == '*';
        for (&ch, position) in value.iter().zip(positions.iter_mut().skip(1)) {
            let zero = *position;
            *position = match pattern {
                '*' => *position || previous,
                '?' => previous,
                literal => previous && literal.eq_ignore_ascii_case(&ch),
            };
            previous = if pattern == '*' { *position } else { zero };
        }
    }
    positions[value.len()]
}

fn strip_comment(line: &str) -> &str {
    let mut quoted = false;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' => escaped = true,
            '"' => quoted = !quoted,
            '#' if !quoted => return &line[..index],
            _ => {},
        }
    }
    line
}

fn unquote(value: &str) -> &str {
    value.strip_prefix('"').and_then(|v| v.strip_suffix('"')).unwrap_or(value)
}

fn split_directive(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    let i = line.find(|c: char| c.is_whitespace() || c == '=')?;
    let keyword = &line[..i];
    let value = line[i..].trim_start_matches(|c: char| c.is_whitespace() || c == '=').trim();
    if keyword.is_empty() || value.is_empty() {
        return None;
    }
    Some((keyword, value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_aliases_use_first_matching_settings_and_skip_match_blocks() {
        let entries = parse_ssh_config(
            r#"
User default-user
Host db-a db-b
  HostName %h.example.test
  IdentityFile "~/keys/team #1"
Host db-a
  Port 2222
Host db-* !db-b
  Port 2223
Match all
  Port 2999
Host *
  Port 2200
"#,
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].host_name.as_deref(), Some("db-a.example.test"));
        assert_eq!(entries[0].identity_file.as_deref(), Some("~/keys/team #1"));
        assert_eq!(entries[0].port, Some(2222));
        assert_eq!(entries[1].port, Some(2200));
        assert_eq!(entries[1].user.as_deref(), Some("default-user"));
        assert!(wildcard_match("db-abc", "db-*c"));
        assert!(wildcard_match("db-abc", "*?*c"));
        assert!(!wildcard_match("db-abc", "db-*d"));
        assert!(wildcard_match("主-a", "?-a"));
        assert!(!wildcard_match("主机-a", "?-a"));
    }
}

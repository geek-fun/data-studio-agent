# SSH Routing, Port Forwarding, and Credential Storage Architecture

Applies to [data-studio-agent](https://github.com/geek-fun/data-studio-agent) (`feature = "net"`, `v0.3.0`), AnyTerm ([PR #47](https://github.com/geek-fun/AnyTerm/pull/47)), [DocKit](https://github.com/geek-fun/dockit) ([PR #571](https://github.com/geek-fun/dockit/pull/571)), and [SqlKit](https://github.com/geek-fun/sqlkit) ([PR #234](https://github.com/geek-fun/sqlkit/pull/234), [SSH Tunnel docs](https://www.geekfun.club/docs/sqlkit/ssh-tunnel)).

## Decisions Summary

| Topic | Decision |
|---|---|
| Shared module location | Reuse `crates/data-studio-agent` with an opt-in `feature = "net"` (off by default), sharing `v*` release tags and `release-rust.yml` |
| Jump chain storage (AnyTerm) | Explicit ordered list (`route_hops`), matching DocKit, SqlKit, and `ssh -J` |
| Existing open PRs | Refactor in place on AnyTerm #47, DocKit #571, and SqlKit #234 instead of merging manual file copies |
| Host key verification | Enable TOFU by default across all three apps (pin on first connect, reject changes), with an unpin/reset flow for legitimate key rotations |
| `0.0.0.0` and dynamic proxies | Managed database tunnels (DocKit and SqlKit) fall back to `Local` port forwarding when binding `0.0.0.0`; AnyTerm user `Dynamic` rules have no fixed target and require explicit `allow_non_loopback` confirmation |
| Entitlement and downgrade | Keep saved configs intact; skip gated hops with a direct-connection warning. AnyTerm starts with `Policy::Open` and switches to `Policy::Ultimate` once account flows are complete |
| Multi-tab forwarding conflicts | Promote live AnyTerm forwards to host-scoped single instances (`HostForwards`); closing the owning tab hands off `auto_start` rules only |
| Shared profiles | Keep the existing reusable `SshProfile` model in DocKit and SqlKit (SSH bastions); defer manual HTTP and SOCKS5 proxy server profiles to Phase 2 |
| Credential storage migration | Keep existing app storage backends during the network refactor; handle vault recovery, envelope encryption, keyless-OS initialization, and migrating DocKit and SqlKit off `.store.dat` in separate PRs |

## 1. Requirements and Scope

### 1.1 Phase 1 Requirements

- AnyTerm (SSH terminal):
  - Connect through single-hop or multi-hop jump chains, authenticating and verifying host keys at each hop.
  - Route hop 0 through the OS HTTP CONNECT proxy when configured.
  - Persist per-host local (`-L`), remote (`-R`), and dynamic (`-D`: SOCKS5, HTTP CONNECT, or dual-protocol) forwarding rules with optional `auto_start` restore, live listening port, byte counts, and error state.
  - Open multiple terminal tabs to the same host without fixed-port `auto_start` collisions; hand off `auto_start` rules when the owning tab closes.
  - Parse `~/.ssh/config` and import explicit host aliases.
- DocKit (NoSQL client):
  - Reach Elasticsearch, OpenSearch, EasySearch, MongoDB, and DynamoDB (including DynamoDB Local) behind bastions or private networks.
  - Reuse shared `SshProfile` records in ordered multi-hop chains with optional OS HTTP CONNECT proxy as hop 0.
  - Route HTTPS and `mongodb://` traffic through a local dual-protocol dynamic proxy so drivers keep the real hostname for TLS SNI and certificate checks; use local port forwarding for plain HTTP (DynamoDB Local) and `0.0.0.0` LAN exposure.
  - Share one persistent tunnel pool across `fetch_api`, `invoke_capability`, and Data Studio Agent tools, with keepalive, idle health pings, and exponential-backoff reconnects.
- SqlKit (SQL client):
  - Reach networked SQL engines behind bastions or private networks; open file-based databases (SQLite, SQLCipher, DuckDB) directly and skip routing.
  - Reuse shared `SshProfile` records in ordered multi-hop chains, keeping compatibility with legacy flat inline `sshTunnel` configs, OS proxy hop 0, keepalive, and reconnects.
  - Reuse one active tunnel across connections that share the same hop order and target.

### 1.2 Phase 2 Scope (Reserved Interfaces and Enum Values)

- Manually saved reusable HTTP CONNECT and SOCKS5 proxy server profiles (URL, port, optional credentials), including standalone proxy routes with no SSH hop.
- HTTP polling tunnels for restricted networks that have neither SSH nor VPN and only expose an internal web server, added as a hop-0 `Dialer` implementation.
- Standalone background forwarding tunnels independent of open terminal tabs (equivalent to `ssh -N`) with a global tunnel management view.
- Shared credential vault upgrades (keyless-OS initialization, envelope encryption, recovery keys, and moving DocKit and SqlKit off `.store.dat`).
- Cross-app endpoint sync and import.

## 2. Unified Concept Model

All three applications use four distinct concepts so outbound proxy hops and inbound proxy listeners never share the same role. The word "tunnel" stays only as user-facing shorthand in the database clients.

| Concept | Question answered | AnyTerm | DocKit | SqlKit |
|---|---|---|---|---|
| Endpoint | Who to reach, how to authenticate, which host key to trust | Saved `Host` | `SshProfile` (`.store.dat`) | `SshProfile` (`.store.dat`) |
| Route | How to get there (ordered outbound path) | `route_hops`: `[Proxy?] -> SshHop* -> host` | Ordered `transport_layers` + OS proxy hop 0 | Ordered `transport_layers` + OS proxy hop 0 |
| Forward | What listener to expose (inbound bridge) | User rules: `Local` / `Remote` / `Dynamic` | Managed `Dynamic` (dual-protocol for SNI) or `Local` | Managed `Local` (or `Dynamic`) |
| Runtime | Who owns live connections, how they reuse and close | Host-scoped single-instance forwards + session pool | Persistent `TunnelPool` (shared by 3 entry points) | Persistent `TunnelPool` |

> [!IMPORTANT]
> An "SSH tunnel" in a database client is a `Route` paired with a managed `Forward`. DocKit uses dual-protocol `Dynamic` on loopback for HTTPS (Elasticsearch, OpenSearch, AWS DynamoDB) and `mongodb://` (MongoDB). Plain HTTP targets (DynamoDB Local, where the AWS SDK sends origin-form HTTP requests, not `CONNECT`), `0.0.0.0` LAN listeners, and SQL drivers without proxy support use managed `Local` (`127.0.0.1:<ephemeral> -> target`).

```mermaid
flowchart LR
  subgraph Route["Route (outbound path)"]
    P["ProxyHop (optional hop 0)"] --> J1["SshHop 1"] --> J2["SshHop N"] --> T["Target (SSH host / DB)"]
  end
  Route --> PTY["AnyTerm: PTY / SFTP"]
  Route --> F["Forward (Local / Remote / Dynamic)"]
  F --> USR["AnyTerm: user forwarding rules"]
  F --> DK["DocKit: fetch_api / capability / agent"]
  F --> SK["SqlKit: SQL drivers"]
```

## 3. Prior Baseline and Defects Addressed

Before extraction into `data-studio-agent`, the three repositories carried 10,438 lines of duplicated SSH code (`russh = "0.65"`, `fast-socks5 = "1.0"`, `base64 = "0.23"`):

| Repository | Prior paths | Lines |
|---|---|---|
| DocKit | `src-tauri/src/ssh/*.rs` + `common/ssh_bridge.rs` | 4,193 |
| SqlKit | `src-tauri/src/ssh/*.rs` + `common/ssh_bridge.rs` | 4,328 |
| AnyTerm PR #47 (initial) | `src-tauri/src/ssh/*.rs` (1,235) + `port_forwarding.rs` (392) + `forwarding_tests.rs` (290) | 1,917 |

Defects eliminated by the shared rewrite:

- Manual file drift: `ssh_config.rs` (356 lines) and `transport.rs` (129 lines) matched byte-for-byte between DocKit and SqlKit, while `http_proxy.rs` (527 vs 536 lines) and `socks5.rs` (361 vs 363 lines) had already diverged in AnyTerm PR #47 (for example, IPv6 bracket stripping).
- Divergent host-key checking: AnyTerm enabled TOFU by default (`known_hosts`); SqlKit added `known_hosts.rs` (169 lines, `ssh_known_hosts.json`) with `verify_host_key` off by default; DocKit logged a warning when `verify_host_key` was `true` and still returned `Ok(true)`.
- Intermediate loopback ports and TOCTOU races: DocKit and SqlKit's `start_chain` used `portpicker::pick_unused_port()` to bind a local TCP port on `127.0.0.1` for each intermediate hop, risking port-bind races and exposing intermediate hops to other local processes. The shared layer chains hops in memory over `direct-tcpip` using `russh::client::connect_stream` and binds port `0` directly via `TcpListener::bind`.
- Tunnel reuse key collisions: `ssh_bridge.rs::tunnel_key()` sorted `profileIds`, making `[A, B]` and `[B, A]` collide on the same cached tunnel, and looked up `auth_method` (snake_case) while the frontend sent `authMethod` (camelCase).
- Coupled bind address and mode: `effective_tunnel_mode` overloaded `expose_lan` and added a `force_port_forward` flag to pick between `Local` and `Dynamic`.
- Mixed proxy directions and loose rule types: `http_proxy.rs` combined outbound client handshakes with the inbound `CONNECT` server, and `Rule { mode, target: Option }` allowed invalid combinations.
- Divergent `jump_host_id` chain model: DocKit and SqlKit always stored ordered lists. `jump_host_id` appeared only in the first version of AnyTerm PR #47 (commit `3cda5f0`) due to singular phrasing in AnyTerm issue #35. Because AnyTerm `master` had neither `src-tauri/src/ssh/` nor `jump_host_id` (only an unused `forwarding_rules` table), switching directly to `route_hops` needs no user migration.
- Tab-scoped forwarding conflicts and split entitlement rules: AnyTerm's initial `SessionTunnels` lived per tab, causing `auto_start` fixed-port collisions on a second tab to the same host. Entitlement checks varied across repos between skipping hops on free plans and hard-failing.

## 4. Network and Routing Design Details

### 4.1 Explicit Ordered Routes (`route_hops`)

A `Host` referenced as a jump hop contributes only its endpoint and authentication details; it does not inherit its own route. Editing hop `B` affects only `B` itself, one `B` record can serve both `A -> B -> T1` and `C -> B -> T2`, and hop-0 proxies attach per route. Bulk editing is handled in the UI with a "Copy hops from this host" action, with named route templates deferred until needed.

DocKit and SqlKit map `transport_layers` directly onto `Route`, keeping legacy flat `sshTunnel` expansion compatible.

### 4.2 Host Key Verification (Default TOFU)

- First connections record the server public key into an application-owned OpenSSH `known_hosts` file without modifying `~/.ssh/known_hosts`.
- Subsequent connections reject mismatched keys with `NetError::HostKeyChanged` (`HOST_KEY_CHANGED`) before authentication starts.
- Verification runs inside `tokio::task::spawn_blocking` so file reads and `sync_all()` do not stall async worker threads.
- Hostnames are normalized to lowercase on write and lookup (with fallback matching for pre-existing mixed-case entries).
- All three apps expose `unpin` to clear or replace a stored pin after server rebuilds or container resets. `unpin` edits comma-separated multi-host lines without dropping sibling hosts, clears corrupted lines without failing on key parsing, and preserves `added_at` timestamps for untouched entries in legacy `ssh_known_hosts.json` files.
- Verification sits behind the `HostKeyVerifier` trait so interactive first-connect prompts can be plugged in later without changing the transport layer.

### 4.3 Entitlement and Downgrade Behavior

- Saved route and forwarding configurations are never deleted or altered on plan downgrade.
- Without Ultimate access, connections skip gated proxy and SSH jump hops and connect directly to the target with an explicit warning in the initiating view (not color alone). `auto_start` forwarding rules are skipped and labeled as requiring Ultimate. Manual forward starts and standalone SSH tunnel tests are denied inline with an upgrade prompt.
- Each app centralizes this check in a single `entitlement::gate(app, feature)`. AnyTerm defaults to `Policy::Open` until account flows finish, then flips to `Policy::Ultimate` in one place. The shared `net` module carries no account logic and takes `allowed: FeatureSet`.

> [!WARNING]
> Skipping jump hops sends traffic along a different network path, which can reach another machine sharing the same private IP or hostname on the local network. The UI must state clearly that jump hops were bypassed; if the host key was previously pinned, TOFU rejects mismatched keys before sending credentials.

### 4.4 Host-Scoped Forwarding in AnyTerm

Live forwarding instances live at host scope (`HostForwards`, keyed by `rule_id`) instead of tab scope, serialized under `RuleChanges`:

| Scenario | Behavior |
|---|---|
| Tab 2 restores an `auto_start` rule already active in Tab 1 | Skip without error; show "Running in Tab 1" with live port and bytes |
| Tab 2 manually starts a rule active elsewhere | Return `FORWARD_RULE_RUNNING_ELSEWHERE` with owner metadata; UI offers switch-to-tab or move-here (stop then start) |
| Any tab stops the rule | Stop the host-scoped listener and update all tabs for that host |
| Owning tab closes | Hand off `auto_start` rules to the next open session for the same host; stop manually started rules |
| `bind_port = 0` (ephemeral port) | Keep the same single-instance semantics |

### 4.5 Non-Loopback Binding (`0.0.0.0`) and Forwarding Mode

The shared `net` module keeps `listen: SocketAddr` separate from `ForwardSpec` and performs no implicit mode switches. Selection rules live in each app adapter:

- DocKit and SqlKit managed tunnels select `ForwardSpec::Local` for plain HTTP targets (DynamoDB Local), drivers without proxy support, and LAN exposure (`0.0.0.0`), avoiding an unauthenticated open `Dynamic` proxy on the LAN. Supported loopback connections use `ForwardSpec::Dynamic`.
- AnyTerm user `Dynamic` rules have no fixed destination and cannot fall back to `Local`; binding non-loopback continues to require explicit `allow_non_loopback` confirmation. Remote non-loopback binds display a separate note about server-side `GatewayPorts`.

### 4.6 Shared `SshProfile` vs. Phase 2 Manual Proxy Profiles

DocKit and SqlKit already share `SshProfile` entries (`sshProfiles` in `.store.dat`) across multiple connections, but those entries only model SSH bastions. `TransportLayerConfig` currently has only the `Ssh` variant, and outbound proxies use a `use_system_proxy: bool` toggle resolved from the OS at connect time (unpersisted, `http://` CONNECT only).

- Phase 1 keeps the existing `SshProfile` sharing workflow intact.
- When Phase 2 adds saved SOCKS5 and HTTP CONNECT proxy servers:
  - DocKit and SqlKit extend the existing shared profile list with a `type` discriminator (`ssh`, `socks5`, `http_connect`) matching `TransportLayerConfig`'s `#[serde(tag = "type")]`, avoiding a separate management page.
  - AnyTerm keeps `proxy_profiles` in its own table because its SSH jump hops reuse the terminal `hosts` table, and standalone proxies cannot open a shell.

## 5. Credential Storage and OS Keychain Compatibility

### 5.1 Two-Layer Model (AnyTerm)

AnyTerm splits encrypted credential storage between an `iota_stronghold` snapshot and the OS keychain (`src-tauri/src/secrets/mod.rs`, client name `b"geekfun-credentials"`):

```text
SQLite (anyterm.db)  --UUID reference (SecretRef)-->  Stronghold snapshot (encrypted)
                                                         ^
  Standard mode: 1 random 32-byte key in OS Keychain ----+ unlock
  Hardened mode: passphrase (>=12 chars) via Argon2 -----+ (clears stored keychain key)
```

- Stronghold stores encrypted snapshots of `Password`, `SshKey`, `KeyPassphrase`, and `OtpSeed` values. SQLite and the frontend hold only `SecretRef` (UUID and kind).
- OS Keychain (`keyring = "3.6.3"`):
  - In `Standard` mode, stores a single 32-byte vault key (`credential-vault-key`) loaded by `auto_unlock()`. Storing one key avoids per-entry limits, large private-key blobs, and repeated macOS authorization prompts after signing updates.
  - In `Hardened` mode, derives the key from a passphrase (at least 12 characters) with Argon2, removes the keychain entry (with retry on cleanup failure), and enables manual `lock()` plus a 5-minute idle timeout (`IDLE_TIMEOUT`).
  - Also stores two standalone app-level items outside vault lock state: the account session (`account.rs`) and AI provider API key (`agent_provider.rs`).

### 5.2 `keyring` Platform Compatibility

Enabled features: `apple-native`, `windows-native`, `sync-secret-service`, `crypto-rust`, `vendored`.

| Platform | Backend API | Minimum OS support | Common limits and failure modes |
|---|---|---|---|
| macOS | `Security.framework` (Keychain Services) | macOS 10.6+ (all Tauri 2 targets) | Prompts after certificate changes; login keychain locked in headless SSH sessions |
| Windows | Win32 Credential Manager (`CredReadW` / `CredWriteW`) | Windows XP / Vista+ (Windows 7/10/11 desktop) | Hard entry limit `CRED_MAX_CREDENTIAL_BLOB_SIZE = 2560` bytes (safe for a 32-byte key; watch long JSON/token entries); unavailable in services without user profile, WinPE, or restricted domain policies |
| Linux | D-Bus `org.freedesktop.secrets` via pure-Rust `zbus` (no OpenSSL dependency) | Independent of kernel version; requires a running, unlocked Secret Service daemon | Depends on desktop environment and sandbox permissions |

Linux specifics:

- Works out of the box on GNOME (`gnome-keyring-daemon`, though OS auto-login leaves the login keyring locked until first unlock), KDE Plasma starting with KDE Frameworks 5.97 (August 2022, when KWallet added native `org.freedesktop.secrets` support), KeePassXC with Secret Service integration enabled, and XFCE / Cinnamon / MATE images that start `gnome-keyring`.
- Commonly unavailable on window managers without a started daemon (i3, Sway, Hyprland, dwm), older KDE releases (Frameworks < 5.97) without `gnome-keyring`, WSL / WSLg, Docker containers, headless servers, SSH-forwarded sessions, and Flatpak / Snap sandboxes without `org.freedesktop.secrets` access.
- `keyring`'s `linux-native` (`keyutils`) backend does not require D-Bus, but drops keys on reboot and cannot persist a Stronghold master key.

### 5.3 Current Gaps and Unsupported-OS Fallbacks

Three issues in AnyTerm affect users without a working keychain or with deleted entries:

1. New vaults default to `Mode::Standard`. Without Secret Service, `auto_unlock()` fails with `VAULT_KEYCHAIN_UNAVAILABLE`, while `change_mode()` calls `require_unlocked()` first, blocking direct initialization into `Hardened` mode.
2. `account.rs` and `agent_provider.rs` call `keyring` directly instead of routing through Stronghold.
3. `secrets/mod.rs` collapses `Ok(None)` (`NoEntry`, deleted item) and `Err(_)` (locked keychain, missing daemon, or user denial) into the same `VAULT_KEYCHAIN_UNAVAILABLE` error.

Planned vault PR fallback order (shared across all three apps):

1. Allow direct initialization into `Hardened` mode (passphrase + Argon2) when `VAULT_KEYCHAIN_UNAVAILABLE` occurs with no existing snapshot, and move login tokens and AI API keys into Stronghold (or fall back to Stronghold when no keychain is available).
2. Surface specific errors distinguishing deleted entry (`NoEntry`), missing `org.freedesktop.secrets`, locked keychain, canceled permission prompt, and Windows payloads over 2,560 bytes. Locked or denied states ask the user to unlock and retry without suggesting a vault reset. Missing Linux daemons point users to `gnome-keyring`, KWallet 5.97+, or passphrase mode.
3. Allow an unpersisted session mode (prompt per connection or use `ssh-agent`) when neither a keychain nor a passphrase is wanted.
4. Keep any local `0600` key file fallback (for headless Linux or containers) behind an explicit opt-in toggle warning that other processes under the same OS user can read it. Never fall back silently.

### 5.4 Key Loss Prevention, Recovery Keys, and Vault Reset

AnyTerm currently uses single-slot direct encryption with no recovery key, encrypted backup export, or vault reset flow. Deleting the OS keychain entry (`credential-vault-key`), resetting the login keychain, forgetting a `Hardened` passphrase, or copying an app data directory without its keychain makes the snapshot permanently unreadable. DocKit and SqlKit require these recovery paths before migrating credentials off `.store.dat`.

| Failure scenario | Recovery path | Trigger timing |
|---|---|---|
| Missing or corrupt keychain entry, or forgotten `Hardened` passphrase (snapshot still exists) | Recovery Key: grouped Base32 string displayed once at creation (copy, print, or save via file dialog) | 1. Prompt when saving the first credential (not on initial empty app launch); allow "Later" with a reminder in Settings until saved. 2. Prompt right after DocKit / SqlKit migrate existing `.store.dat` entries (keep rollback until verified readable). 3. Require confirmation checkbox when enabling `Hardened` or initializing keyless passphrase mode. |
| New machine, OS reinstall, or disk loss (snapshot and key both lost) | Encrypted backup archive bundling connections, routes, forwarding rules, and credentials under a separate export password (AnyTerm #36) | Manual export under Settings / Backup and Restore |
| Both keychain and recovery key lost | Reset Vault: discard the unreadable snapshot and create an empty vault while keeping all host and database addresses, ports, routes, forwarding rules, and history; mark credentials for re-entry | Last-resort option inside the recovery wizard (with confirmation) only when `NoEntry` is confirmed and a snapshot file exists |

Internal envelope encryption (hidden from UI):

```text
Stronghold snapshot  <-- single random 32-byte DEK
                            ^
   +------------------------+------------------------+
Slot 1 (Standard)     Slot 2 (Hardened)     Slot 3 (Recovery Key, optional)
OS Keychain KEK       Argon2(passphrase)    HKDF/Argon2(recovery key)
```

- Never expose DEK, KEK, or Slot labels in the UI. Users see only their daily unlock method (automatic keychain or passphrase) and an optional backup recovery key, plus a clear distinction: a recovery key contains no data and only unlocks local credentials; an encrypted backup contains connections and passwords for moving machines.
- Under single-slot encryption, switching between `Standard` and `Hardened` or changing a passphrase rotates the snapshot key and invalidates any previously exported raw key. With envelope encryption, unlock changes rewrite only Slot 1 or Slot 2, leaving a saved recovery key valid.
- When `NoEntry` is detected alongside an existing snapshot, the recovery wizard uses the recovery key to unwrap the DEK, writes a fresh Slot 1 back to the OS keychain (or sets a new passphrase), and restores all stored credentials.
- If a recovery key may have leaked, regenerating it replaces Slot 3 (or rotates the DEK and rewrites the snapshot if the snapshot itself may have leaked).
- Display the recovery key once, never store it in plaintext (keep only creation timestamp and short key ID), clear UI and memory copies on close, and never write it to logs or crash reports.
- Export through the OS Save As dialog (do not drop silently into Downloads) with `0600` permissions on Unix. Include the app name (AnyTerm / DocKit / SqlKit), Vault ID, short key ID, creation timestamp, and a warning not to store the file beside the database or snapshot in the same cloud drive folder.
- Label the OS keychain entry clearly so users do not mistake it for disposable cache data.

DocKit and SqlKit do not currently depend on `iota_stronghold` or `keyring` and still keep credentials in `.store.dat`. Migrating them onto the shared `geekfun-credentials` vault follows in dedicated PRs outside the network refactor.

## 6. Shared `data_studio_agent::net` Module

### 6.1 Crate Feature and Dependencies

`crates/data-studio-agent/Cargo.toml` (`v0.3.0`) exposes an optional `net` feature (excluded from `default = ["sqlite-storage"]`). Consuming apps pin:

```toml
data-studio-agent = { git = "https://github.com/geek-fun/data-studio-agent.git", tag = "v0.3.0", features = ["net"] }
```

`net` does not depend on `reqwest` (`data-studio-agent` uses `0.12`, while DocKit and SqlKit use `0.13`) and does not enable `tokio/rt-multi-thread`. All optional dependencies (`base64`, `fast-socks5`, `http`, `httparse`, `hyper-util`, `log`, `percent-encoding`, `russh`, `system-configuration` on macOS, `tempfile`, `url`, `zeroize`) stay compiled out when `net` is off.

> [!NOTE]
> `data-studio-agent` is a public Apache-2.0 repository, so shared networking code placed here is open source.

| Capability | Library / approach |
|---|---|
| SSH-2, multi-hop, forwarding | `russh = "0.65"` (re-exported via `pub use russh;`), in-memory chaining via `client::connect_stream` |
| OpenSSH private keys | `ssh-key 0.7` (via `russh`), natively decodes raw non-UTF-8 comments without rewriting key blobs |
| SOCKS5 server and client | `fast-socks5 = "1.0"` |
| HTTP CONNECT parsing | `httparse = "1"` + `http = "1"`, split into separate outbound client and inbound server files |
| URL and Basic auth encoding | `url = "2"`, `percent-encoding = "2"`, `base64 = "0.23"`, `zeroize = "1"` |
| Ephemeral ports | `TcpListener::bind` on port `0` followed by `local_addr()` (no `portpicker` race) |
| OS system proxy detection | `hyper-util` `Matcher::from_system()` + macOS `SCDynamicStore` `ExceptionsList` check |

### 6.2 Module Layout and Core Types

`crates/data-studio-agent/src/net/` has no dependency on Tauri, SQLite, `.store.dat`, credential vaults, or account state:

```text
crates/data-studio-agent/src/net/
  mod.rs          pub use russh; NetError; DuplexStream
  route.rs        HostPort, Endpoint, AuthScope, ProxyHop, Hop, Route, FeatureSet, plan_route, RouteFingerprint
  dial.rs         Dialer trait (Direct, HttpConnectClient, AuthorizedHttpConnectClient, Socks5Client, SshDialer), PrefixedStream, read_head, authority
  http_client.rs  Outbound HTTP CONNECT handshake (Basic auth, password-only, precomputed auth, Zeroizing, TCP_NODELAY)
  http_connect.rs Inbound HTTP CONNECT handler (10s handshake timeout, rejects userinfo with 400)
  socks5.rs       Inbound SOCKS5 handler (10s handshake timeout, rejects BIND / UDP ASSOCIATE)
  proxy.rs        system_proxy_for (redacted URI) and resolve_system_proxy (preserves Basic auth header + macOS ExceptionsList validation)
  ssh.rs          SshHandler, connect_hop, SshChain (in-memory multi-hop, spawn_blocking host-key check), route_dialer
  auth.rs         AuthProvider and HopConnector traits, Credentials, StoredAuth (Unix UDS, Windows Pageant/named pipe auth fallback with reconnect)
  known_hosts.rs  HostKeyVerifier trait, KnownHosts TOFU store (case normalization, multi-host/corrupt unpin, legacy JSON support)
  ssh_config.rs   ~/.ssh/config parser (Host, HostName, Port, User, IdentityFile), expand_home, char-based wildcard_match
  forward.rs      DynamicProtocol, ForwardSpec, RemoteRoutes (fixed-port pre-registration), RunningTunnel, AtomicU64 byte counters, transient accept backoff
  pool.rs         SessionPool and TunnelPool (scoped route reuse, disconnect-triggered reconnects, atomic owner commit)
```

Core abstractions:

```rust
#[async_trait]
pub trait Dialer: Send + Sync {
    async fn dial(&self, host: &str, port: u16) -> Result<Box<dyn DuplexStream>, NetError>;
}

// Route folded into a Dialer chain:
// Direct -> ProxyClient(hop 0, optional) -> SshDialer(hop 1) -> ... -> SshDialer(hop N) -> Target

pub enum DynamicProtocol { Socks5, HttpConnect, Both }

pub enum ForwardSpec {
    Local   { listen: SocketAddr, target: HostPort },
    Remote  { remote_listen: HostPort, local_target: HostPort },
    Dynamic { listen: SocketAddr, protocol: DynamicProtocol },
}
```

Runtime invariants:

- `Local` and `Dynamic` accept any `Arc<dyn Dialer>`, supporting standalone proxy routes as well as SSH chains.
- `Remote` binds to `Handle<SshHandler>` and `RemoteRoutes`, pre-registering fixed ports before awaiting `tcpip_forward` to prevent registration races and duplicate-port overwrites. If `tcpip_forward` times out after 10 seconds, `start_remote` disconnects the SSH session because server-side bind state is ambiguous.
- `DynamicProtocol::Both` dispatches on `socket.peek` (`0x05` for SOCKS5, `b'C'` for HTTP CONNECT). Both protocols enforce a 10-second handshake timeout before `copy_bidirectional`.
- `RouteFingerprint` preserves hop order and includes proxy settings, auth method, `AuthScope`, target, and `ForwardSpec`. Routes with default/unscoped `AuthScope` are never shared across callers in `SessionPool` or `TunnelPool`.
- `TunnelPool` keeps local listeners bound while `maintain()` reconnects (woken immediately by `on_disconnect`, backoff 5s to 60s, max 10 attempts, stopping on `HostKeyChanged`). Failed or superseded `start()` calls leave any existing lease for that owner untouched.
- Legacy SHA-1 KEX/MAC fallbacks (`DH_G14_SHA1`, `HMAC_SHA1_ETM`, `HMAC_SHA1`) remain listed after modern defaults for compatibility with older servers.

Application adapter responsibilities:

- AnyTerm: SQLite storage + Stronghold vault, interactive `ssh_auth` prompts, host-scoped `HostForwards`, PTY / SFTP sessions, `entitlement::gate` (initially `Policy::Open`).
- DocKit: `ConnectionResolver` (stripping ES `http://` / `https://`, parsing DynamoDB `endpointUrl`), thin bridges for `fetch_api` / `invoke_capability` / agent tools, managed mode choice (`0.0.0.0` or plain HTTP falling back to `Local`).
- SqlKit: skipping routes for file-based engines, `sshProfiles` expansion and legacy inline `sshTunnel` compatibility, `ssh_known_hosts.json` legacy pin support, SQL driver `Local` port rewriting.

## 7. AnyTerm Data Model and UI Boundary

### 7.1 SQLite (`storage.rs`)

```sql
CREATE TABLE route_hops (
  owner_id  TEXT NOT NULL REFERENCES hosts(id) ON DELETE CASCADE,
  position  INTEGER NOT NULL,
  hop_kind  TEXT NOT NULL CHECK (hop_kind IN ('ssh_host', 'proxy_system', 'proxy_profile')),
  ref_id    TEXT,
  PRIMARY KEY (owner_id, position)
);
CREATE INDEX route_hops_ref ON route_hops(hop_kind, ref_id);

-- Existing forwarding_rules columns extended with:
-- kind: 'local' | 'remote' | 'dynamic'
-- protocol: NULL | 'socks5' | 'http_connect' | 'both' (dynamic only)
-- auto_start INTEGER NOT NULL DEFAULT 0
-- allow_non_loopback INTEGER NOT NULL DEFAULT 0
```

- Deleting a `Host` checks `route_hops` references and returns `SSH_JUMP_IN_USE` when referenced.
- Saving a route rejects self-references. Transitive cycle checks are unnecessary because jump hops do not inherit their own routes.
- `proxy_profiles` is deferred to Phase 2 while `hop_kind` reserves `'proxy_profile'`.

### 7.2 Host Editor Tabs and Terminology

The AnyTerm host editor separates concerns into three tabs:

1. Connection: host, port, user, auth, host-key fingerprint status (including clear/unpin and `~/.ssh/config` import).
2. Route: ordered jump-host list (drag-and-drop and keyboard reorder, "Copy hops from this host" helper), system proxy hop 0 toggle, live path preview `A -> B -> Host`, and hop-by-hop connection test reporting which hop failed.
3. Port Forwarding: rules for Local, Remote, and Dynamic (SOCKS5, HTTP CONNECT, Dual) forwarding, showing listening port, bytes, errors, and owning tab; remote non-loopback binds note `GatewayPorts`.

| English | Chinese | Code |
|---|---|---|
| Jump host | 跳板机 | `Hop::SshHost` |
| Proxy (outbound) | 代理（出站） | `Hop::Proxy` / `ProxyHop` |
| Route | 路由 | `Route` |
| Local / Remote / Dynamic forwarding | 本地 / 远程 / 动态转发 | `ForwardSpec::*` |

## 8. Rollout Sequence

```mermaid
flowchart LR
  S1["1. data-studio-agent PR #45 (v0.3.0, feature = net)"] --> S2["2. AnyTerm PR #47"] --> S3["3. DocKit PR #571"] --> S4["4. SqlKit PR #234"]
```

Phase 1 (four PRs, one repository at a time):

1. `data-studio-agent` (PR #45): implement `feature = "net"` (`v0.3.0`) with in-process `russh` integration tests (multi-hop, L/R/D, dual-protocol, reconnect, TOFU + `unpin`, `ssh_config`, duplicate remote bind rejection, unscoped isolation, failed re-start retention) and tag `v0.3.0`.
2. `AnyTerm` (PR #47): remove mirrored `src-tauri/src/ssh/` files and `jump_host_id`, depend on `data-studio-agent` (`features = ["net"]`), add `route_hops`, hop-by-hop testing, host-scoped `HostForwards` with `auto_start` handoff, `Policy::Open` gate, unpin control, 3-tab UI, and Rust / Playwright tests.
3. `DocKit` (PR #571): remove duplicated `src-tauri/src/ssh/` files, thin `ssh_bridge.rs` onto `net`, enable default TOFU + unpin, drop `portpicker` chains and sorted tunnel keys, keep `0.0.0.0` and DynamoDB Local `Local` fallback, and verify ES, OpenSearch, MongoDB, and DynamoDB.
4. `SqlKit` (PR #234): remove duplicated `src-tauri/src/ssh/` files, adopt `net`, enable default TOFU with legacy `ssh_known_hosts.json` support, unify entitlement checks across commands and downgrade paths, and verify SQL drivers and file-based engines.

Phase 2 (separate PRs):

- Credential vault: add DEK + multi-slot KEK envelope encryption, recovery key generation/rotation/restore, config-preserving vault reset, `NoEntry` vs locked error separation, direct `Hardened` initialization without a keychain, and consolidating `account.rs` / `agent_provider.rs`; then migrate DocKit and SqlKit off `.store.dat` with a first-migration recovery key prompt.
- Proxy and tunnel extensions: saved HTTP / SOCKS5 proxy server profiles, standalone background tunnels, optional HTTP polling tunnels if needed, and cross-app endpoint sync.

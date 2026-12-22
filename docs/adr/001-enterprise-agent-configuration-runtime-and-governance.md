# ADR-001: Enterprise AI configuration, agent runtime, and unified governance

- **Status**: Accepted
- **Date**: 2026-12-16
- **Authors**: Data Studio Team
- **Deciders**: @geek-fun/core

## Context

`data-studio-agent` is the shared Rust AI runtime embedded in AnyTerm (SSH and local terminal), DocKit (NoSQL client), and SQLKit (SQL client). An audit of configuration, runtime execution, permissions, and conversation UI across the four repositories turned up five gaps that hold back enterprise use.

### Current limitations

1. Provider configuration is uneven across the suite. AnyTerm stored a single provider row across four fixed kinds (`openai`, `anthropic`, `deepseek`, `ollama`) with immutable endpoints, hardcoded `proxyMode: "none"`, no in-assistant model switcher, and no connection test or model catalog. DocKit and SQLKit supported multi-provider presets and model pickers, but hid Base URL on Azure OpenAI and hosted overrides (and on Ollama and LM Studio in SQLKit), while DocKit allowed only one profile per preset kind. None of the apps supported OpenAI `/responses`, configurable `authStyle`, custom HTTP headers, `modelsUrl` overrides, private-CA `skipTlsVerify`, SOCKS5 proxying for LLM traffic, or a reasoning effort control.
2. Eight P0 runtime defects in `data-studio-agent` affected every app:
   - Compaction appended its boundary *after* kept turns, so recent turns vanished on the next request.
   - Compaction evaluated the full raw history without filtering post-boundary messages, causing it to re-run on every turn.
   - `build_llm_messages` inserted a `system` message while formatters also injected `system_prompt`, sending the system prompt twice on every call.
   - Anthropic and Responses streaming accumulators indexed tool calls densely by global block index (`0=thinking`, `1=text`, `2=tool`), producing empty ghost tool calls.
   - Parallel Anthropic `tool_result` blocks went out as separate consecutive `user` messages, breaking Anthropic's alternating-role rule.
   - SSE framing ignored `\r\n\r\n` (breaking Azure, Envoy, and nginx gateways) and trailing EOF blocks, and mid-stream SSE errors were skipped with `continue`.
   - Every `count_text` call rebuilt the 200K-entry `o200k_base` or `cl100k_base` BPE table from scratch on the async runtime.
   - Retry loops slept after the final failure, JSON fatal-error classification ran on prefixed strings, compaction errors missed secret redaction, `CancelMap` lacked run versioning, and transport errors were written back into replayable history.
3. Execution, observability, and persistence had missing pieces. `EventEmitter` emitted untyped string payloads. `loop_runner` lacked `ErrorCategory`, `Retry-After`, reactive `context_length` compaction, SSE idle timeouts, in-stream wall-clock checks, partial-text preservation on cancel, cooperative tool cancellation, and idempotency guards (mutating tools were retried up to 3 times on failure). Formatters omitted server-reported `TokenUsage`, `finish_reason` truncation signals, prompt caching, and model-family reasoning replay. `SessionStore` had no shared CRUD, hydration, rewind, or `get_tool_full_result`; `recover_stuck_sessions` skipped `waiting_confirmation` sessions and orphaned tool calls; `CapabilityRegistry` accepted only `&'static str`; and there was no immutable audit table.
4. AnyTerm's assistant and MCP layer were disconnected. The Terminal Assistant dropped 12 of 16 runtime events (showing empty bubbles on errors and budget caps), rendered plain text without Markdown or Enter-to-send, kept turns only in RAM, exposed a single `suggest_command` tool, worked only on SSH tabs, and kept its own permission store separate from `.mcp.st` with no assistant audit log.
5. DocKit and SQLKit drifted from each other. SQLKit double-parsed IPC objects on context and compaction commands, dropped budget and compaction settings before `run_agent_loop`, showed duplicate loop-stopped banners, and lacked fail-closed confirmation rules and transcript virtualization. DocKit had uncancellable sidebar runs, empty live schemas in `get_ai_context`, and unwired export and clear actions in the UI. Neither app had Copy, Edit, or Regenerate message actions, `<ReasoningEffortSlider />`, `Destructive` `allow_always` hardening, or an audit log viewer.

### What already works in our favor

`data-studio-agent` already separates the ReAct loop behind `SessionStore` and `EventEmitter`, defines shared `RiskLevel` (`Safe`, `Elevated`, `Destructive`), `McpPermissionMode`, and `PolicyAction` types, and keeps SSH and database tunneling behind `feature = "net"`.

DocKit and SQLKit already use a four-layer prompt stack (L1 to L4), a three-tier AI permission chain (Global, Connection, Session) shared by built-in AI and MCP, `Ask` and `Auto` approval modes, `scrollStickiness`, and `ContextIndicator`. AnyTerm already has a Stronghold encrypted vault (`SecretBroker`) along with SSH `exec`, SFTP, host monitoring, and port-forwarding engines that tools can call directly.

## Decision drivers

1. Suite consistency: AnyTerm, DocKit, and SQLKit should share one mental model for providers, reasoning, prompts, permissions, and conversations.
2. Enterprise connectivity: Corporate gateways, Azure OpenAI, OpenAI Responses, custom auth headers, fail-closed HTTP and SOCKS5 proxies, and private CAs must work without touching database or SSH tunnel code.
3. Low default complexity: Everyday setup should stay short and predictable, with proxy, protocol, and budget settings collapsed until needed.
4. Shared runtime correctness: Compaction, streaming, tokenization, cancellation, and retry safety should be fixed once in `data-studio-agent` so all apps pick them up together.
5. Fail-closed safety and auditability: Built-in assistants and MCP must go through one permission gate with unconditional catastrophic, regex, identity, and redaction checks, writing every action to an append-only audit log that survives chat deletion.
6. Backward compatibility: Existing `data-studio-agent` public signatures, event names, and SQLite v1 databases must keep working during staged upgrades.
7. Forward extensibility: `ApprovalMode`, `Approver`, `AiPermissionPolicy`, `CallerContext`, and `DynamicCapability` should allow future features such as opt-in autonomous execution, async jobs, or Streamable HTTP MCP without rewriting the gate or migrating schemas.

## Decision

### Overall architecture

Requests from the desktop apps and external MCP clients enter thin host adapters, pass through one shared governance gate, and run on the shared `data-studio-agent` crate.

```mermaid
flowchart TB
  subgraph Callers["User & External Caller Surfaces"]
    UI["Desktop UI: AnyTerm · DocKit · SQLKit — 3-Layer Settings, Conversation Dock, ModelPicker & ReasoningSlider, Activity Audit"]
    MCP["External MCP Clients — @geek-fun/data-studio-mcp / stdio"]
  end

  subgraph Host["Desktop Application Host (Tauri / Rust)"]
    Adapters["Thin Transports — Tauri Commands & AgentEvent · mcp_bridge / mcp_stdio"]
    Prompt["4-Layer Prompt Stack — L1 Base · L2 Global · L3 Per-Target · L4 Live Context"]
    Vault["Credential Vault — Stronghold SecretBroker / Secret Store (API Key, Proxy Password, Custom Headers)"]
    Gate["Shared Governance Gate — 3-Tier ai_permissions · ApprovalMode (Ask/Auto) · Approver · CallerContext · Hard Guards"]
  end

  subgraph Crate["Shared data-studio-agent Crate (v0.4.0)"]
    Loop["Hardened Runtime — loop_runner · Cursor Compaction · OnceLock BPE · TokenUsage · Prompt Cache"]
    Reasoning["Reasoning & Wire Layer — ReasoningEffort (Auto..Max) · Completions / Responses / Anthropic · Harness Probes"]
    HttpClient["LLM Transport (common::http_client) — Fail-Closed HTTP/SOCKS5 · skipTlsVerify · CRLF SSE · Idle Timeout"]
    Registry["CapabilityRegistry & ToolExecutor — Static + DynamicCapability · Idempotency · Cooperative Cancel · Redact/Truncate"]
    Store["SessionStore v2 (SQLite) — agent_sessions · agent_messages · agent_tool_calls · Immutable agent_audit_log"]
    NetIso["Isolated Tunnel Layer (feature = net) — SSH Jump Chains & DB Port Forwards"]
  end

  subgraph External["External Endpoints & Managed Targets"]
    LLM["LLM Providers & Enterprise Gateways — Cloud APIs · Azure OpenAI · Private CA / Proxy · Local Ollama / LM Studio"]
    Targets["Managed Execution Targets — Isolated SSH exec / SFTP / Telemetry · Local Terminal · SQL & NoSQL Engines"]
  end

  UI --> Adapters
  UI --> Vault
  MCP --> Adapters
  Adapters --> Prompt
  Adapters --> Loop
  Adapters --> Gate
  Prompt --> Loop
  Vault -.->|"Decrypt secrets in Rust only"| HttpClient
  Loop --> Reasoning
  Reasoning --> HttpClient
  HttpClient --> LLM
  Loop --> Store
  Loop --> Registry
  Registry --> Gate
  Gate --> Targets
  Gate --> Store
  NetIso -.->|"SSH & DB tunnels only (decoupled from LLM HTTP)"| Targets
```

Three boundaries hold across the system:

- Both in-app assistant tool calls (through `CapabilityRegistry` and `ToolExecutor`) and external MCP requests (through `mcp_bridge` and `mcp_stdio`) pass through the same governance gate and log to the same immutable `agent_audit_log`.
- Provider API keys, proxy passwords, and custom header values are read from the credential vault strictly inside Rust when building the HTTP client (`common::http_client`) and redacted from logs and errors.
- LLM HTTP, SOCKS5, and TLS traffic stays in `common::http_client`, separate from `data-studio-agent::net` SSH jump chains and database tunnels.

### 1. Three-layer progressive disclosure and configuration surface

All three desktop apps organize AI configuration into three disclosure tiers:

```
Layer 1: 10-Second Setup          Preset + API Key -> Save (auto-sync models; switch in assistant)
   │
   ▼
Layer 2: Everyday Controls        4-layer prompts, 3-tier AI permissions, Ask/Auto mode,
   │                              visual model-aware Reasoning Slider, 1-click connection/model probe
   ▼
Layer 3: Enterprise & Power       Collapsed disclosures: Base/Models URL overrides, Wire Protocol,
                                  Auth Header, Custom Headers, HTTP/SOCKS5 Proxy, Skip TLS Verify,
                                  Token Overrides, Execution Budgets, Retention, Custom Deny Regex
```

Settings under Assistant or AI split into two tabs. Providers & Models handles multi-profile CRUD (multiple profiles per preset kind), model search when a provider has more than 5 models, an 8-row preview, inline `+ Add model`, cancelable `Test` and `Test all` probes (fixed `concurrency = 3` and `timeout = 10s`), and a standalone `<ReasoningEffortSlider />` popover on each model row. Behavior & Permissions holds the L2 Global System Prompt, the unified `AccessLevelPicker` defaulting to `Read & modify`, collapsed Custom Blocked Regex Patterns, context, redaction, auto-compact, and retention controls, and collapsed Execution Limits.

In the Add / Edit Provider dialog, basic fields show the grouped Provider Preset (Cloud, Local, Custom), Display Name, API Key (hidden or optional for Ollama and LM Studio; leaving it blank on edit keeps the vaulted key), and Base URL for Local, Azure OpenAI, and Custom presets. Standard hosted cloud presets keep their pre-filled Base URL inside the collapsed Advanced & Enterprise disclosure, which auto-expands when editing a profile with non-default enterprise fields. The dialog footer includes a live draft Test connection button (reporting latency, model count, or a categorized error) next to Cancel and Save.

Host and connection dialogs each contain an AI section with `AccessLevelPicker` defaulting to Use system default and an optional L3 target AI prompt.

### 2. Enterprise transport, wire protocols, and unified reasoning scale

#### Optional settings contract (`data-studio-agent`)

| Key | Values | Default | Behavior |
|---|---|---|---|
| `apiCompatibility` | `"openai-compatible" \| "anthropic" \| "local"` | `"openai-compatible"` | Case-insensitive preset mapping expanded across all built-in providers. |
| `apiStyle` | `"completions" \| "responses" \| "anthropic-messages"` | Inferred | Routes to `/chat/completions`, `/responses`, or `/messages`. |
| `authStyle` | `"bearer" \| "api-key" \| "none"` | Inferred | Supports `Authorization: Bearer` on Anthropic proxies and `api-key` on Azure and corporate gateways. |
| `modelsUrl` | URL string | Derived | Overrides the model-listing URL verbatim when set. |
| `customHeaders` | `Record<string, string>` | `{}` | Strips reserved transport headers (`host`, `content-length`, `transfer-encoding`, `connection`); values are treated as sensitive. |
| `proxyMode` / `httpProxy` | `"none" \| "system" \| "manual"`, `http(s)://` / `socks4(a)://` / `socks5(h)://` | `"system"` | Enables `reqwest` `socks` and `system-proxy` in `common::http_client`; fails closed on an invalid manual proxy; redacts credentials via `sanitize_url_credentials` and `sanitize_secret_text`. |
| `skipTlsVerify` | `bool` | `false` | Private-CA or self-signed enterprise gateway opt-out. |
| `maxOutputTokens` | `u32` | Provider default | Maps to `max_tokens`, `max_completion_tokens` (`o1`, `o3`, `o4`, `gpt-5*`), or `max_output_tokens` (Responses). |
| `reasoningEffort` | `"auto" \| "off" \| "low" \| "medium" \| "high" \| "max"` | `"auto"` | Resolved per model family; `"auto"` omits reasoning fields. |

#### Wire formatters and enterprise harness contracts

```rust
// crates/data-studio-agent/src/chat_formatter/mod.rs
pub struct ChatRequestOptions {
    pub provider: String,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: ReasoningEffort,
    pub supports_reasoning_override: Option<bool>,
    pub enable_prompt_cache: bool,
    pub prompt_cache_key: Option<String>,
    pub include_usage: bool,
}

// crates/data-studio-agent/src/harness.rs
pub enum ErrorCategory {
    Auth, Tls, Proxy, Timeout, Network, NotFound,
    RateLimit, ContextLength, Server, InvalidConfig,
}
// New additive APIs (existing validate_llm_config / list_llm_models preserved):
// - validate_llm_settings(settings) -> ConnectionTestResult
// - list_llm_models_from_settings(settings) -> Result<Vec<String>, String>
// - probe_llm_model(settings, model, timeout_ms) -> ModelProbeResult
```

- `OpenAIResponsesFormatter` adds `/responses` streaming, `reasoning.summary: "auto"`, encrypted reasoning carry-forward, function tools, and non-streaming extraction for compaction.
- `AnthropicChatFormatter` extracts `thinking_delta`, `signature_delta`, `thinking` and `redacted_thinking` blocks, and nested `input_json_delta`. It replays signed thinking blocks across tool turns, omits `temperature` in budget thinking mode, and keeps `max_tokens > budget_tokens`.
- `OpenAIChatFormatter` reads `delta.reasoning` alongside `delta.reasoning_content` and `delta.thinking`, and sends `max_completion_tokens` when `uses_max_completion_tokens` returns true.
- `model_registry` adds entries for `gpt-5*`, `o4*`, `gemini-2*`, `gemini-3*`, `gemini-4*`, `qwen*`, `kimi*`, `glm*`, and `minimax*`.

#### Unified model-aware reasoning scale (`reasoning.rs` and `<ReasoningEffortSlider />`)

`normalize_model_id` strips gateway namespaces (`openai/`, `anthropic/`, `google/`, `zhipu/`, `models/`) and tag or quantization suffixes (`:latest`, `-q4_k_m`). `resolve_reasoning_capability` returns only valid stops for the matched family, so `Max` is always the rightmost stop and maps to the model's highest reasoning tier. When the user switches models, `snap_reasoning_effort` keeps `Max` pinned at `Max` and snaps missing intermediate stops to the nearest valid level.

| Model family | Stops shown | Wire mapping (`Off` / `Low` / `Medium` / `High` / `Max`) |
|---|---|---|
| GPT-5.6 | `Off · Low · Medium · High · Max` | `none` / `low` / `medium` / `high` / `max` |
| GPT-5.2 / GPT-5.4 | `Off · Low · Medium · High · Max` | `none` / `low` / `medium` / `high` / `xhigh` |
| GPT-5 / GPT-5.1 | `Off · Low · Medium · Max` | `minimal` (`5`) or `none` (`5.1`) / `low` / `medium` / `high` |
| OpenAI `o1` / `o3` / `o4-mini` | `Low · Medium · Max` *(always-on)* | `low` / `medium` / `high` |
| Claude 4.6+ (Adaptive) | `Off · Low · Medium · High · Max` | `disabled`; or `adaptive` + `output_config.effort`: `low` / `medium` / `high` / `max` |
| Claude 3.7 / 4 / 4.5 (Budget) | `Off · Low · Medium · High · Max` | `disabled`; or `enabled` + `budget_tokens`: `2048` / `8192` / `16384` / `32768` |
| Zhipu GLM-5.3+ | `Low · High · Max` *(always-on)* | `thinking: enabled` + `reasoning_effort`: `low` / `high` / `max` |
| Zhipu GLM-5.2 / GLM-4.7 | `Off · Low · Medium · High · Max` | `disabled`; or `enabled` + `low` / `medium` / `high` / `max` |
| Gemini 2.5 *(OpenAI-compat)* | Flash: `Off · Low · Medium · Max`<br>Pro: `Low · Medium · Max` | `none` (Flash) / `low` / `medium` / `high` |
| Gemini 3 / 3.1 / 4 *(OpenAI-compat)* | 3/3.1: `Low · Medium · Max`<br>4: `Low · Medium · High · Max` | `low` / `medium` / `high` (and `xhigh` for `Max` on Gemini 4) |
| DeepSeek V4 | `Off · High · Max` | `disabled`; or `enabled` + `high` / `max` |
| DeepSeek R1 / Reasoner | *Hidden (fixed always-on)* | No effort knob; replays `reasoning_content` across tool turns |
| Kimi K3 / K2.6 | K3: `Low · High · Max`<br>K2.6: `Off · Max` | K3: `low` / `high` / `max`; K2.6: `thinking: disabled \| enabled` |
| Qwen 3.8 Max / Qwen 3 & QwQ | 3.8 Max: `Low · Medium · Max`<br>Qwen 3 / QwQ: `Off · Max` | 3.8 Max: `low` / `medium` / `xhigh`; Qwen 3 / QwQ: `enable_thinking: false \| true` |
| MiniMax M3.1 Flash / M3 | M3.1 Flash: `Low · Medium · High · Max`<br>M3: `Off · Max` | M3.1 Flash: `low` / `medium` / `high` / `max`; M3: `thinking: disabled \| adaptive` |
| Non-reasoning / unknown custom | *Hidden by default* | Hidden for known non-reasoning models; custom models may opt in via "Supports reasoning" (`Max` sends `"high"`). |

The UI renders `<ReasoningEffortSlider />` in both the Model Picker popover footer and Settings model-row popovers. It is a stepped pill track with discrete dot detents, an unfilled `Auto` state, a brand-blue active fill, a `↻` reset-to-`Auto` button, `role="slider"` keyboard stepping, and instant snapping under reduced motion.

### 3. Hardened shared agent runtime (`data-studio-agent` `v0.4.0`)

```mermaid
flowchart LR
  UI["App UI (AnyTerm / DocKit / SQLKit)"] <--> IPC["Tauri Commands + Events"]
  IPC <--> LR["Hardened loop_runner"]
  LR --> FC["Formatters: Completions / Responses / Anthropic"]
  LR --> TC["OnceLock BPE + TokenUsage + Prompt Cache"]
  LR --> CM["Cursor Compaction + Reactive Retry"]
  LR --> TE["ToolExecutor (Cancel + Idempotency + Redact + Truncate)"]
  LR --> SS["SessionStore v2 (CRUD + Hydrate + Rewind + Audit Log)"]
  FC --> HTTP["Fail-Closed Proxy/TLS + CRLF SSE + Idle Timeout"]
```

Compaction (`compact.rs`) stamps `compacted_through_id` through `build_boundary_payload_with_cursor` so kept turns stay visible after the boundary. It filters inputs through `filter_to_post_boundary`, counts system prompt and tool overhead via `evaluate_with_overhead`, clamps `output_reserve < context_window`, checks model-family context windows for local models before falling back to 8K, adds CJK-aware fallback estimation, and exposes `compact_agent_session_cancellable`.

Streaming and protocol handling remove duplicate system-message insertion in `build_llm_messages`, key multi-block tool deltas in a `BTreeMap`, coalesce consecutive Anthropic `tool_result` blocks into one `user` message, and parse `\r\n\r\n`, `\n\n`, and EOF trailing blocks in `common::sse` while propagating mid-stream SSE errors. `o200k_base` and `cl100k_base` BPE encoders live in `OnceLock`. HTTP errors go straight through `classify_http_error` with clamped `Retry-After` handling, all loop and compaction error paths scrub secrets, and transport errors are never saved as assistant history.

Typed events and execution resilience work as follows:

- `AgentEvent` (`events.rs`) defines 18 typed variants mapping 1:1 to existing event names and payloads (`Usage` and `OutputTruncated` join the existing 16 events).
- On `ErrorCategory::ContextLength` with `autoCompact` enabled, `loop_runner` runs one automatic compaction pass and retries the turn.
- A per-chunk SSE idle read timeout (default 60s) and `wall_clock_budget` run inside `tokio::select!`. `CancelMap` keys entries by monotonic run ID; on cancellation, `loop_runner` persists streamed partial text and thinking and emits `Stopped { reason: "cancelled", .. }`.
- Formatters parse server-reported `TokenUsage` (`input_tokens`, `output_tokens`, `cached_tokens`, `reasoning_tokens`), support opt-in Anthropic `cache_control` and OpenAI `prompt_cache_key`, and normalize reasoning replay by model family (`should_replay_reasoning_content`).

In `tool_executor.rs`, `ToolExecutor` adds `is_tool_idempotent` (defaulting to `matches!(risk, Some(RiskLevel::Safe))`, so `Elevated` and `Destructive` tools are never blindly retried), `tool_timeout_secs`, `redact_output`, and `execute_checked_with_cancel(&watch::Receiver<bool>)`. Confirmations upgrade to `ConfirmationDecision` (`AllowOnce`, `AllowSession`, `Deny { reason }`, `Cancel`) with `From<bool>` compatibility. Output redaction and truncation run inside `loop_runner` before persistence or prompt injection.

SQLite v2 (`storage/db.rs`) adds `scope_id`, `pinned_at`, `archived_at`, and `title_customized` to `agent_sessions`, plus an append-only `agent_audit_log` table without cascade delete:

```sql
CREATE TABLE IF NOT EXISTS agent_audit_log (
    id TEXT PRIMARY KEY,
    timestamp_ms INTEGER NOT NULL,
    actor_kind TEXT NOT NULL,
    actor_name TEXT NOT NULL,
    target_id TEXT,
    target_label TEXT,
    session_id TEXT,
    tool_name TEXT NOT NULL,
    command_or_summary TEXT NOT NULL,
    risk_level TEXT NOT NULL,
    decision TEXT NOT NULL,
    exit_status INTEGER,
    duration_ms INTEGER,
    error TEXT
);
```

`SessionStore` (`traits.rs`) adds defaulted methods (`get_tool_full_result`, `load_hydrated_messages`, session CRUD, pin and archive, rewind, and audit append/query) implemented on `SqliteSessionStore`. On startup, `recover_stuck_sessions` resets both `running` and `waiting_confirmation` sessions to `idle` and marks orphaned `pending`, `approved`, and `executing` tool calls as `interrupted`. In `capabilities/`, `DynamicCapability` (`Cow<'static, str>`, `idempotent`, `timeout_secs`) extends `CapabilityRegistry` with `register_dynamic`, `get_any`, `agent_tools_any`, and non-panicking `try_registry`.

### 4. Four-layer prompt stack and shared-gate governance

All apps assemble prompts in four layers: L1 Base, L2 Global System Prompt (max 4,000 chars), L3 Per-Host or Per-Connection Prompt, and L4 Live Context (redacted terminal excerpt, `<attached-text-data>` selection, or live database schema). One shared gate enforces authorization for both in-app assistants and thin MCP transports:

```mermaid
flowchart TD
  C1["In-App Assistant (SSH / Local / DB)"] --> G["Shared Gate (ai_permissions + Risk Classifier + Policy)"]
  C2["External MCP Clients (mcp_bridge / mcp_stdio)"] --> G
  G --> P["1. Unconditional Hard Safety Guard (Catastrophic Patterns + Custom Regex)"]
  P -- "Blocked" --> B1["Hard Deny (Never Overridable)"]
  P -- "Pass" --> RK["2. Tiers 1 & 2: Global Default -> Host/Connection Override"]
  RK -- "Disallowed by Tier" --> B2["Inline Policy Notice + Review Permissions"]
  RK -- "Permitted Safe" --> EX["3. Re-verify Target Identity -> Backend Dispatch"]
  RK -- "Permitted Elevated" --> AM{"Tier 3: ApprovalMode / Session Rule"}
  AM -- "Auto or allow_always" --> EX
  AM -- "Ask (default)" --> AP["Confirmation (Allow once / Allow always / Insert instead / Deny)"]
  RK -- "Permitted Destructive" --> APD["Confirmation (Allow once / Insert instead / Deny — Never Auto in Ask/Auto)"]
  AP -- "Approved" --> EX
  APD -- "Approved" --> EX
  EX --> B["Product Backends (SSH exec · SFTP · Monitoring · Forwarding · Local PTY · DB Engines)"]
  EX --> AU["Append-Only agent_audit_log + Bounded Redacted Output"]
```

```rust
// Extensible Gate contracts (reference implementation in AnyTerm ai_permissions.rs)
pub enum ApprovalMode { Ask, Auto } // unknown values deserialize fail-closed to Ask

pub enum ConfirmationOutcome {
    AutoApprove,
    RequireConfirmation { allow_always_eligible: bool },
    PolicyDenied { reason: String, source: &'static str },
    HardDenied { reason: String },
}

pub struct CallerContext {
    pub actor_kind: String,
    pub actor_name: String,
    pub session_id: Option<String>,
    pub approval_mode: ApprovalMode,
    pub target_id: Option<String>,
    pub target_label: Option<String>,
}

#[async_trait]
pub trait Approver: Send + Sync {
    async fn request_approval(&self, request: ApprovalRequest) -> ApprovalResolution;
}
```

Tiers 1 and 2 (`No access`, `Read-only`, `Read & modify` by default, `Full access`, and `Custom`) inherit per target when set to `Use system default` (`NULL`). An additive `#[serde(default)] capabilityOverrides` map (domain or tool mapped to `allow`, `ask`, or `deny`) lets new tool domains plug in without schema migrations.

Tier 3 runs through `evaluate_confirmation`:

- `Safe` operations run automatically. For shell commands, the lexical classifier applies `Safe` *only* when every pipeline segment is an explicitly whitelisted read-only command with no output redirection (`>`), no command substitution (`$()` or backticks), and no piping into shells, interpreters, or writers. Anything ambiguous defaults to `Elevated`.
- `Elevated` operations require confirmation in `Ask` mode and run automatically in `Auto` mode or under a session `allow_always` rule.
- `Destructive` operations require explicit `Allow once` under both `Ask` and `Auto`, and `allow_always` never bypasses them. The evaluator reserves an explicit branch for future opt-in autonomous policies.

Catastrophic patterns (`rm -rf`, `dd`, `mkfs`, `wipefs`, `shutdown`, `reboot`, `>/dev/`, fork bombs), control and bidi character checks, custom regex deny patterns, host-identity re-verification, secret redaction, execution budgets, and immutable `agent_audit_log` writes apply in every mode.

### 5. Operational tool catalog, vault security, and local terminal support (AnyTerm)

Tools register once in `CapabilityRegistry` and serve both the Terminal Assistant and thin MCP transports (`mcp_bridge`, `mcp_stdio`) with caller-appropriate filtering:

| Domain | Tools | Risk and idempotency | Backend behavior |
|---|---|---|---|
| Terminal & Sessions | `anyterm__list_connections`, `anyterm__open_session`, `anyterm__read_terminal_output`, `anyterm__suggest_command`, `anyterm__read_tool_output` | `Safe` (`idempotent: true`) | Existing `hosts`, `SshSessions`, `local_terminal`, redacted `terminal_context::Output` ring buffer, and paged `tool_result_store`. |
| Command Execution | `anyterm__run_command` | Dynamic (`Safe` / `Elevated` / `Destructive`, `idempotent: false`) | Isolated SSH `exec` channel or local subprocess; re-verifies host identity, `CommandPolicy`, and live 3-tier policy before dispatch; cooperative cancel and configurable timeout; redacted output, `exit_status`, and `duration_ms`. |
| Remote Files (SFTP) | `anyterm__sftp_list`, `anyterm__sftp_read`, `anyterm__sftp_write` | `Safe` (list/read) · `Elevated` (write) | Existing SFTP engine; bounded redacted reads; symlink-safe writes requiring confirmation in `Ask` mode. |
| Telemetry & Forwarding | `anyterm__host_resources`, `anyterm__list_forwarding_rules` | `Safe` (`idempotent: true`) | Existing `monitoring` (`ssh_sample_resources`) and `port_forwarding` engines for structured inspection without shelling out. |

`hosts.ai_permissions` becomes the single permission source, migrating existing `.mcp.st` grants on upgrade without data loss. `local_terminal::Session` gains a bounded redacted `terminal_context::Output` ring buffer so Terminal Assistant works the same way on Local Terminal and SSH tabs. The Activity view under Agents combines pending approvals with `agent_audit_log` and adds JSON and CSV export.

Provider credentials stay inside Stronghold Vault (`SecretBroker`) with no plaintext secrets in SQLite:

| Secret type | `SecretKind` | SQLite metadata | Locked-vault behavior |
|---|---|---|---|
| API Key | `ApiKey` | `has_key` (`secret_id IS NOT NULL`) | Metadata stays readable; requests and updates return `VAULT_LOCKED`. |
| Proxy Password | `ProxyPassword` | `has_proxy_password` (stripped from `proxy_url`) | Sanitized URL stays visible; password is decrypted in Rust only. |
| Custom Headers | `CustomHeaders` | `header_names` (names JSON only) | Names stay visible; values are decrypted in Rust only. |

`save_keychain` restricts writes to an explicit SSH allowlist (`Password`, `SshKey`), and both `has_vault_credentials()` and `Storage::prune()` track all three secret IDs. SQLite v8 to v9 adds `assistant_providers`, `assistant_models`, `assistant_settings`, and nullable `hosts.ai_prompt` and `hosts.ai_permissions`, migrating existing rows without loss and keeping legacy Tauri commands as thin adapters.

### 6. Conversation dock and interaction contract

The assistant lives in a collapsible, resizable dock with a header toggle and keyboard shortcut. A 1px splitter (280px to 560px, persisted) supports pointer drag, keyboard `ArrowLeft` and `ArrowRight` resizing, and a compact bottom-drawer fallback.

Inside the dock, a fixed three-zone flex layout separates chrome from content:

1. A 36px header holds the thread title (opening a searchable target-scoped History popover with New, rename, pin, archive, delete, and Markdown export), a `+` New chat button, and a color-coded `ContextIndicator` ring popover with Compact now.
2. A virtualized scrollable transcript runs the `scrollStickiness` state machine, pausing auto-scroll when the user scrolls up and showing a floating Jump-to-bottom pill with a busy ring during streaming.
3. A pinned bottom area holds the docked Confirmation Card (target identity, risk badge, action, `Allow once`, `Allow always` for Elevated only, `Insert instead`, `Deny`, `Deny always`), budget `Continue` and categorized error banners with 1-click recovery, and a four-control Enter-to-send composer (`Ask` / `Auto` approval pill, `Attach context`, combined `ModelPickerPopover` with `<ReasoningEffortSlider />`, and `Send / Stop`).

Each turn renders a live `role="status"` phase header, a per-message collapsible thinking drawer with elapsed seconds, structured tool step cards, inline compaction markers, and incremental sanitized Markdown (`markdown-it` + `DOMPurify` + syntax highlighting) with `Insert`, `Copy`, and `Run` actions on fenced code blocks. Completed messages expose keyboard-accessible `Copy`, `Edit & resend`, and `Regenerate` actions. Selecting text in the terminal can stage a redacted `<attached-text-data>` chip via Ask AI without overwriting a draft, and reconnecting to a host resumes its latest active thread.

## Architecture decisions

### D1: Isolate LLM HTTP, SOCKS5, and TLS transport in `common::http_client`; leave `data-studio-agent::net` untouched

**Rationale**: `data-studio-agent::net` owns SSH jump chains and database port forwarding for DocKit, SQLKit, and AnyTerm. Routing LLM HTTP proxies through `net` would tie database tunnel stability to LLM client changes and force feature coupling. Enabling `reqwest`'s built-in `socks` and `system-proxy` features in `common::http_client` adds no new crates, keeps `create_http_client` backward compatible, and gives LLM traffic fail-closed HTTP, SOCKS5, and TLS support without touching `net`.

### D2: Use progressive disclosure with fixed probe defaults; drop secondary prompt, probe, and raw-budget controls

**Rationale**: Exposing probe concurrency and timeout dialogs, a separate prompt template CRUD library, raw per-model thinking token budgets, or chat font pickers adds configuration overhead that most users do not need. Putting enterprise fields inside collapsed disclosures, fixing probe defaults at `concurrency = 3` and `timeout = 10s`, and reusing the L1 to L4 prompt stack keeps basic setup short while supporting corporate gateways.

### D3: Place Base URL according to preset class

**Rationale**: Showing Base URL on every hosted cloud preset adds clutter for users on default endpoints like `api.openai.com`, while hiding it on Local, Azure OpenAI, and Custom presets forces extra clicks on required fields. Keeping Base URL visible in Basic for Local, Azure OpenAI, and Custom presets and pre-filled inside collapsed Advanced & Enterprise for hosted cloud presets fits both cases.

### D4: Use one `ReasoningEffort` scale (`Auto` plus `Off` to `Max`) with a model-family resolver and visual slider

**Rationale**: Exposing vendor fields (`budget_tokens`, `reasoning_effort`, `enable_thinking`, `xhigh` vs `max`) pushes protocol details into the UI and makes HTTP 400 errors easy to trigger on always-on or discrete-tier models. Stopping the scale at `High` also leaves users unsure whether a model's highest setting (`xhigh` or `max`) is active. Filtering a single stepped slider through `resolve_reasoning_capability` prevents invalid stops and keeps `Max` unambiguous across model families.

### D5: Fix compaction, streaming, tokenization, and retry safety once in `data-studio-agent`

**Rationale**: Dropped turns after compaction, duplicated system prompts, ghost streaming tool calls, broken CRLF SSE framing, uncached BPE stalls, and automatic retries on mutating tools are shared crate bugs. Resolving them once through `compacted_through_id`, `BTreeMap` tool accumulators, `common::sse`, `OnceLock` encoders, `ToolExecutor::is_tool_idempotent`, and typed `AgentEvent` covers all three desktop apps at the same boundary.

### D6: Extend `ApprovalMode` (`Ask` and `Auto`) and 3-tier permissions instead of adding separate `Ask` and `Agent` modes

**Rationale**: Splitting the terminal assistant into separate `Ask` and `Agent` capability modes breaks consistency with DocKit and SQLKit and forces users to track two overlapping mode switches. Extending the existing single-agent `ApprovalMode` (`Ask` and `Auto`) and 3-tier `ai_permissions` chain keeps one model across all three apps while allowing automatic read-only diagnostics and confirmed changes.

### D7: Run agent shell commands on isolated SSH `exec` channels or local subprocesses instead of the live interactive PTY

**Rationale**: Injecting wrapper tokens into an active PTY risks colliding with foreground TUIs (`vim`, `tmux`, `less`), catching password prompts, and polluting shell history. Isolated SSH `exec` channels and local subprocesses leave the interactive terminal untouched, and Insert into terminal (bracketed paste without Enter) gives operators an explicit interactive path when they want it.

### D8: Unify Terminal Assistant and MCP on `hosts.ai_permissions`, one gate, and immutable `agent_audit_log`

**Rationale**: Separate permission stores (`.mcp.st` vs `hosts.ai_permissions`) let a host locked down for the built-in assistant stay writable over MCP, and deleting chats used to wipe execution history. Routing both callers through one gate backed by `hosts.ai_permissions` and logging every decision to append-only `agent_audit_log` keeps enforcement consistent and preserves execution records after chats are cleared.

### D9: Store all AnyTerm provider secrets in Stronghold Vault with zero plaintext in SQLite

**Rationale**: API keys, manual proxy passwords, and custom authorization headers carry the same exposure risk. Keeping only non-sensitive metadata (`has_key`, sanitized proxy URL, `header_names`) in SQLite and storing all three secret kinds in Stronghold Vault (`SecretBroker`), paired with an SSH-only allowlist on `save_keychain` and full `Storage::prune()` coverage, avoids credential leaks and accidental secret pruning.

### D10: Put extensible policy and capability seams in place early (`ApprovalMode`, `Approver`, `capabilityOverrides`, `DynamicCapability`)

**Rationale**: Adding future autonomous execution modes, background jobs, or new MCP transports should not force gate rewrites or breaking SQLite migrations. Versioned fail-closed `ApprovalMode`, pluggable `Approver`, `#[serde(default)] capabilityOverrides`, caller-agnostic `CallerContext`, and `DynamicCapability` keep later additions additive while preserving catastrophic, identity, and audit invariants.

## Implementation plan

| Phase | Repository | Scope | Behavior change | Verification gate |
|---|---|---|---|---|
| 1 | `data-studio-agent` ([#49](https://github.com/geek-fun/data-studio-agent/pull/49)) · `AnyTerm` ([#60](https://github.com/geek-fun/AnyTerm/pull/60)) | Enterprise settings contract, HTTP/SOCKS5/TLS transport, Responses API, `ReasoningEffort` resolver + `<ReasoningEffortSlider />`, Stronghold vault extensions, SQLite v8 to v9, 4-layer prompts, 3-tier permissions, 2-tab Settings | Yes: new provider, model, and reasoning config; lossless v8 to v9 migration | `cargo test`, `cargo clippy`, Jest, Playwright UI suite; zero regressions on `data-studio-agent::net` |
| A | `data-studio-agent` ([#50](https://github.com/geek-fun/data-studio-agent/pull/50)) | All 8 P0 runtime fixes, typed `AgentEvent`, reactive `ContextLength` compaction, SSE idle timeout and partial-preserving cancel, `ToolExecutor` idempotency/cancel/redaction hooks, `ConfirmationDecision`, `TokenUsage` and prompt caching, SQLite v2 CRUD/rewind/recovery, `DynamicCapability`, immutable `agent_audit_log` | Yes: fixes broken compaction, streaming, and retry behavior; wire-compatible events and v1 to v2 DB upgrade | 188 unit + 5 integration tests green, 0 clippy warnings |
| B + C | `AnyTerm` ([#61](https://github.com/geek-fun/AnyTerm/pull/61)) | Shared gate and `CapabilityRegistry` across Terminal Assistant and thin MCP transports; Terminal/Exec, SFTP, Telemetry, and Forwarding tools; fail-closed `Safe` classifier and `ApprovalMode`; lossless `.mcp.st` migration; Local Terminal Assistant; 3-zone conversation UI, Markdown/code actions, docked approvals, host-scoped threads, Copy/Edit/Regenerate, unified AI & MCP Activity export | Yes: replaces single-tool prototype assistant and unifies MCP permissions | 68 Rust tests, 5 Jest suites, 75 Playwright UI tests, 0 ESLint errors/warnings, 0 high/critical npm audit |
| D | `data-studio-agent` (`v0.4.0`) · `DocKit` ([#585](https://github.com/geek-fun/dockit/issues/585) to [#587](https://github.com/geek-fun/dockit/issues/587)) · `SQLKit` ([#244](https://github.com/geek-fun/sqlkit/issues/244) to [#247](https://github.com/geek-fun/sqlkit/issues/247)) | Tag `data-studio-agent` `v0.4.0` and bump all three desktop apps; fix tracked DocKit and SQLKit runtime and Base URL bugs; adopt `<ReasoningEffortSlider />`, collapsed Advanced & Enterprise disclosure, `Destructive` confirmation hardening, Copy/Edit/Regenerate, and unified audit viewer | Yes: moves DocKit and SQLKit onto the `v0.4.0` contract | Full Rust, frontend, and Playwright regression suites in DocKit and SQLKit; `rusqlite` version alignment verified across all three repos |

## Consequences

### Positive

- AnyTerm, DocKit, and SQLKit share one configuration, runtime, and governance architecture, avoiding duplicate bug fixes and per-app policy drift.
- Backward-compatible crate APIs (`create_http_client`, `ChatFormatter::build_request`, `validate_llm_config`, `list_llm_models`, `EventEmitter` event names, SQLite v1 to v2) let apps migrate in phases.
- Corporate gateways, Azure OpenAI, Responses API, SOCKS5 proxies, private CAs, and reasoning models work without adding fields to basic provider setup.
- Immutable `agent_audit_log` rows and fail-closed safety guards keep an append-only record of both assistant and MCP executions.

### Negative

- Model-family reasoning tables and `model_registry` need updates as new model families ship. The per-model "Supports reasoning" toggle covers unknown or custom IDs in the meantime.
- Until Phase D ships, AnyTerm pins the pre-tag `data-studio-agent` branch while DocKit and SQLKit remain on the prior tag and do not yet pick up the `v0.4.0` runtime fixes.
- Moving all three apps onto `v0.4.0` requires coordinating any `rusqlite` or `libsqlite3-sys` upgrades in the same release train.

### Risks

- Lexical `Safe` shell classification must stay conservative as new shells and flags show up; ambiguous commands must keep failing closed to `Elevated`.
- Custom proxies or private-CA gateways with `skipTlsVerify` weaken TLS verification if toggled casually. The UI must default `skipTlsVerify` to `false` and keep an explicit warning next to the checkbox.
- Phase D migrations in DocKit and SQLKit must preserve existing connection permission overrides and leave `.store.dat` secret storage intact until vault unification is scheduled.

## Deferred decisions

| Topic | Trigger to revisit | Expected path |
|---|---|---|
| Opt-in `FullAuto` or autonomous host execution mode | Enterprise automation or unattended runbooks require autonomous `Destructive` execution on designated hosts | Add a variant to `ApprovalMode` and a policy branch in `evaluate_confirmation` with explicit host opt-in; catastrophic and audit invariants stay on |
| Local CLI agent runners and external config import | Demand after Phase D once API and gateway config is unified across all three apps | Write a dedicated ADR for runner discovery and read-only profile importers |
| Streamable HTTP MCP transport and headless approval hooks | Multi-client, remote, or scheduled workflows need non-stdio MCP | Plug a new transport and headless `Approver` implementation into the existing gate and `CallerContext` |
| Migrating DocKit and SQLKit provider secrets off `.store.dat` to Stronghold Vault | When desktop apps move to a shared credential vault | Reuse the `SecretBroker` zero-plaintext pattern in Section 5 and [tunnel-architecture.md](../tunnel-architecture.md) |
| Async background tool jobs (`start`, `poll`, `stop`) | Long-running diagnostics or database migrations outlive single-turn budgets | Register async job tools via `DynamicCapability` through the existing gate and audit log |

## References

- [Architecture](../architecture.md): `data-studio-agent` crate layers, traits, and event flow
- [SSH routing, port forwarding, and credential storage architecture](../tunnel-architecture.md): `data-studio-agent::net` isolation boundary and vault migration context
- [DBA capability gap analysis](../capability-gaps.md): `CapabilityRegistry` tagging and MCP catalog propagation
- `data-studio-agent` implementation PRs: [#49](https://github.com/geek-fun/data-studio-agent/pull/49) (Phase 1), [#50](https://github.com/geek-fun/data-studio-agent/pull/50) (Phase A)
- `AnyTerm` implementation PRs: [#60](https://github.com/geek-fun/AnyTerm/pull/60) (Phase 1), [#61](https://github.com/geek-fun/AnyTerm/pull/61) (Phase B + C)
- Cross-suite Phase D tracking issues: DocKit [#585](https://github.com/geek-fun/dockit/issues/585) to [#587](https://github.com/geek-fun/dockit/issues/587), SQLKit [#244](https://github.com/geek-fun/sqlkit/issues/244) to [#247](https://github.com/geek-fun/sqlkit/issues/247)

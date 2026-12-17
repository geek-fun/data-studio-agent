use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
    time::Duration,
};

use rand::Rng;
use serde_json::{json, Value};

use crate::{
    chat_formatter::{
        AnthropicChatFormatter, ChatFormatter, ChatRequestOptions, LlmMessage, OpenAIChatFormatter,
        OpenAIResponsesFormatter,
    },
    common::http_client::{sanitize_secret_text, try_create_provider_http_client},
    model_registry::{apply_overrides, resolve_spec, usable_window, ModelSpec, TokenizerFamily},
    provider_adapter::{build_headers, collect_sensitive_values, get_base_url, resolve_api_style},
    reasoning::ReasoningEffort,
    token_counter::{count_chat_messages, count_tools_tokens, estimate_stored_message},
    traits::{EventEmitter, SessionStore, StoredMessage},
};

// ---------------------------------------------------------------------------
// Type alias for backward compat / explicit re-export
// ---------------------------------------------------------------------------

/// Alias kept so callers that referenced `loop_runner_support::StoredMessage`
/// can migrate incrementally. Identical to `traits::StoredMessage`.
pub type LrsStoredMessage = StoredMessage;

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Safety buffer scales with context window so large models get more room
/// and small models (Ollama 8K default) don't compact immediately.
/// ≥ 200K → 8,000 | ≥ 32K → 4,000 | < 32K → 2,000
pub fn safety_buffer_for_window(context_window: usize) -> usize {
    if context_window >= 200_000 {
        8_000
    } else if context_window >= 32_000 {
        4_000
    } else {
        2_000
    }
}

/// Compaction ratio: 85% for large windows (≥100K) — less aggressive
/// summarization when there's plenty of room. 75% otherwise.
pub fn compact_ratio_for_window(context_window: usize) -> f64 {
    if context_window >= 100_000 {
        0.85
    } else {
        0.75
    }
}
pub const KEEP_LAST_PAIRS: usize = 4;
#[allow(dead_code)]
pub const MAX_CONSECUTIVE_FAILURES: u32 = 3;

// ---------------------------------------------------------------------------
// Structs
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub struct CompactDecision {
    pub capacity: usize,
    pub trigger_at: usize,
    pub should_compact: bool,
}

#[derive(Debug, Clone)]
pub struct CompactionInfo {
    pub trigger: String,
    pub pre_tokens: usize,
    pub post_tokens: usize,
    pub removed_count: usize,
    pub fallback_keep_pairs: Option<usize>,
}

// ---------------------------------------------------------------------------
// Helper functions
// ---------------------------------------------------------------------------

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

// ---------------------------------------------------------------------------
// LLM HTTP helpers (retry logic lifted from loop_runner_support)
// ---------------------------------------------------------------------------

const RETRY_DELAYS_MS: &[u64] = &[1_000, 3_000, 8_000];
const RETRY_JITTER_MS: u64 = 250;
const MAX_RETRY_AFTER_MS: u64 = 30_000;
const RETRYABLE_ERROR_TYPES: &[&str] =
    &["rate_limit_exceeded", "service_unavailable", "overloaded_error"];

fn classify_error(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    v.get("error").and_then(|e| e.get("type")).and_then(|t| t.as_str()).map(|s| s.to_string())
}

fn is_retryable(err_type: &str) -> bool {
    RETRYABLE_ERROR_TYPES.contains(&err_type)
}

pub(crate) fn parse_retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim();
    let secs = raw.parse::<f64>().ok()?;
    if !secs.is_finite() || secs <= 0.0 {
        return None;
    }
    Some(((secs * 1_000.0) as u64).clamp(250, MAX_RETRY_AFTER_MS))
}

async fn jittered_sleep_ms(base_ms: u64) {
    let jitter = rand::thread_rng().gen_range(-(RETRY_JITTER_MS as i64)..=RETRY_JITTER_MS as i64);
    let delay = (base_ms as i64 + jitter).max(0) as u64;
    tokio::time::sleep(Duration::from_millis(delay)).await;
}

/// POST to /chat/completions with retry logic. Used by `summarize_with_llm`
/// and the agent loop's compaction pipeline.
pub async fn post_chat_completions_compact(
    http_client: &reqwest::Client,
    base_url: &str,
    headers: reqwest::header::HeaderMap,
    body: Value,
) -> Result<reqwest::Response, String> {
    post_compact(http_client, base_url, "/chat/completions", headers, body, &[]).await
}

async fn post_compact(
    http_client: &reqwest::Client,
    base_url: &str,
    chat_path: &str,
    headers: reqwest::header::HeaderMap,
    body: Value,
    secrets: &[String],
) -> Result<reqwest::Response, String> {
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let url = format!("{}{}", base_url.trim_end_matches('/'), chat_path);
    let mut last_err = String::from("LLM request failed");
    let max_attempts = RETRY_DELAYS_MS.len();
    for (attempt, &backoff_ms) in RETRY_DELAYS_MS.iter().enumerate() {
        let resp = http_client.post(&url).headers(headers.clone()).json(&body).send().await;
        let retry_delay_ms = match resp {
            Ok(r) => {
                if r.status().is_success() {
                    return Ok(r);
                }
                let status = r.status();
                let retry_after = parse_retry_after_ms(r.headers());
                let text = r.text().await.unwrap_or_default();
                let err_type = classify_error(&text).unwrap_or_default();
                let retryable = matches!(status.as_u16(), 429 | 500 | 502 | 503 | 504)
                    || is_retryable(&err_type);
                last_err =
                    sanitize_secret_text(&format!("LLM HTTP {}: {}", status, text), &secret_refs);
                if !retryable || attempt + 1 >= max_attempts {
                    return Err(last_err);
                }
                retry_after.unwrap_or(backoff_ms)
            },
            Err(e) => {
                last_err = sanitize_secret_text(&format!("LLM request error: {}", e), &secret_refs);
                if attempt + 1 >= max_attempts {
                    return Err(last_err);
                }
                backoff_ms
            },
        };
        jittered_sleep_ms(retry_delay_ms).await;
    }
    Err(last_err)
}

// ---------------------------------------------------------------------------
// Evaluation / threshold
// ---------------------------------------------------------------------------

pub fn compact_trigger_threshold(spec: &ModelSpec) -> usize {
    let capacity = usable_window(spec);
    let ratio = compact_ratio_for_window(spec.context_window);
    let buffer = safety_buffer_for_window(spec.context_window);
    let by_ratio = ((capacity as f64) * ratio) as usize;
    let by_buffer = capacity.saturating_sub(buffer);
    by_ratio.min(by_buffer).max(1)
}

/// Evaluate whether the message list has crossed the compaction trigger
/// threshold for the given model spec.
pub fn evaluate(messages: &[StoredMessage], spec: &ModelSpec) -> CompactDecision {
    let used: usize =
        messages.iter().map(|m| estimate_stored_message(&m.role, &m.content, spec)).sum();
    let capacity = usable_window(spec);
    let trigger_at = compact_trigger_threshold(spec);
    CompactDecision { capacity, trigger_at, should_compact: used >= trigger_at }
}

/// Evaluate whether the message list (including optional system prompt and
/// tool definitions) has crossed the compaction trigger threshold.
pub fn evaluate_with_overhead(
    messages: &[StoredMessage],
    system_prompt: Option<&str>,
    tools: Option<&Value>,
    spec: &ModelSpec,
) -> CompactDecision {
    let used = count_projected_tokens(messages, system_prompt, tools, spec);
    let capacity = usable_window(spec);
    let trigger_at = compact_trigger_threshold(spec);
    CompactDecision { capacity, trigger_at, should_compact: used >= trigger_at }
}

/// Estimate total tokens for the given message list including system prompt
/// and tool definitions, using the exact same projection as `build_llm_messages`.
pub fn count_projected_tokens(
    messages: &[StoredMessage],
    system_prompt: Option<&str>,
    tools: Option<&Value>,
    spec: &ModelSpec,
) -> usize {
    let chat_msgs = crate::loop_runner::project_messages(messages, system_prompt);
    let msg_tokens = count_chat_messages(&chat_msgs, spec);
    let tool_tokens = tools.map(|t| count_tools_tokens(t, spec)).unwrap_or(0);
    msg_tokens + tool_tokens
}

pub fn resolve_model_spec(settings: &Value) -> ModelSpec {
    let provider = settings.get("provider").and_then(|v| v.as_str()).unwrap_or("OPEN_AI");
    let model = settings.get("model").and_then(|v| v.as_str()).unwrap_or("gpt-4o-mini");
    let override_window =
        settings.get("contextWindowOverride").and_then(|v| v.as_u64()).map(|n| n as usize);
    apply_overrides(resolve_spec(provider, model), override_window)
}

// ---------------------------------------------------------------------------
// Tokenizer family cache (per-session)
// ---------------------------------------------------------------------------

/// Tokenizer family cache, keyed by session_id. Once a session has been
/// resolved, subsequent calls force the same TokenizerFamily even if the
/// caller's settings (provider/model) drift mid-session. This prevents
/// context-usage percentage from jumping when the model picker is changed
/// or when settings are partially reloaded, which previously produced the
/// observed 62% -> 60% regression mid-loop.
static SESSION_TOKENIZER_CACHE: OnceLock<Mutex<HashMap<String, (String, TokenizerFamily)>>> =
    OnceLock::new();
const MAX_TOKENIZER_CACHE_ENTRIES: usize = 256;

pub fn resolve_model_spec_for_session(session_id: &str, settings: &Value) -> ModelSpec {
    let mut spec = resolve_model_spec(settings);
    let cache = SESSION_TOKENIZER_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    let model_key = spec.model_id.clone();
    match map.get(session_id) {
        Some((cached_model, locked)) if cached_model == &model_key => {
            spec.tokenizer = *locked;
        },
        _ => {
            if map.len() >= MAX_TOKENIZER_CACHE_ENTRIES {
                map.clear();
            }
            map.insert(session_id.to_string(), (model_key, spec.tokenizer));
        },
    }
    spec
}

// ---------------------------------------------------------------------------
// Split-point helpers
// ---------------------------------------------------------------------------

fn assistant_has_tool_calls(message: &StoredMessage) -> bool {
    message.role == "assistant"
        && serde_json::from_str::<Value>(&message.content)
            .ok()
            .and_then(|v| v.get("tool_calls").cloned())
            .and_then(|tc| tc.as_array().map(|a| !a.is_empty()))
            .unwrap_or(false)
}

fn is_safe_boundary(messages: &[StoredMessage], split: usize) -> bool {
    if split == 0 || split > messages.len() {
        return false;
    }
    let curr_role = messages.get(split).map(|m| m.role.as_str()).unwrap_or("");
    let prev = &messages[split - 1];
    curr_role != "tool" && !assistant_has_tool_calls(prev)
}

/// Find a safe split point that preserves the (assistant+tool_calls, tool...)
/// pairing invariant. Walks backward from `proposed_split` while the boundary
/// would orphan a tool message or sever a tool_calls -> tool group.
pub fn safe_split_index(messages: &[StoredMessage], proposed_split: usize) -> usize {
    let mut split = proposed_split.min(messages.len());
    while split > 0 && !is_safe_boundary(messages, split) {
        split -= 1;
    }
    split
}

/// Forward fallback for tool-heavy histories where backward scan collapses
/// to zero. Starting at `proposed_split`, walks forward until finding a
/// boundary that does not split assistant tool_calls from following tool
/// messages.
pub fn safe_split_index_forward(messages: &[StoredMessage], proposed_split: usize) -> usize {
    let start = proposed_split.min(messages.len());
    (start..=messages.len()).find(|split| is_safe_boundary(messages, *split)).unwrap_or(0)
}

/// Compute a target split that keeps the last N user/assistant pairs intact.
pub fn target_split_keeping_pairs(messages: &[StoredMessage], keep_pairs: usize) -> usize {
    let mut pairs_seen = 0usize;
    for (idx, m) in messages.iter().enumerate().rev() {
        if m.role == "user" {
            pairs_seen += 1;
            if pairs_seen >= keep_pairs {
                return idx;
            }
        }
    }
    0
}

pub(crate) fn is_compact_boundary_entry(role: &str, content: &str) -> bool {
    role == "system"
        && serde_json::from_str::<Value>(content)
            .ok()
            .and_then(|v| v.get("_compact_boundary").and_then(|b| b.as_bool()))
            .unwrap_or(false)
}

fn boundary_compacted_through_id(content: &str) -> Option<String> {
    serde_json::from_str::<Value>(content)
        .ok()
        .and_then(|v| v.get("compacted_through_id").and_then(|x| x.as_str()).map(str::to_owned))
        .filter(|s| !s.is_empty())
}

/// Filter `StoredMessage` list to keep the latest compact boundary followed by
/// all messages after its `compacted_through_id` cursor (preserving kept recent
/// turns that were written before the boundary row was appended). Legacy
/// boundaries without `compacted_through_id` fall back to slicing from the
/// boundary index onward.
pub fn filter_to_post_boundary(messages: Vec<StoredMessage>) -> Vec<StoredMessage> {
    let Some(last_idx) =
        messages.iter().rposition(|msg| is_compact_boundary_entry(&msg.role, &msg.content))
    else {
        return messages;
    };
    if let Some(through_id) = boundary_compacted_through_id(&messages[last_idx].content) {
        if let Some(cut_idx) = messages.iter().position(|msg| msg.id == through_id) {
            let mut active = Vec::with_capacity(messages.len().saturating_sub(cut_idx));
            active.push(messages[last_idx].clone());
            for (idx, msg) in messages.into_iter().enumerate() {
                if idx <= cut_idx || idx == last_idx {
                    continue;
                }
                if is_compact_boundary_entry(&msg.role, &msg.content) {
                    continue;
                }
                active.push(msg);
            }
            return active;
        }
    }
    messages[last_idx..].to_vec()
}

/// Tuple variant of [`filter_to_post_boundary`] shared with `loop_runner`.
pub(crate) fn filter_tuples_to_post_boundary(
    messages: Vec<(String, String, String)>,
) -> Vec<(String, String, String)> {
    let Some(last_idx) =
        messages.iter().rposition(|(_, role, content)| is_compact_boundary_entry(role, content))
    else {
        return messages;
    };
    if let Some(through_id) = boundary_compacted_through_id(&messages[last_idx].2) {
        if let Some(cut_idx) = messages.iter().position(|(id, _, _)| id == &through_id) {
            let mut active = Vec::with_capacity(messages.len().saturating_sub(cut_idx));
            active.push(messages[last_idx].clone());
            for (idx, msg) in messages.into_iter().enumerate() {
                if idx <= cut_idx || idx == last_idx {
                    continue;
                }
                if is_compact_boundary_entry(&msg.1, &msg.2) {
                    continue;
                }
                active.push(msg);
            }
            return active;
        }
    }
    messages[last_idx..].to_vec()
}

// ---------------------------------------------------------------------------
// LLM summarization
// ---------------------------------------------------------------------------

pub const COMPACT_SYSTEM_PROMPT: &str =
    "Summarize this conversation so it can continue without the full history.

Output exactly this Markdown structure, keeping all sections even if empty:

## What We Were Doing
- [The user's goal and current task — one or two sentences]

## What We Found / Did
- [Key results, queries run, data discovered, decisions made]

## Next Steps
- [What to do next, or \"(none)\"]

## Critical Details
- [Exact names to preserve: connections, indexes, fields, query strings, error messages]

Rules:
- Bullets only, no prose.
- Preserve exact identifiers verbatim.
- Do not mention this summary process.";

pub async fn summarize_with_llm(
    messages_to_summarize: &[StoredMessage],
    settings: &Value,
) -> Result<String, String> {
    let chat_msgs: Vec<Value> = messages_to_summarize
        .iter()
        .map(|m| json!({"role": m.role, "content": m.content}))
        .collect();

    let api_style = resolve_api_style(settings);
    let openai_formatter = OpenAIChatFormatter::new();
    let responses_formatter = OpenAIResponsesFormatter::new();
    let formatter: &dyn ChatFormatter = match api_style {
        "anthropic-messages" => &AnthropicChatFormatter,
        "responses" => &responses_formatter,
        _ => &openai_formatter,
    };
    let model = settings.get("model").and_then(|v| v.as_str()).unwrap_or("gpt-4o-mini");
    let spec = resolve_model_spec(settings);
    // Keep summarization payload safely inside the model's input window (~70% usable chars).
    let max_input_chars = usable_window(&spec).saturating_mul(2).clamp(16_000, 400_000);
    let mut user_msg_text = serde_json::to_string(&chat_msgs).unwrap_or_default();
    if user_msg_text.len() > max_input_chars {
        let half = max_input_chars / 2;
        let head_end = user_msg_text.floor_char_boundary(half);
        let tail_start = user_msg_text.ceil_char_boundary(user_msg_text.len().saturating_sub(half));
        user_msg_text = format!(
            "{}\n...[middle truncated for compaction]...\n{}",
            &user_msg_text[..head_end],
            &user_msg_text[tail_start..]
        );
    }
    let llm_messages = vec![LlmMessage {
        role: "user".into(),
        text_content: user_msg_text,
        tool_calls: None,
        tool_call_id: None,
        thinking: None,
        thinking_blocks: None,
    }];
    let mut options = ChatRequestOptions::from_settings(settings);
    options.reasoning_effort = ReasoningEffort::Off;
    options.max_output_tokens = Some(options.max_output_tokens.unwrap_or(2_048).min(4_096));
    options.enable_prompt_cache = false;
    options.include_usage = false;
    let body = formatter.build_request_with_options(
        model,
        Some(COMPACT_SYSTEM_PROMPT),
        &llm_messages,
        None,
        false,
        &options,
    );

    let base_url = get_base_url(settings);
    let headers = build_headers(settings)?;
    let http_client = try_create_provider_http_client(settings)?;
    let secrets = collect_sensitive_values(settings);
    let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    let resp =
        post_compact(&http_client, &base_url, formatter.chat_path(), headers, body, &secrets)
            .await?;
    let payload: Value =
        resp.json().await.map_err(|e| sanitize_secret_text(&e.to_string(), &secret_refs))?;
    if !payload["error"].is_null()
        || matches!(
            payload["choices"][0]["finish_reason"].as_str(),
            Some("length" | "content_filter")
        )
        || matches!(
            payload["stop_reason"].as_str(),
            Some("max_tokens" | "refusal" | "model_context_window_exceeded")
        )
    {
        return Err("LLM did not complete the summary".into());
    }
    let summary = formatter.extract_non_streaming_text(&payload);
    let summary = summary.trim().to_owned();
    if summary.is_empty() {
        return Err("LLM returned an empty or incomplete summary".to_string());
    }
    Ok(summary)
}

// ---------------------------------------------------------------------------
// Boundary payload
// ---------------------------------------------------------------------------

pub fn build_boundary_payload(
    summary: &str,
    pre_tokens: usize,
    post_tokens: usize,
    trigger: &str,
) -> String {
    build_boundary_payload_with_cursor(summary, pre_tokens, post_tokens, trigger, None)
}

pub fn build_boundary_payload_with_cursor(
    summary: &str,
    pre_tokens: usize,
    post_tokens: usize,
    trigger: &str,
    compacted_through_id: Option<&str>,
) -> String {
    let compacted_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut obj = json!({
        "_compact_boundary": true,
        "trigger": trigger,
        "summary": summary,
        "pre_tokens": pre_tokens,
        "post_tokens": post_tokens,
        "compacted_at": compacted_at,
    });
    if let Some(id) = compacted_through_id.filter(|s| !s.is_empty()) {
        obj["compacted_through_id"] = Value::String(id.to_owned());
    }
    obj.to_string()
}

struct CompactingPhaseGuard<'a, E: EventEmitter> {
    emitter: Option<&'a E>,
    session_id: String,
}

impl<E: EventEmitter> Drop for CompactingPhaseGuard<'_, E> {
    fn drop(&mut self) {
        if let Some(emitter) = self.emitter {
            emitter.emit(
                "agent-loop-compacting",
                json!({
                    "session_id": self.session_id,
                    "phase": "end",
                }),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Insert compact boundary (via SessionStore trait)
// ---------------------------------------------------------------------------

async fn insert_compact_boundary<S: SessionStore>(
    store: &S,
    session_id: &str,
    _removed_ids: &[String],
    boundary_payload: &str,
) -> Result<(), String> {
    // Messages before the boundary are NOT deleted — they are differentiated
    // by the `_compact_boundary` tag. `build_llm_messages` filters them out
    // by skipping everything before the last boundary. Keeping old messages
    // preserves conversation history for UI display and audit trails.
    store.write_message(&new_id(), session_id, "system", boundary_payload).await?;

    Ok(())
}

// ---------------------------------------------------------------------------
// Inner compaction logic (generic over SessionStore + EventEmitter)
// ---------------------------------------------------------------------------

/// Auto-compaction split fallback strategy:
/// 1) Try backward-safe split with KEEP_LAST_PAIRS=4.
/// 2) If it collapses to zero, retry with keep_pairs 2, then 1.
/// 3) If still zero, do a forward walk from the keep_pairs=1 proposed split. Emits
///    `agent-loop-compacting` phase start/end around summarize_with_llm.
async fn run_compact_inner<S: SessionStore, E: EventEmitter>(
    session_id: &str,
    settings: &Value,
    store: &S,
    emitter: Option<&E>,
    trigger: &str,
    force: bool,
) -> Result<Option<CompactionInfo>, String> {
    let raw_messages = if force {
        store.load_all_messages(session_id).await?
    } else {
        store.load_messages_for_compact(session_id).await?
    };
    let messages = filter_to_post_boundary(raw_messages);
    let spec = resolve_model_spec_for_session(session_id, settings);
    let system_prompt = settings.get("systemPrompt").and_then(|v| v.as_str());
    let tools = settings.get("tools");
    let decision = evaluate_with_overhead(&messages, system_prompt, tools, &spec);
    if !force && !decision.should_compact {
        return Ok(None);
    }

    let keep_candidates: [usize; 3] = [KEEP_LAST_PAIRS, 2, 1];
    let split_result = keep_candidates.iter().find_map(|keep_pairs| {
        let proposed = target_split_keeping_pairs(&messages, *keep_pairs);
        let split = safe_split_index(&messages, proposed);
        (split > 0).then_some((split, *keep_pairs, proposed))
    });

    let (split, fallback_keep_pairs) = if let Some((split, keep_pairs, _)) = split_result {
        let fallback = (keep_pairs != KEEP_LAST_PAIRS).then_some(keep_pairs);
        (split, fallback)
    } else {
        let fallback_keep = 1usize;
        let fallback_proposed = target_split_keeping_pairs(&messages, fallback_keep);
        let forward_split = safe_split_index_forward(&messages, fallback_proposed);
        if forward_split == 0 {
            let warning_message = "Context compaction failed: history has too many consecutive tool calls — consider clearing the session or asking a more focused question";
            if let Some(emitter) = emitter {
                emitter.emit(
                    "agent-loop-warning",
                    json!({
                        "session_id": session_id,
                        "warning": warning_message,
                    }),
                );
            }
            return Err(warning_message.to_string());
        }
        (forward_split, Some(fallback_keep))
    };

    if split == 0 {
        return Err("compact: cannot find safe split".to_string());
    }

    let to_summarize = &messages[..split];
    let pre_tokens = count_projected_tokens(&messages, system_prompt, tools, &spec);

    if let Some(emitter) = emitter {
        emitter.emit(
            "agent-loop-compacting",
            json!({
                "session_id": session_id,
                "phase": "start",
            }),
        );
    }
    let _phase_guard = CompactingPhaseGuard { emitter, session_id: session_id.to_string() };
    let summary = summarize_with_llm(to_summarize, settings).await?;
    drop(_phase_guard);

    // Boundaries sort first in the projection but were appended after the retained turns.
    // Never use that physical row as the cursor when re-summarizing just the boundary.
    let compacted_through_id = to_summarize.last().and_then(|m| {
        if is_compact_boundary_entry(&m.role, &m.content) {
            boundary_compacted_through_id(&m.content).or_else(|| Some(m.id.clone()))
        } else {
            Some(m.id.clone())
        }
    });
    let summary_tokens = estimate_stored_message("system", &summary, &spec);
    let kept_tokens = count_projected_tokens(&messages[split..], system_prompt, tools, &spec);
    let post_tokens = summary_tokens + kept_tokens;
    let payload = build_boundary_payload_with_cursor(
        &summary,
        pre_tokens,
        post_tokens,
        trigger,
        compacted_through_id.as_deref(),
    );
    let ids_to_remove: Vec<String> = to_summarize.iter().map(|m| m.id.clone()).collect();
    let removed_count = ids_to_remove.len();
    insert_compact_boundary(store, session_id, &ids_to_remove, &payload).await?;

    Ok(Some(CompactionInfo {
        trigger: trigger.to_string(),
        pre_tokens,
        post_tokens,
        removed_count,
        fallback_keep_pairs,
    }))
}

// ---------------------------------------------------------------------------
// Public entry points
// ---------------------------------------------------------------------------

/// Auto-compaction triggered by crossing the threshold.  Emits compacting
/// start/end events around LLM summarization.  Returns `None` when the
/// threshold has not been crossed.
pub async fn run_compact_with_events<S: SessionStore, E: EventEmitter>(
    session_id: &str,
    settings: &Value,
    store: &S,
    emitter: &E,
) -> Result<Option<CompactionInfo>, String> {
    run_compact_inner(session_id, settings, store, Some(emitter), "auto", false).await
}

/// User-forced compaction: bypasses should_compact, tags boundary as "manual",
/// and emits compacting:start/end events.
pub async fn run_compact_manual<S: SessionStore, E: EventEmitter>(
    session_id: &str,
    settings: &Value,
    store: &S,
    emitter: &E,
) -> Result<Option<CompactionInfo>, String> {
    run_compact_inner(session_id, settings, store, Some(emitter), "manual", true).await
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // ── safety_buffer_for_window ──

    #[test]
    fn safety_buffer_below_32k() {
        assert_eq!(safety_buffer_for_window(1000), 2_000);
        assert_eq!(safety_buffer_for_window(8_192), 2_000);
        assert_eq!(safety_buffer_for_window(31_999), 2_000);
    }

    #[test]
    fn safety_buffer_32k_to_200k() {
        assert_eq!(safety_buffer_for_window(32_000), 4_000);
        assert_eq!(safety_buffer_for_window(128_000), 4_000);
        assert_eq!(safety_buffer_for_window(199_999), 4_000);
    }

    #[test]
    fn safety_buffer_200k_plus() {
        assert_eq!(safety_buffer_for_window(200_000), 8_000);
        assert_eq!(safety_buffer_for_window(1_000_000), 8_000);
    }

    // ── compact_ratio_for_window ──

    #[test]
    fn compact_ratio_below_100k() {
        assert_eq!(compact_ratio_for_window(1_000), 0.75);
        assert_eq!(compact_ratio_for_window(8_192), 0.75);
        assert_eq!(compact_ratio_for_window(99_999), 0.75);
    }

    #[test]
    fn compact_ratio_100k_plus() {
        assert_eq!(compact_ratio_for_window(100_000), 0.85);
        assert_eq!(compact_ratio_for_window(200_000), 0.85);
    }

    // ── compact_trigger_threshold with ModelSpec ──

    #[test]
    fn trigger_small_window_ollama_default() {
        let spec = ModelSpec {
            model_id: "llama3".into(),
            context_window: 8_192,
            output_reserve: 2_048,
            tokenizer: TokenizerFamily::Generic,
        };
        let trigger = compact_trigger_threshold(&spec);
        // capacity = 6144, buffer = 2000, ratio = 0.75
        // by_buffer (4144) wins over by_ratio (4608) → compact at ~4.1K
        assert_eq!(trigger, 4_144, "small window: buffer (2K) should win over ratio");
        assert!(trigger > 2_000, "must not trigger at near-zero tokens");
    }

    #[test]
    fn trigger_large_window_gpt4o() {
        let spec = ModelSpec {
            model_id: "gpt-4o".into(),
            context_window: 128_000,
            output_reserve: 16_000,
            tokenizer: TokenizerFamily::OpenAiO200k,
        };
        let trigger = compact_trigger_threshold(&spec);
        assert!(trigger > 80_000, "128K window should have generous trigger");
    }

    #[test]
    fn trigger_huge_window_gpt41() {
        let spec = ModelSpec {
            model_id: "gpt-4.1".into(),
            context_window: 1_047_576,
            output_reserve: 32_000,
            tokenizer: TokenizerFamily::OpenAiO200k,
        };
        let trigger = compact_trigger_threshold(&spec);
        let capacity = usable_window(&spec); // ~1,015,576
        let expected_ratio = ((capacity as f64) * 0.85) as usize;
        assert_eq!(trigger, expected_ratio, "huge window: ratio (0.85) should win");
    }

    #[tokio::test]
    async fn anthropic_compaction_uses_native_messages_and_keeps_text_blocks() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&stream).lines();
            assert!(lines.next().unwrap().unwrap().starts_with("POST /v1/messages "));
            let headers: Vec<String> =
                lines.map(Result::unwrap).take_while(|line| !line.is_empty()).collect();
            assert!(headers.iter().any(|line| line == "anthropic-version: 2023-06-01"));
            assert!(headers.iter().any(|line| line == "x-api-key: synthetic"));
            let body = r#"{"content":[{"type":"text","text":"First"},{"type":"thinking","thinking":"skip"},{"type":"text","text":"Second"}]}"#;
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
        });
        let settings = json!({
            "apiCompatibility": "anthropic",
            "apiKey": "synthetic",
            "model": "fixture",
            "baseUrl": format!("http://{address}"),
            "proxyMode": "none",
            "followProviderRedirects": false
        });
        let messages = [StoredMessage {
            id: "first".into(),
            role: "user".into(),
            content: "old context".into(),
        }];
        let summary =
            tokio::time::timeout(Duration::from_secs(2), summarize_with_llm(&messages, &settings))
                .await
                .unwrap()
                .unwrap();
        assert_eq!(summary, "First\nSecond");
        server.join().unwrap();
    }

    #[test]
    fn post_boundary_cursor_keeps_recent_turns_and_drops_compacted_prefix() {
        let msgs = vec![
            StoredMessage { id: "m1".into(), role: "user".into(), content: "old 1".into() },
            StoredMessage { id: "m2".into(), role: "assistant".into(), content: "old 2".into() },
            StoredMessage { id: "m3".into(), role: "user".into(), content: "kept 1".into() },
            StoredMessage { id: "m4".into(), role: "assistant".into(), content: "kept 2".into() },
            StoredMessage {
                id: "b1".into(),
                role: "system".into(),
                content: build_boundary_payload_with_cursor(
                    "summary of m1..m2",
                    500,
                    80,
                    "auto",
                    Some("m2"),
                ),
            },
            StoredMessage { id: "m5".into(), role: "user".into(), content: "new turn".into() },
        ];
        let tuples: Vec<(String, String, String)> =
            msgs.iter().map(|m| (m.id.clone(), m.role.clone(), m.content.clone())).collect();
        let post = filter_to_post_boundary(msgs);
        let ids: Vec<&str> = post.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["b1", "m3", "m4", "m5"]);

        let post_tuples = filter_tuples_to_post_boundary(tuples);
        let tuple_ids: Vec<&str> = post_tuples.iter().map(|(id, _, _)| id.as_str()).collect();
        assert_eq!(tuple_ids, vec!["b1", "m3", "m4", "m5"]);
    }

    #[test]
    fn evaluate_with_overhead_does_not_retrigger_after_compacting() {
        let spec = ModelSpec {
            model_id: "gpt-4o".into(),
            context_window: 16_000,
            output_reserve: 4_000,
            tokenizer: TokenizerFamily::OpenAiO200k,
        };
        let huge_old = "x ".repeat(8_000);
        let msgs = vec![
            StoredMessage { id: "m1".into(), role: "user".into(), content: huge_old },
            StoredMessage { id: "m2".into(), role: "user".into(), content: "kept turn".into() },
            StoredMessage {
                id: "b1".into(),
                role: "system".into(),
                content: build_boundary_payload_with_cursor(
                    "concise summary",
                    9000,
                    120,
                    "auto",
                    Some("m1"),
                ),
            },
        ];
        let post = filter_to_post_boundary(msgs);
        assert_eq!(post.len(), 2);
        let decision = evaluate_with_overhead(&post, Some("System prompt"), None, &spec);
        assert!(
            !decision.should_compact,
            "post-boundary messages should not immediately re-trigger compaction"
        );
    }
}

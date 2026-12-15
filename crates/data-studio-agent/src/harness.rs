// ---------------------------------------------------------------------------
// LLM-harness — single-step agent execution, config validation, model listing.
// ---------------------------------------------------------------------------
//
// This module provides non-Tauri, library-level wrappers around the async-openai
// and raw-HTTP (Anthropic) streaming APIs.  Callers supply plain parameters
// instead of Tauri state / window handles, and receive aggregated results.
// Streaming deltas are accumulated and returned in a single JSON `Value`.

use std::time::{Duration, Instant};

use async_openai::{
    config::OpenAIConfig,
    types::chat::{
        ChatCompletionMessageToolCall, ChatCompletionRequestMessage, ChatCompletionTools,
        CreateChatCompletionRequestArgs, FinishReason,
    },
    Client,
};
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    chat_formatter::{
        AnthropicChatFormatter, ChatFormatter, ChatRequestOptions, LlmMessage, OpenAIChatFormatter,
        OpenAIResponsesFormatter,
    },
    common::http_client::{
        create_provider_http_client, create_provider_http_client_with_timeout,
        sanitize_secret_text, try_create_provider_http_client_with_timeout,
    },
    common::sse::drain_event_blocks,
    provider_adapter,
    reasoning::ReasoningEffort,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    Auth,
    Tls,
    Proxy,
    Timeout,
    Network,
    NotFound,
    RateLimit,
    ContextLength,
    Server,
    InvalidConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionTestResult {
    pub valid: bool,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub error_category: Option<ErrorCategory>,
    pub model_count: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelProbeResult {
    pub model: String,
    pub status: String,
    pub latency_ms: u64,
    pub error: Option<String>,
    pub error_category: Option<ErrorCategory>,
}

pub fn is_context_length_error(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("prompt is too long")
        || lower.contains("context window")
        || lower.contains("too many tokens")
        || lower.contains("exceeds the model's maximum context")
        || lower.contains("request too large")
}

pub fn classify_http_error(status: reqwest::StatusCode, body: &str) -> ErrorCategory {
    if status.as_u16() == 400 && is_context_length_error(body) {
        return ErrorCategory::ContextLength;
    }
    if status.as_u16() == 413 {
        return ErrorCategory::ContextLength;
    }
    classify_http_status(status)
}

pub fn classify_error_message(message: &str) -> ErrorCategory {
    if is_context_length_error(message) {
        return ErrorCategory::ContextLength;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("401")
        || lower.contains("403")
        || lower.contains("authentication_error")
        || lower.contains("invalid api key")
        || lower.contains("unauthorized")
    {
        return ErrorCategory::Auth;
    }
    if lower.contains("429")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
        || lower.contains("overloaded")
    {
        return ErrorCategory::RateLimit;
    }
    if lower.contains("proxy") || lower.contains("socks") {
        return ErrorCategory::Proxy;
    }
    if lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("handshake")
        || lower.contains("unknownissuer")
    {
        return ErrorCategory::Tls;
    }
    if lower.contains("timed out") || lower.contains("timeout") {
        return ErrorCategory::Timeout;
    }
    if lower.contains("404") || lower.contains("model_not_found") {
        return ErrorCategory::NotFound;
    }
    if lower.contains("500")
        || lower.contains("502")
        || lower.contains("503")
        || lower.contains("504")
        || lower.contains("service_unavailable")
    {
        return ErrorCategory::Server;
    }
    if lower.contains("400") || lower.contains("invalid_request") || lower.contains("422") {
        return ErrorCategory::InvalidConfig;
    }
    ErrorCategory::Network
}

pub(crate) fn classify_http_status(status: reqwest::StatusCode) -> ErrorCategory {
    match status.as_u16() {
        401 | 403 => ErrorCategory::Auth,
        404 | 405 => ErrorCategory::NotFound,
        429 => ErrorCategory::RateLimit,
        400 | 422 => ErrorCategory::InvalidConfig,
        413 => ErrorCategory::ContextLength,
        500..=599 => ErrorCategory::Server,
        _ => ErrorCategory::Network,
    }
}

pub(crate) fn classify_reqwest_error(err: &reqwest::Error) -> ErrorCategory {
    if err.is_timeout() {
        return ErrorCategory::Timeout;
    }
    let lower = err.to_string().to_ascii_lowercase();
    if lower.contains("proxy") || lower.contains("socks") {
        return ErrorCategory::Proxy;
    }
    if lower.contains("certificate")
        || lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("handshake")
        || lower.contains("unknownissuer")
    {
        return ErrorCategory::Tls;
    }
    ErrorCategory::Network
}

fn sanitize_settings_error(msg: &str, settings: &Value) -> String {
    let secrets = provider_adapter::collect_sensitive_values(settings);
    let refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
    sanitize_secret_text(msg, &refs)
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Redact the API key from error messages so secrets never leak into logs or
/// the UI.  Only replaces when the key is non-empty and ≥ 8 characters so
/// short placeholder keys don't trigger false positives.
fn sanitize_error(msg: String, api_key: &str) -> String {
    if api_key.is_empty() || api_key.len() < 8 {
        return msg;
    }
    msg.replace(api_key, "[REDACTED]")
}

/// Build a minimal settings Value from provider / base-URL / api-key / proxy,
/// suitable for passing to `provider_adapter` and `create_provider_http_client*`.
fn make_settings(
    provider: &str,
    base_url: Option<String>,
    api_key: &str,
    proxy_mode: Option<&str>,
    http_proxy: Option<&str>,
) -> Value {
    json!({
        "apiCompatibility": provider_adapter::map_to_api_compatibility(provider),
        "baseUrl": base_url,
        "apiKey": api_key,
        "proxyMode": proxy_mode.unwrap_or("system"),
        "httpProxy": http_proxy,
    })
}

// ---------------------------------------------------------------------------
// Single-step agent execution
// ---------------------------------------------------------------------------

/// Send a single (non-loop) LLM request and collect the streaming response.
///
/// Supports both **OpenAI-compatible** providers (via `async-openai`) and
/// **Anthropic** (via raw HTTP SSE parsing).
///
/// Returns a JSON object with keys:
/// - `"finishReason"` — `"stop"`, `"tool_calls"`, `"length"`, or `"content_filter"`
/// - `"content"` — the full text content accumulated during streaming
/// - `"toolCalls"` — array of `{ id, name, arguments }` objects
pub async fn run_agent_step(
    provider: String,
    model: String,
    messages: Vec<Value>,
    tools: Vec<Value>,
    http_proxy: Option<String>,
    proxy_mode: Option<String>,
    api_key: String,
    base_url: Option<String>,
) -> Result<Value, String> {
    let settings =
        make_settings(&provider, base_url, &api_key, proxy_mode.as_deref(), http_proxy.as_deref());
    let normalized_base_url = provider_adapter::get_base_url(&settings);

    // -----------------------------------------------------------------------
    // Anthropic streaming path — raw HTTP request with SSE parsing
    // -----------------------------------------------------------------------
    let api_compat = provider_adapter::map_to_api_compatibility(&provider);
    if api_compat == "anthropic" {
        return run_anthropic_stream(&model, &messages, &settings, &normalized_base_url).await;
    }

    // -----------------------------------------------------------------------
    // OpenAI-compatible path via async-openai
    // -----------------------------------------------------------------------
    run_openai_stream(&model, messages, tools, &settings, &api_key, &normalized_base_url).await
}

/// Anthropic SSE streaming path (raw HTTP, no SDK dependency).
async fn run_anthropic_stream(
    model: &str,
    messages: &[Value],
    settings: &Value,
    normalized_base_url: &str,
) -> Result<Value, String> {
    let http_client = create_provider_http_client(settings);
    let headers = provider_adapter::build_headers(settings)?;

    let anthropic_url = format!("{}{}", normalized_base_url.trim_end_matches('/'), "/messages");

    // Build Anthropic request body — filter system messages out of the
    // messages array (Anthropic API rejects role="system") and use the
    // first one as the top-level "system" parameter.
    let system_parts: Vec<&str> = messages
        .iter()
        .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("system"))
        .filter_map(|m| m.get("content").and_then(|c| c.as_str()))
        .collect();
    let system_text = system_parts.join("\n");
    let mut filtered_messages = messages.to_vec();
    filtered_messages.retain(|m| m.get("role").and_then(|r| r.as_str()) != Some("system"));

    let mut request_body = json!({
        "model": model,
        "messages": filtered_messages,
        "stream": true,
        "max_tokens": 4096,
    });
    if !system_text.is_empty() {
        request_body["system"] = Value::String(system_text);
    }

    let response = http_client
        .post(&anthropic_url)
        .headers(headers)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| format!("Anthropic request failed: {}", e))?;

    let status = response.status();
    if !status.is_success() {
        let text = response.text().await.unwrap_or_default();
        return Err(format!("Anthropic HTTP {}: {}", status, text));
    }

    // Read streaming response — accumulate content, ignore tool calls for now
    let mut stream = response.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let mut full_content = String::new();

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Stream error: {}", e))?;
        buf.extend_from_slice(&bytes);

        // Decode only complete \n\n-terminated blocks. A network chunk can
        // split a multi-byte UTF-8 char; decoding per chunk would corrupt it.
        drain_event_blocks(&mut buf, &mut |event_block: &str| {
            for line in event_block.lines() {
                let line = line.trim();
                if !line.starts_with("data:") {
                    continue;
                }
                let data = line[5..].trim();
                if data == "[DONE]" {
                    break;
                }

                let v: Value = serde_json::from_str(data).unwrap_or(json!({}));
                if v.get("type").and_then(|t| t.as_str()) == Some("content_block_delta") {
                    if let Some(text) =
                        v.get("delta").and_then(|d| d.get("text")).and_then(|t| t.as_str())
                    {
                        full_content.push_str(text);
                    }
                }
            }
            true
        });
    }

    Ok(json!({
        "finishReason": "stop",
        "content": full_content,
        "toolCalls": []
    }))
}

/// OpenAI-compatible streaming path via the `async-openai` crate.
async fn run_openai_stream(
    model: &str,
    messages: Vec<Value>,
    tools: Vec<Value>,
    settings: &Value,
    api_key: &str,
    normalized_base_url: &str,
) -> Result<Value, String> {
    let config = OpenAIConfig::new().with_api_key(api_key).with_api_base(normalized_base_url);
    let http_client = create_provider_http_client(settings);
    let client = Client::with_config(config).with_http_client(http_client);

    let msgs: Vec<ChatCompletionRequestMessage> = serde_json::from_value(Value::Array(messages))
        .map_err(|e| format!("Failed to parse messages: {}", e))?;

    let tool_defs: Vec<ChatCompletionTools> = serde_json::from_value(Value::Array(tools))
        .map_err(|e| format!("Failed to parse tools: {}", e))?;

    let mut builder = CreateChatCompletionRequestArgs::default();
    builder.model(model).stream(true).messages(msgs);

    if !tool_defs.is_empty() {
        builder.tools(tool_defs);
    }

    let request = builder.build().map_err(|e| e.to_string())?;

    let mut stream = client
        .chat()
        .create_stream(request)
        .await
        .map_err(|e| format!("Failed to create stream: {}", e))?;

    let mut tool_calls: Vec<ChatCompletionMessageToolCall> = Vec::new();
    let mut finish_reason_str = String::from("stop");
    let mut full_content = String::new();

    while let Some(result) = stream.next().await {
        match result {
            Ok(response) => {
                if let Some(choice) = response.choices.first() {
                    if let Some(ref content) = choice.delta.content {
                        full_content.push_str(content);
                    }

                    if let Some(ref chunks) = choice.delta.tool_calls {
                        for chunk in chunks {
                            let index = chunk.index as usize;

                            while tool_calls.len() <= index {
                                tool_calls.push(ChatCompletionMessageToolCall {
                                    id: String::new(),
                                    function: Default::default(),
                                });
                            }

                            let tc = &mut tool_calls[index];
                            if let Some(ref id) = chunk.id {
                                tc.id.clone_from(id);
                            }
                            if let Some(ref func) = chunk.function {
                                if let Some(ref name) = func.name {
                                    tc.function.name.clone_from(name);
                                }
                                if let Some(ref args) = func.arguments {
                                    tc.function.arguments.push_str(args);
                                }
                            }
                        }
                    }

                    if let Some(ref reason) = choice.finish_reason {
                        finish_reason_str = match reason {
                            FinishReason::Stop => "stop".to_string(),
                            FinishReason::ToolCalls => "tool_calls".to_string(),
                            FinishReason::Length => "length".to_string(),
                            FinishReason::ContentFilter => "content_filter".to_string(),
                            _ => format!("{:?}", reason).to_lowercase(),
                        };
                    }
                }
            },
            Err(e) => {
                return Err(sanitize_error(format!("Stream error: {}", e), api_key));
            },
        }
    }

    let tool_calls_json: Vec<Value> = tool_calls
        .iter()
        .map(|tc| {
            json!({
                "id": tc.id,
                "name": tc.function.name,
                "arguments": tc.function.arguments
            })
        })
        .collect();

    Ok(json!({
        "finishReason": finish_reason_str,
        "content": full_content,
        "toolCalls": tool_calls_json
    }))
}

// ---------------------------------------------------------------------------
// LLM configuration validation
// ---------------------------------------------------------------------------

/// Validate that an LLM provider can be reached by querying the models
/// endpoint.  Returns `true` on success; returns an error string explaining
/// the HTTP failure.
pub async fn validate_llm_config(
    provider: String,
    api_key: String,
    model: String,
    http_proxy: Option<String>,
    proxy_mode: Option<String>,
    base_url: Option<String>,
) -> Result<bool, String> {
    let _ = model; // consumed for future provider-specific checks
    let settings =
        make_settings(&provider, base_url, &api_key, proxy_mode.as_deref(), http_proxy.as_deref());
    let http_client =
        create_provider_http_client_with_timeout(&settings, Some(Duration::from_secs(30)));
    let normalized_base_url = provider_adapter::get_base_url(&settings);
    let api_compatibility = provider_adapter::map_to_api_compatibility(&provider);

    // Local providers (Ollama) use native API for validation
    if api_compatibility == "local" {
        let url = provider_adapter::get_native_api_url("OLLAMA", &normalized_base_url, "api/tags");
        let response = http_client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Validation request failed: {}", e))?;
        let status = response.status();
        if status.is_success() {
            return Ok(true);
        }
        return Err(format!("HTTP {} — verify Ollama is running.", status.as_u16()));
    }

    // All openai-compatible and anthropic providers: validate via /v1/models
    let url = format!("{}/models", normalized_base_url);

    let request = http_client.get(&url).headers(provider_adapter::build_headers(&settings)?);

    let response = request.send().await.map_err(|e| format!("Validation request failed: {}", e))?;

    let status = response.status();
    if status.is_success() {
        Ok(true)
    } else {
        Err(format!("HTTP {} — verify your API key and provider settings.", status.as_u16()))
    }
}

// ---------------------------------------------------------------------------
// Model listing
// ---------------------------------------------------------------------------

/// List the available models from the configured provider.
///
/// Returns a vector of model ID strings.  The parsing logic is provider-aware
/// (handles OpenAI `data[].id`, Ollama `models[].name`, LM Studio `models[].key`).
pub async fn list_llm_models(
    provider: String,
    api_key: String,
    http_proxy: Option<String>,
    proxy_mode: Option<String>,
    base_url: Option<String>,
) -> Result<Vec<String>, String> {
    let settings =
        make_settings(&provider, base_url, &api_key, proxy_mode.as_deref(), http_proxy.as_deref());
    let http_client =
        create_provider_http_client_with_timeout(&settings, Some(Duration::from_secs(60)));
    let normalized_base_url = provider_adapter::get_base_url(&settings);
    let api_compatibility = provider_adapter::map_to_api_compatibility(&provider);

    let (url, requires_auth) = match api_compatibility {
        "local" => (
            provider_adapter::get_native_api_url("OLLAMA", &normalized_base_url, "api/tags"),
            false,
        ),
        _ => (format!("{}/models", normalized_base_url), !api_key.is_empty()),
    };

    let request = if requires_auth {
        http_client.get(&url).headers(provider_adapter::build_headers(&settings)?)
    } else {
        http_client.get(&url)
    };

    let response = request.send().await.map_err(|e| format!("Failed to list models: {}", e))?;

    if !response.status().is_success() {
        return Err(format!("Failed to list models: HTTP {}", response.status()));
    }

    let payload: Value =
        response.json().await.map_err(|e| format!("Failed to parse models response: {}", e))?;

    Ok(provider_adapter::extract_model_ids(api_compatibility, &payload))
}

// ---------------------------------------------------------------------------
// Enterprise settings-based validation, model discovery & single-model probing
// ---------------------------------------------------------------------------

/// List models using the full enterprise settings contract (`modelsUrl`,
/// `authStyle`, `customHeaders`, `proxyMode`/`httpProxy`/`proxyPassword`,
/// `skipTlsVerify`). Fails closed on invalid manual proxy configs.
pub async fn list_llm_models_from_settings(settings: &Value) -> Result<Vec<String>, String> {
    let http_client =
        try_create_provider_http_client_with_timeout(settings, Some(Duration::from_secs(30)))
            .map_err(|e| sanitize_settings_error(&e, settings))?;
    let headers = provider_adapter::build_headers(settings)
        .map_err(|e| sanitize_settings_error(&e, settings))?;
    let url = provider_adapter::resolve_models_url(settings);
    let api_compatibility =
        settings.get("apiCompatibility").and_then(Value::as_str).unwrap_or("openai-compatible");

    let response =
        http_client.get(&url).headers(headers).send().await.map_err(|e| {
            sanitize_settings_error(&format!("Failed to list models: {}", e), settings)
        })?;

    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(sanitize_settings_error(
            &format!("Failed to list models: HTTP {} {}", status.as_u16(), body.trim()),
            settings,
        ));
    }

    let payload: Value = response.json().await.map_err(|e| {
        sanitize_settings_error(&format!("Failed to parse models response: {}", e), settings)
    })?;

    Ok(provider_adapter::extract_model_ids(api_compatibility, &payload))
}

/// Validate provider settings and return structured latency, model count, and
/// categorized errors with full secret redaction.
pub async fn validate_llm_settings(settings: &Value) -> ConnectionTestResult {
    let started = Instant::now();
    let http_client =
        match try_create_provider_http_client_with_timeout(settings, Some(Duration::from_secs(15)))
        {
            Ok(c) => c,
            Err(e) => {
                let category = if e.to_ascii_lowercase().contains("proxy") {
                    ErrorCategory::Proxy
                } else {
                    ErrorCategory::InvalidConfig
                };
                return ConnectionTestResult {
                    valid: false,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: Some(sanitize_settings_error(&e, settings)),
                    error_category: Some(category),
                    model_count: None,
                };
            },
        };

    let headers = match provider_adapter::build_headers(settings) {
        Ok(h) => h,
        Err(e) => {
            return ConnectionTestResult {
                valid: false,
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(sanitize_settings_error(&e, settings)),
                error_category: Some(ErrorCategory::InvalidConfig),
                model_count: None,
            };
        },
    };

    let url = provider_adapter::resolve_models_url(settings);
    let api_compatibility =
        settings.get("apiCompatibility").and_then(Value::as_str).unwrap_or("openai-compatible");

    let response = match http_client.get(&url).headers(headers).send().await {
        Ok(r) => r,
        Err(e) => {
            let category = classify_reqwest_error(&e);
            return ConnectionTestResult {
                valid: false,
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(sanitize_settings_error(&e.to_string(), settings)),
                error_category: Some(category),
                model_count: None,
            };
        },
    };

    let status = response.status();
    if status.is_success() {
        let model_count =
            response.json::<Value>().await.ok().map(|payload| {
                provider_adapter::extract_model_ids(api_compatibility, &payload).len()
            });
        return ConnectionTestResult {
            valid: true,
            latency_ms: started.elapsed().as_millis() as u64,
            error: None,
            error_category: None,
            model_count,
        };
    }

    // Some gateways (e.g. Azure deployment URLs or minimal proxies) do not expose /models.
    // When a model is configured and /models returns 404/405, verify via a lightweight probe.
    if matches!(status.as_u16(), 404 | 405) {
        if let Some(model) =
            settings.get("model").and_then(Value::as_str).map(str::trim).filter(|m| !m.is_empty())
        {
            let probe = probe_llm_model(settings, model, 10_000).await;
            if probe.status == "ok" {
                return ConnectionTestResult {
                    valid: true,
                    latency_ms: started.elapsed().as_millis() as u64,
                    error: None,
                    error_category: None,
                    model_count: None,
                };
            }
            return ConnectionTestResult {
                valid: false,
                latency_ms: started.elapsed().as_millis() as u64,
                error: probe.error,
                error_category: probe.error_category,
                model_count: None,
            };
        }
    }

    let body = response.text().await.unwrap_or_default();
    let snippet = body.trim().chars().take(240).collect::<String>();
    let message = if snippet.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        format!("HTTP {}: {}", status.as_u16(), snippet)
    };
    ConnectionTestResult {
        valid: false,
        latency_ms: started.elapsed().as_millis() as u64,
        error: Some(sanitize_settings_error(&message, settings)),
        error_category: Some(classify_http_status(status)),
        model_count: None,
    }
}

/// Send a minimal non-streaming probe request for a single model using the
/// resolved wire protocol (`completions`, `responses`, or `anthropic-messages`).
pub async fn probe_llm_model(settings: &Value, model: &str, timeout_ms: u64) -> ModelProbeResult {
    let started = Instant::now();
    let trimmed_model = model.trim();
    if trimmed_model.is_empty() {
        return ModelProbeResult {
            model: model.to_string(),
            status: "failed".into(),
            latency_ms: 0,
            error: Some("Model name is required".into()),
            error_category: Some(ErrorCategory::InvalidConfig),
        };
    }

    let timeout = Duration::from_millis(timeout_ms.clamp(1_000, 60_000));
    let http_client = match try_create_provider_http_client_with_timeout(settings, Some(timeout)) {
        Ok(c) => c,
        Err(e) => {
            let category = if e.to_ascii_lowercase().contains("proxy") {
                ErrorCategory::Proxy
            } else {
                ErrorCategory::InvalidConfig
            };
            return ModelProbeResult {
                model: trimmed_model.to_string(),
                status: "failed".into(),
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(sanitize_settings_error(&e, settings)),
                error_category: Some(category),
            };
        },
    };

    let headers = match provider_adapter::build_headers(settings) {
        Ok(h) => h,
        Err(e) => {
            return ModelProbeResult {
                model: trimmed_model.to_string(),
                status: "failed".into(),
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(sanitize_settings_error(&e, settings)),
                error_category: Some(ErrorCategory::InvalidConfig),
            };
        },
    };

    let api_style = provider_adapter::resolve_api_style(settings);
    let openai_formatter = OpenAIChatFormatter::new();
    let responses_formatter = OpenAIResponsesFormatter::new();
    let formatter: &dyn ChatFormatter = match api_style {
        "anthropic-messages" => &AnthropicChatFormatter,
        "responses" => &responses_formatter,
        _ => &openai_formatter,
    };

    let probe_messages = vec![LlmMessage {
        role: "user".into(),
        text_content: "Reply with ok.".into(),
        tool_calls: None,
        tool_call_id: None,
        thinking: None,
        thinking_blocks: None,
    }];
    let options = ChatRequestOptions {
        provider: settings.get("provider").and_then(Value::as_str).unwrap_or_default().to_string(),
        max_output_tokens: Some(16),
        reasoning_effort: ReasoningEffort::Auto,
        supports_reasoning_override: None,
        ..ChatRequestOptions::default()
    };
    let body = formatter.build_request_with_options(
        trimmed_model,
        None,
        &probe_messages,
        None,
        false,
        &options,
    );
    let url = format!(
        "{}{}",
        provider_adapter::get_base_url(settings).trim_end_matches('/'),
        formatter.chat_path()
    );

    let response = match http_client.post(&url).headers(headers).json(&body).send().await {
        Ok(r) => r,
        Err(e) => {
            let category = classify_reqwest_error(&e);
            let status = if category == ErrorCategory::Timeout { "timeout" } else { "failed" };
            return ModelProbeResult {
                model: trimmed_model.to_string(),
                status: status.into(),
                latency_ms: started.elapsed().as_millis() as u64,
                error: Some(sanitize_settings_error(&e.to_string(), settings)),
                error_category: Some(category),
            };
        },
    };

    let status = response.status();
    if status.is_success() {
        return ModelProbeResult {
            model: trimmed_model.to_string(),
            status: "ok".into(),
            latency_ms: started.elapsed().as_millis() as u64,
            error: None,
            error_category: None,
        };
    }

    let body_text = response.text().await.unwrap_or_default();
    let snippet = body_text.trim().chars().take(240).collect::<String>();
    let message = if snippet.is_empty() {
        format!("HTTP {}", status.as_u16())
    } else {
        format!("HTTP {}: {}", status.as_u16(), snippet)
    };
    ModelProbeResult {
        model: trimmed_model.to_string(),
        status: "failed".into(),
        latency_ms: started.elapsed().as_millis() as u64,
        error: Some(sanitize_settings_error(&message, settings)),
        error_category: Some(classify_http_status(status)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Write};

    fn spawn_redirect_server(
        target_addr: std::net::SocketAddr,
    ) -> (std::net::SocketAddr, std::thread::JoinHandle<()>) {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            for line in BufReader::new(&stream).lines() {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            write!(
                stream,
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        });
        (address, handle)
    }

    #[tokio::test]
    async fn validate_llm_config_blocks_cross_origin_redirect_with_api_key() {
        let target = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (address, server) = spawn_redirect_server(target.local_addr().unwrap());

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            validate_llm_config(
                "ANTHROPIC".into(),
                "sk-ant-secret".into(),
                "claude-sonnet-4-20250514".into(),
                None,
                Some("none".into()),
                Some(format!("http://{address}")),
            ),
        )
        .await
        .unwrap();

        let err = result.unwrap_err();
        assert!(err.contains("HTTP 307"), "unexpected error: {err}");
        target.set_nonblocking(true).unwrap();
        assert_eq!(target.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn list_llm_models_blocks_cross_origin_redirect_with_api_key() {
        let target = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (address, server) = spawn_redirect_server(target.local_addr().unwrap());

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            list_llm_models(
                "ANTHROPIC".into(),
                "sk-ant-secret".into(),
                None,
                Some("none".into()),
                Some(format!("http://{address}")),
            ),
        )
        .await
        .unwrap();

        let err = result.unwrap_err();
        assert!(err.contains("307"), "unexpected error: {err}");
        target.set_nonblocking(true).unwrap();
        assert_eq!(target.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn run_agent_step_anthropic_blocks_cross_origin_redirect() {
        let target = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let (address, server) = spawn_redirect_server(target.local_addr().unwrap());

        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_agent_step(
                "ANTHROPIC".into(),
                "claude-sonnet-4-20250514".into(),
                vec![json!({"role": "user", "content": "hi"})],
                vec![],
                None,
                Some("none".into()),
                "sk-ant-secret".into(),
                Some(format!("http://{address}")),
            ),
        )
        .await
        .unwrap();

        let err = result.unwrap_err();
        assert!(err.contains("307"), "unexpected error: {err}");
        target.set_nonblocking(true).unwrap();
        assert_eq!(target.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn validate_llm_settings_reports_models_and_redacts_secrets() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let req = lines.next().unwrap().unwrap();
            assert!(req.starts_with("GET /custom-models "));
            let headers: Vec<String> =
                lines.map(Result::unwrap).take_while(|l| !l.is_empty()).collect();
            assert!(headers.iter().any(|h| h.eq_ignore_ascii_case("x-tenant: enterprise-1")));
            let body = r#"{"data":[{"id":"gpt-5.4"},{"id":"glm-5.3-flash"}]}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let settings = json!({
            "apiCompatibility": "openai-compatible",
            "baseUrl": format!("http://{address}/v1"),
            "modelsUrl": format!("http://{address}/custom-models"),
            "apiKey": "sk-supersecret-1234",
            "customHeaders": { "X-Tenant": "enterprise-1" },
            "proxyMode": "none"
        });
        let result = validate_llm_settings(&settings).await;
        assert!(result.valid);
        assert_eq!(result.model_count, Some(2));
        assert!(result.error.is_none());
        server.join().unwrap();

        let bad_proxy = validate_llm_settings(&json!({
            "apiCompatibility": "openai-compatible",
            "baseUrl": "https://api.openai.com/v1",
            "proxyMode": "manual",
            "httpProxy": "ftp://user:my-secret-pw@proxy.corp:21",
            "proxyPassword": "my-secret-pw"
        }))
        .await;
        assert!(!bad_proxy.valid);
        assert_eq!(bad_proxy.error_category, Some(ErrorCategory::Proxy));
        let err = bad_proxy.error.unwrap();
        assert!(!err.contains("my-secret-pw"));
    }

    #[tokio::test]
    async fn probe_llm_model_uses_responses_path_when_configured() {
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&stream).lines();
            let req = lines.next().unwrap().unwrap();
            assert!(req.starts_with("POST /v1/responses "));
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let body = r#"{"output_text":"ok"}"#;
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
            .unwrap();
        });

        let settings = json!({
            "apiCompatibility": "openai-compatible",
            "apiStyle": "responses",
            "baseUrl": format!("http://{address}/v1"),
            "apiKey": "sk-test",
            "proxyMode": "none"
        });
        let probe = probe_llm_model(&settings, "gpt-5.4", 5_000).await;
        assert_eq!(probe.status, "ok");
        assert!(probe.error.is_none());
        server.join().unwrap();
    }
}

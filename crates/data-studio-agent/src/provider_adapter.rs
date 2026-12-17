use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde_json::Value;

// ---------------------------------------------------------------------------
// Endpoint config table — one entry per apiCompatibility mode
// ---------------------------------------------------------------------------

#[allow(dead_code)]
struct ApiEndpointConfig {
    chat_path: &'static str,
    models_path: &'static str,
    auth_header_name: &'static str,
    auth_header_prefix: &'static str,
    models_extractor: fn(&Value) -> Vec<String>,
}

static OPENAI_ENDPOINT: ApiEndpointConfig = ApiEndpointConfig {
    chat_path: "/v1/chat/completions",
    models_path: "/v1/models",
    auth_header_name: "Authorization",
    auth_header_prefix: "Bearer ",
    models_extractor: openai_models_extractor,
};

static ANTHROPIC_ENDPOINT: ApiEndpointConfig = ApiEndpointConfig {
    chat_path: "/v1/messages",
    models_path: "/v1/models",
    auth_header_name: "x-api-key",
    auth_header_prefix: "",
    models_extractor: openai_models_extractor,
};

static LOCAL_ENDPOINT: ApiEndpointConfig = ApiEndpointConfig {
    chat_path: "/api/chat",
    models_path: "/api/tags",
    auth_header_name: "",
    auth_header_prefix: "",
    models_extractor: local_models_extractor,
};

const RESERVED_TRANSPORT_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "keep-alive",
    "proxy-authorization",
    "te",
    "trailer",
    "upgrade",
];

fn endpoint_for(api_compatibility: &str) -> &'static ApiEndpointConfig {
    match api_compatibility {
        "local" => &LOCAL_ENDPOINT,
        "anthropic" => &ANTHROPIC_ENDPOINT,
        _ => &OPENAI_ENDPOINT,
    }
}

fn default_base_url(api_compatibility: &str) -> &'static str {
    match api_compatibility {
        "local" => "http://127.0.0.1:11434/v1",
        "anthropic" => "https://api.anthropic.com/v1",
        _ => "https://api.openai.com/v1",
    }
}

fn openai_models_extractor(payload: &Value) -> Vec<String> {
    payload
        .get("data")
        .and_then(|data| data.as_array())
        .map(|models| {
            models
                .iter()
                .filter_map(|model| model.get("id").and_then(|v| v.as_str()))
                .map(|v| v.to_string())
                .collect()
        })
        .unwrap_or_default()
}

fn local_models_extractor(payload: &Value) -> Vec<String> {
    payload
        .get("models")
        .and_then(|models| models.as_array())
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    model
                        .get("name")
                        .or_else(|| model.get("model"))
                        .or_else(|| model.get("id"))
                        .and_then(|v| v.as_str())
                        .map(|v| v.to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Strip trailing slashes and ensure a `/v1` suffix, unless the URL already
/// carries its own version segment (`/v1`, `/v3/compat`, `/v1beta/openai`).
pub fn normalize_base_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return trimmed.to_string();
    }
    let without_slashes = trimmed.trim_end_matches('/');
    if without_slashes.ends_with("/v1") || has_version_segment(without_slashes) {
        without_slashes.to_string()
    } else {
        format!("{}/v1", without_slashes)
    }
}

/// True when any path segment looks like an API version (`v1`, `v3`, `v1beta`).
/// Scheme and host are skipped so `v2.example.com` or a port never match.
fn has_version_segment(url: &str) -> bool {
    url.split("://").nth(1).unwrap_or(url).split('/').skip(1).any(|seg| {
        seg.strip_prefix('v').is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    })
}

pub fn get_base_url(settings: &Value) -> String {
    let api_compatibility =
        settings.get("apiCompatibility").and_then(|v| v.as_str()).unwrap_or("openai-compatible");
    let explicit = settings.get("baseUrl").and_then(|v| v.as_str());

    if let Some(url) = explicit {
        if !url.trim().is_empty() {
            return normalize_base_url(url);
        }
    }

    default_base_url(api_compatibility).to_string()
}

/// Resolve the wire protocol style from settings (`completions`, `responses`,
/// or `anthropic-messages`), falling back to `apiCompatibility`.
pub fn resolve_api_style(settings: &Value) -> &'static str {
    if let Some(style) = settings.get("apiStyle").and_then(Value::as_str) {
        match style.trim().to_ascii_lowercase().as_str() {
            "responses" | "openai-responses" => return "responses",
            "anthropic-messages" | "anthropic" | "messages" => return "anthropic-messages",
            "completions" | "chat-completions" | "openai-completions" => return "completions",
            _ => {},
        }
    }
    match settings.get("apiCompatibility").and_then(Value::as_str).unwrap_or("openai-compatible") {
        "anthropic" => "anthropic-messages",
        _ => "completions",
    }
}

/// Resolve the models listing URL, honoring an explicit `modelsUrl` override
/// verbatim when configured.
pub fn resolve_models_url(settings: &Value) -> String {
    if let Some(explicit) =
        settings.get("modelsUrl").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
    {
        return explicit.to_string();
    }
    let normalized_base_url = get_base_url(settings);
    let api_compatibility =
        settings.get("apiCompatibility").and_then(Value::as_str).unwrap_or("openai-compatible");
    if api_compatibility == "local" {
        get_native_api_url("OLLAMA", &normalized_base_url, "api/tags")
    } else {
        format!("{}/models", normalized_base_url.trim_end_matches('/'))
    }
}

/// Collect sensitive strings from settings so callers can redact them before
/// surfacing errors or logs.
pub fn collect_sensitive_values(settings: &Value) -> Vec<String> {
    let mut secrets = Vec::new();
    for key in ["apiKey", "proxyPassword"] {
        if let Some(val) = settings.get(key).and_then(Value::as_str) {
            if !val.is_empty() {
                secrets.push(val.to_string());
            }
        }
    }
    if let Some(obj) = settings.get("customHeaders").and_then(Value::as_object) {
        for value in obj.values().filter_map(Value::as_str) {
            if !value.is_empty() {
                secrets.push(value.to_string());
            }
        }
    }
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    secrets
}

pub fn build_headers(settings: &Value) -> Result<HeaderMap, String> {
    let api_compatibility =
        settings.get("apiCompatibility").and_then(|v| v.as_str()).unwrap_or("openai-compatible");
    let api_style = resolve_api_style(settings);
    let api_key = settings.get("apiKey").and_then(|v| v.as_str()).unwrap_or("");
    let explicit_auth_style = settings.get("authStyle").and_then(Value::as_str);

    let config = endpoint_for(api_compatibility);
    let mut headers = HeaderMap::new();
    let is_anthropic = api_compatibility == "anthropic" || api_style == "anthropic-messages";
    if is_anthropic {
        headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
    }

    let (auth_name, auth_prefix) = match explicit_auth_style.map(|s| s.trim().to_ascii_lowercase())
    {
        Some(ref s) if s == "none" => ("", ""),
        Some(ref s) if s == "bearer" => ("Authorization", "Bearer "),
        Some(ref s) if s == "api-key" || s == "api_key" => {
            if is_anthropic {
                ("x-api-key", "")
            } else {
                ("api-key", "")
            }
        },
        _ => (config.auth_header_name, config.auth_header_prefix),
    };

    if !api_key.is_empty() && !auth_name.is_empty() {
        let header_value = if auth_prefix.is_empty() {
            api_key.to_string()
        } else {
            format!("{}{}", auth_prefix, api_key)
        };
        let mut value = HeaderValue::from_str(&header_value)
            .map_err(|e| format!("Invalid header value: {}", e))?;
        value.set_sensitive(true);
        let header_name = HeaderName::try_from(auth_name)
            .map_err(|e| format!("Invalid header name '{}': {}", auth_name, e))?;
        headers.insert(header_name, value);
    }

    if let Some(custom_map) = settings.get("customHeaders").and_then(Value::as_object) {
        for (raw_name, raw_val) in custom_map {
            let trimmed_name = raw_name.trim();
            if trimmed_name.is_empty() {
                continue;
            }
            let lower = trimmed_name.to_ascii_lowercase();
            if RESERVED_TRANSPORT_HEADERS.contains(&lower.as_str()) {
                continue;
            }
            let Some(val_str) = raw_val.as_str() else {
                return Err(format!("Custom header '{}' value must be a string", trimmed_name));
            };
            let header_name = HeaderName::try_from(trimmed_name)
                .map_err(|e| format!("Invalid custom header name '{}': {}", trimmed_name, e))?;
            let mut header_value = HeaderValue::from_str(val_str).map_err(|e| {
                format!("Invalid value for custom header '{}': {}", trimmed_name, e)
            })?;
            header_value.set_sensitive(true);
            headers.insert(header_name, header_value);
        }
    }

    Ok(headers)
}

pub fn map_to_api_compatibility(provider: &str) -> &'static str {
    match provider.trim().to_ascii_lowercase().as_str() {
        "ollama" | "local" => "local",
        "anthropic"
        | "claude"
        | "custom-anthropic"
        | "custom_anthropic"
        | "anthropic-compatible" => "anthropic",
        _ => "openai-compatible",
    }
}

pub fn extract_model_ids(api_compatibility: &str, payload: &Value) -> Vec<String> {
    if api_compatibility == "openai-compatible" || api_compatibility == "anthropic" {
        let ids = openai_models_extractor(payload);
        if !ids.is_empty() {
            return ids;
        }
        let lm_studio = payload
            .get("models")
            .and_then(|models| models.as_array())
            .map(|models| {
                models
                    .iter()
                    .filter_map(|model| {
                        model
                            .get("key")
                            .or_else(|| model.get("id"))
                            .or_else(|| model.get("name"))
                            .and_then(|v| v.as_str())
                            .map(|v| v.to_string())
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !lm_studio.is_empty() {
            return lm_studio;
        }
    }

    let config = endpoint_for(api_compatibility);
    (config.models_extractor)(payload)
}

pub fn get_native_api_url(provider: &str, normalized_base_url: &str, endpoint: &str) -> String {
    let base_without_v1 = normalized_base_url.trim_end_matches("/v1");
    match provider {
        "OLLAMA" | "LM_STUDIO" => format!("{}/{}", base_without_v1, endpoint),
        _ => format!("{}/{}", normalized_base_url, endpoint),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn test_normalize_base_url() {
        assert_eq!(normalize_base_url("https://api.openai.com"), "https://api.openai.com/v1");
        assert_eq!(normalize_base_url("https://api.openai.com/"), "https://api.openai.com/v1");
        assert_eq!(normalize_base_url("https://api.openai.com/v1"), "https://api.openai.com/v1");
        assert_eq!(normalize_base_url(""), "");
        assert_eq!(normalize_base_url("  "), "");
    }

    #[test]
    fn test_normalize_base_url_keeps_own_version_segment() {
        assert_eq!(
            normalize_base_url("https://api.opper.ai/v3/compat"),
            "https://api.opper.ai/v3/compat"
        );
        assert_eq!(
            normalize_base_url("https://generativelanguage.googleapis.com/v1beta/openai"),
            "https://generativelanguage.googleapis.com/v1beta/openai"
        );
        assert_eq!(
            normalize_base_url("https://api.anthropic.com/v1beta1"),
            "https://api.anthropic.com/v1beta1"
        );
    }

    #[test]
    fn test_normalize_base_url_appends_v1_without_version() {
        assert_eq!(
            normalize_base_url("https://gw.example.com/team"),
            "https://gw.example.com/team/v1"
        );
        assert_eq!(normalize_base_url("http://127.0.0.1:11434"), "http://127.0.0.1:11434/v1");
        assert_eq!(normalize_base_url("https://v2.example.com"), "https://v2.example.com/v1");
    }

    #[test]
    fn test_get_base_url_explicit_versioned() {
        let s = json!({
            "apiCompatibility": "openai-compatible",
            "baseUrl": "https://api.opper.ai/v3/compat"
        });
        assert_eq!(get_base_url(&s), "https://api.opper.ai/v3/compat");
    }

    #[test]
    fn test_get_base_url_openai() {
        let s = json!({"apiCompatibility": "openai-compatible"});
        assert_eq!(get_base_url(&s), "https://api.openai.com/v1");
    }

    #[test]
    fn test_get_base_url_local() {
        let s = json!({"apiCompatibility": "local"});
        assert_eq!(get_base_url(&s), "http://127.0.0.1:11434/v1");
    }

    #[test]
    fn test_get_base_url_anthropic() {
        let s = json!({"apiCompatibility": "anthropic"});
        assert_eq!(get_base_url(&s), "https://api.anthropic.com/v1");
    }

    #[test]
    fn test_get_base_url_explicit() {
        let s = json!({"apiCompatibility": "openai-compatible", "baseUrl": "https://custom.example.com"});
        assert_eq!(get_base_url(&s), "https://custom.example.com/v1");
    }

    #[test]
    fn test_extract_model_ids_openai() {
        let payload = json!({
            "data": [
                {"id": "gpt-4"},
                {"id": "gpt-3.5-turbo"}
            ]
        });
        let ids = extract_model_ids("openai-compatible", &payload);
        assert_eq!(ids, vec!["gpt-4", "gpt-3.5-turbo"]);
    }

    #[test]
    fn test_extract_model_ids_local() {
        let payload = json!({
            "models": [
                {"name": "llama3.1"},
                {"name": "mistral"}
            ]
        });
        let ids = extract_model_ids("local", &payload);
        assert_eq!(ids, vec!["llama3.1", "mistral"]);
    }

    #[test]
    fn test_extract_model_ids_lm_studio_fallback() {
        let payload = json!({
            "models": [
                {"key": "model-a"},
                {"key": "model-b"}
            ]
        });
        let ids = extract_model_ids("openai-compatible", &payload);
        assert_eq!(ids, vec!["model-a", "model-b"]);
    }

    #[test]
    fn test_map_to_api_compatibility() {
        assert_eq!(map_to_api_compatibility("OLLAMA"), "local");
        assert_eq!(map_to_api_compatibility("ollama"), "local");
        assert_eq!(map_to_api_compatibility("OPENAI"), "openai-compatible");
        assert_eq!(map_to_api_compatibility("azure-openai"), "openai-compatible");
        assert_eq!(map_to_api_compatibility("gemini"), "openai-compatible");
        assert_eq!(map_to_api_compatibility("DEEP_SEEK"), "openai-compatible");
        assert_eq!(map_to_api_compatibility("OPENROUTER"), "openai-compatible");
        assert_eq!(map_to_api_compatibility("LM_STUDIO"), "openai-compatible");
        assert_eq!(map_to_api_compatibility("ANTHROPIC"), "anthropic");
        assert_eq!(map_to_api_compatibility("custom-anthropic"), "anthropic");
    }

    #[test]
    fn test_get_native_api_url() {
        let base = "http://127.0.0.1:11434/v1";
        assert_eq!(
            get_native_api_url("OLLAMA", base, "api/tags"),
            "http://127.0.0.1:11434/api/tags"
        );
        assert_eq!(
            get_native_api_url("LM_STUDIO", base, "api/v1/models"),
            "http://127.0.0.1:11434/api/v1/models"
        );
        assert_eq!(
            get_native_api_url("OPENAI", "https://api.openai.com/v1", "models"),
            "https://api.openai.com/v1/models"
        );
    }

    #[test]
    fn test_build_headers_anthropic_sets_version_and_sensitive_key() {
        let headers = build_headers(&json!({
            "apiCompatibility": "anthropic",
            "apiKey": "sk-ant-fixture"
        }))
        .unwrap();
        assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
        let key = headers.get("x-api-key").unwrap();
        assert_eq!(key, "sk-ant-fixture");
        assert!(key.is_sensitive());
        assert!(headers.get("authorization").is_none());
    }

    #[test]
    fn test_build_headers_anthropic_bearer_override() {
        let headers = build_headers(&json!({
            "apiCompatibility": "anthropic",
            "authStyle": "bearer",
            "apiKey": "corp-bearer-token"
        }))
        .unwrap();
        assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
        assert_eq!(headers.get("authorization").unwrap(), "Bearer corp-bearer-token");
        assert!(headers.get("x-api-key").is_none());
    }

    #[test]
    fn test_build_headers_azure_api_key_and_custom_headers_strip_reserved() {
        let headers = build_headers(&json!({
            "apiCompatibility": "openai-compatible",
            "authStyle": "api-key",
            "apiKey": "az-key-1234",
            "customHeaders": {
                "Host": "evil.example.com",
                "Content-Length": "999",
                "X-Tenant-Id": "acme-prod"
            }
        }))
        .unwrap();
        assert_eq!(headers.get("api-key").unwrap(), "az-key-1234");
        assert!(headers.get("authorization").is_none());
        assert!(headers.get("host").is_none());
        assert!(headers.get("content-length").is_none());
        let tenant = headers.get("x-tenant-id").unwrap();
        assert_eq!(tenant, "acme-prod");
        assert!(tenant.is_sensitive());
    }

    #[test]
    fn test_build_headers_openai_marks_authorization_sensitive() {
        let headers = build_headers(&json!({
            "apiCompatibility": "openai-compatible",
            "apiKey": "sk-openai-fixture"
        }))
        .unwrap();
        assert!(headers.get("anthropic-version").is_none());
        let auth = headers.get("authorization").unwrap();
        assert_eq!(auth, "Bearer sk-openai-fixture");
        assert!(auth.is_sensitive());
    }

    #[test]
    fn test_build_headers_local_omits_auth_and_anthropic_version() {
        let headers = build_headers(&json!({
            "apiCompatibility": "local",
            "apiKey": "unused"
        }))
        .unwrap();
        assert!(headers.is_empty());
    }

    #[test]
    fn test_resolve_models_url_respects_override() {
        let explicit = resolve_models_url(&json!({
            "apiCompatibility": "openai-compatible",
            "baseUrl": "https://gw.corp/v1",
            "modelsUrl": "https://gw.corp/catalog/models"
        }));
        assert_eq!(explicit, "https://gw.corp/catalog/models");
    }
}

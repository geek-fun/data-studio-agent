use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    #[default]
    Auto,
    Off,
    Low,
    Medium,
    High,
    Max,
}

impl ReasoningEffort {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Off => "off",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Max => "max",
        }
    }

    pub fn from_str_lossy(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" | "none" | "disabled" => Self::Off,
            "low" | "minimal" => Self::Low,
            "medium" | "med" => Self::Medium,
            "high" => Self::High,
            "max" | "xhigh" | "extra_high" | "extra-high" => Self::Max,
            _ => Self::Auto,
        }
    }

    fn rank(&self) -> Option<i32> {
        match self {
            Self::Auto => None,
            Self::Off => Some(0),
            Self::Low => Some(1),
            Self::Medium => Some(2),
            Self::High => Some(3),
            Self::Max => Some(4),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReasoningCapability {
    pub supported: bool,
    pub always_on: bool,
    pub stops: Vec<ReasoningEffort>,
    pub family: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelFamily {
    Gpt56,
    Gpt52Or54,
    Gpt51,
    Gpt5,
    OpenAiOSeries,
    ClaudeAdaptive,
    ClaudeBudget,
    Glm53Plus,
    Glm52Or47,
    Gemini25Flash,
    Gemini25Pro,
    Gemini3,
    Gemini4,
    DeepSeekV4,
    DeepSeekFixed,
    KimiK3,
    KimiK26,
    Qwen38Max,
    Qwen3Binary,
    MiniMaxM31Flash,
    MiniMaxM3,
    KnownNonReasoning,
    Unknown,
}

const QUANT_SUFFIXES: &[&str] = &[
    "-q2_k", "-q3_k_s", "-q3_k_m", "-q3_k_l", "-q4_0", "-q4_1", "-q4_k_s", "-q4_k_m", "-q5_0",
    "-q5_1", "-q5_k_s", "-q5_k_m", "-q6_k", "-q8_0", "-fp16", "-bf16", "-fp8", "-gguf",
];

/// Normalize a model ID across direct providers, OpenRouter/LiteLLM gateways,
/// and Ollama tags (e.g. `openai/gpt-5.4:latest` -> `gpt-5.4`).
pub fn normalize_model_id(model_id: &str) -> String {
    let trimmed = model_id.trim().to_ascii_lowercase();
    let without_namespace = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    let without_tag = without_namespace.split(':').next().unwrap_or(without_namespace);
    let mut normalized = without_tag.to_string();
    for suffix in QUANT_SUFFIXES {
        if let Some(stripped) = normalized.strip_suffix(suffix) {
            normalized = stripped.to_string();
            break;
        }
    }
    normalized
}

fn matches_family(model: &str, prefix: &str) -> bool {
    model == prefix
        || model.strip_prefix(prefix).is_some_and(|rest| {
            rest.starts_with('-')
                || rest.starts_with('.')
                || rest.starts_with('_')
                || rest.starts_with('@')
        })
}

fn classify_family(model: &str) -> ModelFamily {
    if model.is_empty() {
        return ModelFamily::Unknown;
    }

    // OpenAI GPT-5 series & o-series
    if matches_family(model, "gpt-5.6") {
        return ModelFamily::Gpt56;
    }
    if matches_family(model, "gpt-5.4") || matches_family(model, "gpt-5.2") {
        return ModelFamily::Gpt52Or54;
    }
    if matches_family(model, "gpt-5.1") {
        return ModelFamily::Gpt51;
    }
    if matches_family(model, "gpt-5") {
        return ModelFamily::Gpt5;
    }
    if ["o1", "o3", "o4"].iter().any(|p| matches_family(model, p)) {
        return ModelFamily::OpenAiOSeries;
    }

    // Anthropic Claude thinking models
    if model.starts_with("claude-") {
        if model.contains("4-6")
            || model.contains("4.6")
            || matches_family(model, "claude-opus-4-7")
            || matches_family(model, "claude-opus-4.7")
            || matches_family(model, "claude-opus-4-8")
            || matches_family(model, "claude-opus-4.8")
            || model.contains("-opus-5")
            || model.contains("-sonnet-5")
            || model.contains("-haiku-5")
            || model.starts_with("claude-5")
        {
            return ModelFamily::ClaudeAdaptive;
        }
        if model.contains("3-7")
            || model.contains("3.7")
            || model.contains("sonnet-4")
            || model.contains("opus-4")
            || model.contains("haiku-4-5")
            || model.contains("haiku-4.5")
            || model.contains("4-5")
            || model.contains("4.5")
        {
            return ModelFamily::ClaudeBudget;
        }
        return ModelFamily::KnownNonReasoning;
    }

    // Zhipu GLM series
    if matches_family(model, "glm-5.3")
        || matches_family(model, "glm-5.4")
        || matches_family(model, "glm-5.5")
        || matches_family(model, "glm-6")
    {
        return ModelFamily::Glm53Plus;
    }
    if matches_family(model, "glm-5.2")
        || matches_family(model, "glm-5")
        || matches_family(model, "glm-4.7")
    {
        return ModelFamily::Glm52Or47;
    }

    // Google Gemini series
    if model.starts_with("gemini-4") {
        return ModelFamily::Gemini4;
    }
    if model.starts_with("gemini-3") {
        return ModelFamily::Gemini3;
    }
    if model.starts_with("gemini-2.5-pro") {
        return ModelFamily::Gemini25Pro;
    }
    if model.starts_with("gemini-2.5-flash") || model.starts_with("gemini-2.5") {
        return ModelFamily::Gemini25Flash;
    }

    // DeepSeek series
    if matches_family(model, "deepseek-v4") {
        return ModelFamily::DeepSeekV4;
    }
    if matches_family(model, "deepseek-r1") || matches_family(model, "deepseek-reasoner") {
        return ModelFamily::DeepSeekFixed;
    }

    // Kimi series
    if model == "k3" || matches_family(model, "kimi-k3") {
        return ModelFamily::KimiK3;
    }
    if matches_family(model, "kimi-k2.6") || matches_family(model, "kimi-k2-thinking") {
        return ModelFamily::KimiK26;
    }

    // Qwen series
    if matches_family(model, "qwen3.8-max") {
        return ModelFamily::Qwen38Max;
    }
    if model.starts_with("qwen3") || model.starts_with("qwq") {
        return ModelFamily::Qwen3Binary;
    }

    // MiniMax series
    if matches_family(model, "minimax-m3.1") {
        return ModelFamily::MiniMaxM31Flash;
    }
    if matches_family(model, "minimax-m3") {
        return ModelFamily::MiniMaxM3;
    }

    // Known non-reasoning families
    if matches_family(model, "gpt-4o")
        || matches_family(model, "gpt-4.1")
        || matches_family(model, "gpt-4")
        || matches_family(model, "gpt-3.5")
        || matches_family(model, "llama")
        || matches_family(model, "mistral")
        || matches_family(model, "codestral")
        || matches_family(model, "deepseek-chat")
        || matches_family(model, "deepseek-coder")
        || matches_family(model, "gemini-1.5")
        || matches_family(model, "gemini-2.0")
    {
        return ModelFamily::KnownNonReasoning;
    }

    ModelFamily::Unknown
}

fn family_name(family: ModelFamily) -> &'static str {
    match family {
        ModelFamily::Gpt56 => "gpt-5.6",
        ModelFamily::Gpt52Or54 => "gpt-5.2/5.4",
        ModelFamily::Gpt51 => "gpt-5.1",
        ModelFamily::Gpt5 => "gpt-5",
        ModelFamily::OpenAiOSeries => "openai-o-series",
        ModelFamily::ClaudeAdaptive => "claude-adaptive",
        ModelFamily::ClaudeBudget => "claude-budget",
        ModelFamily::Glm53Plus => "glm-5.3+",
        ModelFamily::Glm52Or47 => "glm-5.2/4.7",
        ModelFamily::Gemini25Flash => "gemini-2.5-flash",
        ModelFamily::Gemini25Pro => "gemini-2.5-pro",
        ModelFamily::Gemini3 => "gemini-3",
        ModelFamily::Gemini4 => "gemini-4",
        ModelFamily::DeepSeekV4 => "deepseek-v4",
        ModelFamily::DeepSeekFixed => "deepseek-fixed",
        ModelFamily::KimiK3 => "kimi-k3",
        ModelFamily::KimiK26 => "kimi-k2.6",
        ModelFamily::Qwen38Max => "qwen-3.8-max",
        ModelFamily::Qwen3Binary => "qwen3-binary",
        ModelFamily::MiniMaxM31Flash => "minimax-m3.1-flash",
        ModelFamily::MiniMaxM3 => "minimax-m3",
        ModelFamily::KnownNonReasoning => "non-reasoning",
        ModelFamily::Unknown => "unknown",
    }
}

pub fn resolve_reasoning_capability(
    _provider: &str,
    model_id: &str,
    supports_reasoning_override: Option<bool>,
) -> ReasoningCapability {
    let normalized = normalize_model_id(model_id);
    let family = classify_family(&normalized);

    if supports_reasoning_override == Some(false) {
        return ReasoningCapability {
            supported: false,
            always_on: false,
            stops: vec![],
            family: family_name(family).to_string(),
        };
    }

    use ReasoningEffort::*;
    let (supported, always_on, stops) = match family {
        ModelFamily::Gpt56
        | ModelFamily::Gpt52Or54
        | ModelFamily::ClaudeAdaptive
        | ModelFamily::ClaudeBudget
        | ModelFamily::Glm52Or47 => (true, false, vec![Off, Low, Medium, High, Max]),

        ModelFamily::Gpt51 | ModelFamily::Gpt5 | ModelFamily::Gemini25Flash => {
            (true, false, vec![Off, Low, Medium, Max])
        },

        ModelFamily::OpenAiOSeries
        | ModelFamily::Gemini25Pro
        | ModelFamily::Gemini3
        | ModelFamily::Qwen38Max => (true, true, vec![Low, Medium, Max]),

        ModelFamily::Gemini4 | ModelFamily::MiniMaxM31Flash => {
            (true, true, vec![Low, Medium, High, Max])
        },

        ModelFamily::Glm53Plus | ModelFamily::KimiK3 => (true, true, vec![Low, High, Max]),

        ModelFamily::DeepSeekV4 => (true, false, vec![Off, High, Max]),

        ModelFamily::KimiK26 | ModelFamily::Qwen3Binary | ModelFamily::MiniMaxM3 => {
            (true, false, vec![Off, Max])
        },

        ModelFamily::DeepSeekFixed => (false, true, vec![]),

        ModelFamily::KnownNonReasoning | ModelFamily::Unknown => {
            if supports_reasoning_override == Some(true) {
                (true, false, vec![Off, Low, Medium, High, Max])
            } else {
                (false, false, vec![])
            }
        },
    };

    ReasoningCapability { supported, always_on, stops, family: family_name(family).to_string() }
}

/// Snap an explicit reasoning effort onto the closest supported stop for the
/// target model capability. `Auto` stays `Auto`, and `Max` stays `Max` on any
/// reasoning-capable model.
pub fn snap_reasoning_effort(
    requested: ReasoningEffort,
    capability: &ReasoningCapability,
) -> ReasoningEffort {
    if requested == ReasoningEffort::Auto || !capability.supported || capability.stops.is_empty() {
        return ReasoningEffort::Auto;
    }
    if capability.stops.contains(&requested) {
        return requested;
    }
    if requested == ReasoningEffort::Max {
        return *capability.stops.last().unwrap_or(&ReasoningEffort::Auto);
    }
    let Some(target_rank) = requested.rank() else {
        return ReasoningEffort::Auto;
    };
    capability
        .stops
        .iter()
        .copied()
        .min_by_key(|stop| {
            let r = stop.rank().unwrap_or(0);
            let dist = (r - target_rank).abs();
            // Break ties upward so switching models does not silently downgrade effort.
            let tie_bias = if r >= target_rank { 0 } else { 1 };
            (dist, tie_bias)
        })
        .unwrap_or(ReasoningEffort::Auto)
}

pub fn uses_max_completion_tokens(model_id: &str) -> bool {
    let normalized = normalize_model_id(model_id);
    matches!(
        classify_family(&normalized),
        ModelFamily::Gpt56
            | ModelFamily::Gpt52Or54
            | ModelFamily::Gpt51
            | ModelFamily::Gpt5
            | ModelFamily::OpenAiOSeries
    )
}

/// Whether an OpenAI Chat Completions request should echo back prior assistant
/// `reasoning_content` across multi-turn tool calls.
///
/// DeepSeek, Kimi, GLM, and Qwen thinking models require or support
/// `reasoning_content` replay (even when accessed via OpenRouter/LiteLLM/custom
/// gateways), while OpenAI's Chat Completions API rejects that field.
pub fn should_replay_reasoning_content(provider: &str, model_id: &str) -> bool {
    let normalized = normalize_model_id(model_id);
    let family = classify_family(&normalized);
    if matches!(
        family,
        ModelFamily::Gpt56
            | ModelFamily::Gpt52Or54
            | ModelFamily::Gpt51
            | ModelFamily::Gpt5
            | ModelFamily::OpenAiOSeries
    ) {
        return false;
    }
    if matches!(
        family,
        ModelFamily::DeepSeekV4
            | ModelFamily::DeepSeekFixed
            | ModelFamily::KimiK3
            | ModelFamily::KimiK26
            | ModelFamily::Glm53Plus
            | ModelFamily::Glm52Or47
            | ModelFamily::Qwen38Max
            | ModelFamily::Qwen3Binary
    ) || normalized.starts_with("deepseek")
        || normalized.starts_with("kimi")
    {
        return true;
    }
    let prov = provider.to_ascii_lowercase();
    prov.contains("deepseek") || prov.contains("deep_seek")
}

/// Apply canonical `ReasoningEffort` to an OpenAI Chat Completions or Responses
/// request body using model-family-verified wire fields.
pub fn apply_openai_reasoning(
    body: &mut Map<String, Value>,
    provider: &str,
    model_id: &str,
    effort: ReasoningEffort,
    is_responses_api: bool,
    supports_reasoning_override: Option<bool>,
) {
    if effort == ReasoningEffort::Auto {
        return;
    }
    let capability = resolve_reasoning_capability(provider, model_id, supports_reasoning_override);
    if !capability.supported {
        return;
    }
    let effective = snap_reasoning_effort(effort, &capability);
    if effective == ReasoningEffort::Auto {
        return;
    }

    let normalized = normalize_model_id(model_id);
    let family = classify_family(&normalized);

    let set_effort_str = |obj: &mut Map<String, Value>, value: &str| {
        if is_responses_api {
            let mut reasoning = Map::new();
            reasoning.insert("effort".to_string(), Value::String(value.to_string()));
            if value != "none" && value != "minimal" {
                reasoning.insert("summary".to_string(), Value::String("auto".to_string()));
            }
            obj.insert("reasoning".to_string(), Value::Object(reasoning));
        } else {
            obj.insert("reasoning_effort".to_string(), Value::String(value.to_string()));
        }
    };

    match family {
        ModelFamily::Gpt56 => {
            let v = match effective {
                ReasoningEffort::Off => "none",
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Max => "max",
                ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::Gpt52Or54 => {
            let v = match effective {
                ReasoningEffort::Off => "none",
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Max => "xhigh",
                ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::Gpt51 | ModelFamily::Gemini25Flash => {
            let v = match effective {
                ReasoningEffort::Off => "none",
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
                ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::Gpt5 => {
            let v = match effective {
                ReasoningEffort::Off => "minimal",
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
                ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::OpenAiOSeries | ModelFamily::Gemini25Pro | ModelFamily::Gemini3 => {
            let v = match effective {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
                ReasoningEffort::Off | ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::Gemini4 => {
            let v = match effective {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Max => "xhigh",
                ReasoningEffort::Off | ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::Glm53Plus => {
            let v = match effective {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium | ReasoningEffort::High => "high",
                ReasoningEffort::Max => "max",
                ReasoningEffort::Off | ReasoningEffort::Auto => return,
            };
            body.insert("thinking".to_string(), json!({ "type": "enabled" }));
            set_effort_str(body, v);
        },
        ModelFamily::Glm52Or47 => {
            if effective == ReasoningEffort::Off {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
            } else {
                let v = match effective {
                    ReasoningEffort::Low => "low",
                    ReasoningEffort::Medium => "medium",
                    ReasoningEffort::High => "high",
                    ReasoningEffort::Max => "max",
                    _ => return,
                };
                body.insert("thinking".to_string(), json!({ "type": "enabled" }));
                set_effort_str(body, v);
            }
        },
        ModelFamily::DeepSeekV4 => {
            if effective == ReasoningEffort::Off {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
            } else {
                let v = match effective {
                    ReasoningEffort::Max => "max",
                    _ => "high",
                };
                body.insert("thinking".to_string(), json!({ "type": "enabled" }));
                set_effort_str(body, v);
            }
        },
        ModelFamily::KimiK3 => {
            let v = match effective {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium | ReasoningEffort::High => "high",
                ReasoningEffort::Max => "max",
                ReasoningEffort::Off | ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::KimiK26 => {
            let thinking_type =
                if effective == ReasoningEffort::Off { "disabled" } else { "enabled" };
            body.insert("thinking".to_string(), json!({ "type": thinking_type }));
        },
        ModelFamily::Qwen38Max => {
            body.remove("enable_thinking");
            body.remove("thinking_budget");
            let v = match effective {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "xhigh",
                ReasoningEffort::Off | ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::Qwen3Binary => {
            body.remove("reasoning_effort");
            body.remove("thinking_budget");
            body.insert(
                "enable_thinking".to_string(),
                Value::Bool(effective != ReasoningEffort::Off),
            );
        },
        ModelFamily::MiniMaxM31Flash => {
            let v = match effective {
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High => "high",
                ReasoningEffort::Max => "max",
                ReasoningEffort::Off | ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::MiniMaxM3 => {
            let thinking_type =
                if effective == ReasoningEffort::Off { "disabled" } else { "adaptive" };
            body.insert("thinking".to_string(), json!({ "type": thinking_type }));
        },
        ModelFamily::ClaudeAdaptive
        | ModelFamily::ClaudeBudget
        | ModelFamily::KnownNonReasoning
        | ModelFamily::Unknown => {
            // Safe OpenAI-compatible gateway fallback (e.g. OpenRouter/LiteLLM)
            let v = match effective {
                ReasoningEffort::Off => "none",
                ReasoningEffort::Low => "low",
                ReasoningEffort::Medium => "medium",
                ReasoningEffort::High | ReasoningEffort::Max => "high",
                ReasoningEffort::Auto => return,
            };
            set_effort_str(body, v);
        },
        ModelFamily::DeepSeekFixed => {},
    }
}

/// Apply canonical `ReasoningEffort` to an Anthropic Messages API request body.
/// Ensures `max_tokens > budget_tokens` for legacy budget thinking models and
/// omits `temperature` whenever thinking is enabled.
pub fn apply_anthropic_reasoning(
    body: &mut Map<String, Value>,
    provider: &str,
    model_id: &str,
    effort: ReasoningEffort,
    max_output_tokens: Option<u32>,
    supports_reasoning_override: Option<bool>,
) {
    let explicit_limit = max_output_tokens.filter(|&n| n > 0).map(u64::from);
    if let Some(limit) = explicit_limit {
        body.insert("max_tokens".to_string(), json!(limit));
    }

    if effort == ReasoningEffort::Auto {
        return;
    }

    let capability = resolve_reasoning_capability(provider, model_id, supports_reasoning_override);
    if !capability.supported {
        return;
    }
    let effective = snap_reasoning_effort(effort, &capability);
    if effective == ReasoningEffort::Auto {
        return;
    }

    let normalized = normalize_model_id(model_id);
    let family = classify_family(&normalized);

    if effective == ReasoningEffort::Off {
        body.insert("thinking".to_string(), json!({ "type": "disabled" }));
        body.remove("output_config");
        return;
    }

    // Anthropic requires omitting temperature when thinking is enabled.
    body.remove("temperature");

    if family == ModelFamily::ClaudeAdaptive {
        let effort_str = match effective {
            ReasoningEffort::Low => "low",
            ReasoningEffort::Medium => "medium",
            ReasoningEffort::High => "high",
            ReasoningEffort::Max => "max",
            _ => return,
        };
        body.insert("thinking".to_string(), json!({ "type": "adaptive" }));
        body.insert("output_config".to_string(), json!({ "effort": effort_str }));
        let current_max = body.get("max_tokens").and_then(Value::as_u64).unwrap_or(4096);
        if explicit_limit.is_none()
            && current_max < 16_384
            && matches!(effective, ReasoningEffort::High | ReasoningEffort::Max)
        {
            body.insert("max_tokens".to_string(), json!(16_384));
        }
    } else {
        let requested_budget: u64 = match effective {
            ReasoningEffort::Low => 2_048,
            ReasoningEffort::Medium => 8_192,
            ReasoningEffort::High => 16_384,
            ReasoningEffort::Max => 32_768,
            _ => return,
        };
        // Manual thinking requires at least 1024 tokens and a strictly larger output limit.
        // Leave room for the answer without overriding the caller's explicit cap.
        let budget_tokens = match explicit_limit {
            Some(limit) if limit <= 1_024 => {
                body.insert("thinking".to_string(), json!({ "type": "disabled" }));
                return;
            },
            Some(limit) => requested_budget.min((limit - 1_024).max(1_024)),
            None => requested_budget,
        };
        body.insert(
            "thinking".to_string(),
            json!({ "type": "enabled", "budget_tokens": budget_tokens }),
        );
        let current_max = body.get("max_tokens").and_then(Value::as_u64).unwrap_or(4096);
        let min_required = budget_tokens.saturating_add(4_096);
        if explicit_limit.is_none() && current_max <= budget_tokens {
            body.insert("max_tokens".to_string(), json!(min_required));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_gateway_prefixes_tags_and_quant_suffixes() {
        assert_eq!(normalize_model_id("openai/gpt-5.4"), "gpt-5.4");
        assert_eq!(normalize_model_id("zhipu/GLM-5.3-Flash:latest"), "glm-5.3-flash");
        assert_eq!(normalize_model_id("models/gemini-2.5-pro"), "gemini-2.5-pro");
        assert_eq!(normalize_model_id("qwen3-32b-Q4_K_M"), "qwen3-32b");
    }

    #[test]
    fn rightmost_stop_is_always_max_for_supported_models() {
        let models = [
            "gpt-5.6",
            "gpt-5.4",
            "gpt-5.2",
            "gpt-5.1",
            "gpt-5",
            "o3",
            "o4-mini",
            "claude-sonnet-4-6",
            "claude-sonnet-4-5",
            "glm-5.4",
            "glm-5.3-flash",
            "glm-5.2",
            "gemini-2.5-flash",
            "gemini-2.5-pro",
            "gemini-3-flash",
            "gemini-4-pro",
            "deepseek-v4-pro",
            "kimi-k3",
            "kimi-k2.6",
            "qwen3.8-max-preview",
            "qwen3-32b",
            "minimax-m3.1-flash",
            "minimax-m3",
        ];
        for m in models {
            let cap = resolve_reasoning_capability("openai", m, None);
            assert!(cap.supported, "expected reasoning support for {m}");
            assert_eq!(
                cap.stops.last(),
                Some(&ReasoningEffort::Max),
                "expected Max ceiling for {m}"
            );
        }
    }

    #[test]
    fn non_reasoning_models_are_hidden_unless_opted_in() {
        let cap = resolve_reasoning_capability("openai", "gpt-4o", None);
        assert!(!cap.supported);
        assert!(cap.stops.is_empty());

        let unknown = resolve_reasoning_capability("custom", "corp-private-llm", None);
        assert!(!unknown.supported);

        let opted_in = resolve_reasoning_capability("custom", "corp-private-llm", Some(true));
        assert!(opted_in.supported);
        assert_eq!(
            opted_in.stops,
            vec![
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Max
            ]
        );
    }

    #[test]
    fn snapping_preserves_max_and_biases_ties_upward() {
        let glm = resolve_reasoning_capability("zhipu", "glm-5.3-flash", None);
        assert_eq!(
            glm.stops,
            vec![ReasoningEffort::Low, ReasoningEffort::High, ReasoningEffort::Max]
        );
        assert_eq!(snap_reasoning_effort(ReasoningEffort::Max, &glm), ReasoningEffort::Max);
        assert_eq!(snap_reasoning_effort(ReasoningEffort::Medium, &glm), ReasoningEffort::High);
        assert_eq!(snap_reasoning_effort(ReasoningEffort::Off, &glm), ReasoningEffort::Low);
    }

    #[test]
    fn adaptive_thinking_respects_explicit_limits_on_gateways_and_direct_models() {
        for model in [
            "claude-sonnet-4-6",
            "claude-opus-4-7",
            "claude-opus-4-8",
            "anthropic/claude-opus-4.7:latest",
            "anthropic/claude-opus-4.8",
        ] {
            let mut body = Map::new();
            apply_anthropic_reasoning(
                &mut body,
                "anthropic",
                model,
                ReasoningEffort::High,
                Some(4096),
                None,
            );
            assert_eq!(body["thinking"], json!({"type": "adaptive"}), "{model}");
            assert_eq!(body["output_config"]["effort"], "high");
            assert_eq!(body["max_tokens"], 4096);
        }
    }

    #[test]
    fn manual_thinking_fits_the_explicit_output_limit() {
        for limit in [512, 1024, 1025, 4096, 16_384, 64_000] {
            let mut body = Map::new();
            apply_anthropic_reasoning(
                &mut body,
                "anthropic",
                "claude-sonnet-4-5",
                ReasoningEffort::High,
                Some(limit),
                None,
            );
            assert_eq!(body["max_tokens"], limit);
            if limit <= 1024 {
                assert_eq!(body["thinking"], json!({"type": "disabled"}));
            } else {
                let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
                assert!((1024..u64::from(limit)).contains(&budget));
                assert_eq!(budget, u64::from((limit - 1024).clamp(1024, 16_384)));
            }
        }
    }

    #[test]
    fn max_maps_to_true_ceiling_per_family() {
        // GPT-5.4 -> xhigh
        let mut gpt54 = Map::new();
        apply_openai_reasoning(&mut gpt54, "openai", "gpt-5.4", ReasoningEffort::Max, false, None);
        assert_eq!(gpt54["reasoning_effort"], "xhigh");

        // GPT-5.4 Responses API -> reasoning.effort = xhigh
        let mut gpt54_resp = Map::new();
        apply_openai_reasoning(
            &mut gpt54_resp,
            "openai",
            "gpt-5.4",
            ReasoningEffort::Max,
            true,
            None,
        );
        assert_eq!(gpt54_resp["reasoning"]["effort"], "xhigh");

        // GPT-5.6 -> max
        let mut gpt56 = Map::new();
        apply_openai_reasoning(&mut gpt56, "openai", "gpt-5.6", ReasoningEffort::Max, false, None);
        assert_eq!(gpt56["reasoning_effort"], "max");

        // GLM-5.3-Flash -> thinking.enabled + reasoning_effort = max
        let mut glm = Map::new();
        apply_openai_reasoning(
            &mut glm,
            "zhipu",
            "GLM-5.3-Flash",
            ReasoningEffort::Max,
            false,
            None,
        );
        assert_eq!(glm["thinking"]["type"], "enabled");
        assert_eq!(glm["reasoning_effort"], "max");

        // o4-mini -> high (its true ceiling)
        let mut o4 = Map::new();
        apply_openai_reasoning(&mut o4, "openai", "o4-mini", ReasoningEffort::Max, false, None);
        assert_eq!(o4["reasoning_effort"], "high");

        // Claude 4.6 adaptive -> thinking.adaptive + output_config.effort = max
        let mut claude46 = Map::new();
        claude46.insert("temperature".into(), json!(0.7));
        apply_anthropic_reasoning(
            &mut claude46,
            "anthropic",
            "claude-sonnet-4-6",
            ReasoningEffort::Max,
            None,
            None,
        );
        assert_eq!(claude46["thinking"]["type"], "adaptive");
        assert_eq!(claude46["output_config"]["effort"], "max");
        assert!(claude46.get("temperature").is_none());

        // Claude 4.5 budget -> budget_tokens = 32768 & max_tokens > budget_tokens
        let mut claude45 = Map::new();
        claude45.insert("max_tokens".into(), json!(4096));
        apply_anthropic_reasoning(
            &mut claude45,
            "anthropic",
            "claude-sonnet-4-5",
            ReasoningEffort::Max,
            None,
            None,
        );
        assert_eq!(claude45["thinking"]["type"], "enabled");
        assert_eq!(claude45["thinking"]["budget_tokens"], 32_768);
        assert!(claude45["max_tokens"].as_u64().unwrap() > 32_768);

        // Unknown opted-in model -> safe "high"
        let mut custom = Map::new();
        apply_openai_reasoning(
            &mut custom,
            "custom",
            "my-internal-reasoning-v1",
            ReasoningEffort::Max,
            false,
            Some(true),
        );
        assert_eq!(custom["reasoning_effort"], "high");
    }
}

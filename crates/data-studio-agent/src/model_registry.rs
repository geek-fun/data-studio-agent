use serde::{Deserialize, Serialize};

use crate::reasoning::normalize_model_id;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TokenizerFamily {
    OpenAiCl100k,
    OpenAiO200k,
    Anthropic,
    DeepSeek,
    #[default]
    Generic,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelSpec {
    pub model_id: String,
    pub context_window: usize,
    pub output_reserve: usize,
    #[serde(skip)]
    pub tokenizer: TokenizerFamily,
}

const DEFAULT_OPENAI_RESERVE: usize = 16_000;
const DEFAULT_ANTHROPIC_WINDOW: usize = 200_000;
const DEFAULT_ANTHROPIC_RESERVE: usize = 20_000;
const DEFAULT_DEEPSEEK_RESERVE: usize = 8_000;
const DEFAULT_OLLAMA_WINDOW: usize = 8_192;
const DEFAULT_GENERIC_WINDOW: usize = 32_768;
const DEFAULT_GENERIC_RESERVE: usize = 4_096;

const OPENAI_MODELS: &[(&str, usize, usize, TokenizerFamily)] = &[
    ("gpt-5", 400_000, 32_000, TokenizerFamily::OpenAiO200k),
    ("o4", 200_000, 32_000, TokenizerFamily::OpenAiO200k),
    ("o3", 200_000, 32_000, TokenizerFamily::OpenAiO200k),
    ("o1-mini", 128_000, DEFAULT_OPENAI_RESERVE, TokenizerFamily::OpenAiO200k),
    ("o1", 200_000, 32_000, TokenizerFamily::OpenAiO200k),
    ("gpt-4.1", 1_047_576, 32_000, TokenizerFamily::OpenAiO200k),
    ("gpt-4o", 128_000, DEFAULT_OPENAI_RESERVE, TokenizerFamily::OpenAiO200k),
    ("gpt-4-turbo", 128_000, DEFAULT_OPENAI_RESERVE, TokenizerFamily::OpenAiCl100k),
    ("gpt-4", 8_192, 4_096, TokenizerFamily::OpenAiCl100k),
    ("gpt-3.5-turbo", 16_385, 4_096, TokenizerFamily::OpenAiCl100k),
];

const ANTHROPIC_MODELS: &[(&str, usize, usize)] = &[
    ("claude-opus-4-6", 200_000, 32_000),
    ("claude-sonnet-4-6", 200_000, 32_000),
    ("claude-sonnet-4-5", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-opus-4-5", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-haiku-4-5", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-sonnet-4", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-opus-4", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-3-7-sonnet", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-3-5-sonnet", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-3-5-haiku", 200_000, DEFAULT_ANTHROPIC_RESERVE),
    ("claude-3-opus", 200_000, DEFAULT_ANTHROPIC_RESERVE),
];

const DEEPSEEK_MODELS: &[(&str, usize, usize)] = &[
    ("deepseek-v4", 128_000, 16_000),
    ("deepseek-v3", 128_000, DEFAULT_DEEPSEEK_RESERVE),
    ("deepseek-r1", 128_000, 16_000),
    ("deepseek-chat", 128_000, DEFAULT_DEEPSEEK_RESERVE),
    ("deepseek-reasoner", 128_000, 16_000),
    ("deepseek-coder", 128_000, DEFAULT_DEEPSEEK_RESERVE),
];

const OTHER_MODELS: &[(&str, usize, usize, TokenizerFamily)] = &[
    ("gemini-4", 1_048_576, 32_000, TokenizerFamily::Generic),
    ("gemini-3", 1_048_576, 32_000, TokenizerFamily::Generic),
    ("gemini-2.5", 1_048_576, 32_000, TokenizerFamily::Generic),
    ("gemini-2.0", 1_048_576, 8_192, TokenizerFamily::Generic),
    ("gemini-1.5", 1_048_576, 8_192, TokenizerFamily::Generic),
    ("qwen3", 131_072, 16_000, TokenizerFamily::Generic),
    ("qwen2.5", 131_072, 8_192, TokenizerFamily::Generic),
    ("qwq", 131_072, 16_000, TokenizerFamily::Generic),
    ("kimi-k3", 256_000, 32_000, TokenizerFamily::Generic),
    ("kimi-k2", 131_072, 16_000, TokenizerFamily::Generic),
    ("k3", 256_000, 32_000, TokenizerFamily::Generic),
    ("glm-5", 200_000, 32_000, TokenizerFamily::Generic),
    ("glm-4", 128_000, 16_000, TokenizerFamily::Generic),
    ("minimax-m3", 200_000, 32_000, TokenizerFamily::Generic),
    ("minimax", 128_000, 16_000, TokenizerFamily::Generic),
    ("grok-4", 256_000, 32_000, TokenizerFamily::Generic),
    ("grok-3", 131_072, 16_000, TokenizerFamily::Generic),
    ("mistral", 128_000, 8_192, TokenizerFamily::Generic),
    ("codestral", 256_000, 8_192, TokenizerFamily::Generic),
];

fn matches_prefix(id: &str, prefix: &str) -> bool {
    id == prefix || id.starts_with(prefix)
}

pub fn resolve_spec(provider: &str, model_id: &str) -> ModelSpec {
    let lower = normalize_model_id(model_id);
    let provider_lower = provider.trim().to_ascii_lowercase();

    if provider_lower == "deep_seek"
        || provider_lower == "deepseek"
        || lower.starts_with("deepseek")
    {
        for (id, ctx, reserve) in DEEPSEEK_MODELS {
            if matches_prefix(&lower, id) {
                return ModelSpec {
                    model_id: model_id.to_string(),
                    context_window: *ctx,
                    output_reserve: *reserve,
                    tokenizer: TokenizerFamily::DeepSeek,
                };
            }
        }
        return ModelSpec {
            model_id: model_id.to_string(),
            context_window: 128_000,
            output_reserve: DEFAULT_DEEPSEEK_RESERVE,
            tokenizer: TokenizerFamily::DeepSeek,
        };
    }

    if provider_lower == "anthropic" || provider_lower == "claude" || lower.starts_with("claude") {
        for (id, ctx, reserve) in ANTHROPIC_MODELS {
            if matches_prefix(&lower, id) {
                return ModelSpec {
                    model_id: model_id.to_string(),
                    context_window: *ctx,
                    output_reserve: *reserve,
                    tokenizer: TokenizerFamily::Anthropic,
                };
            }
        }
        return ModelSpec {
            model_id: model_id.to_string(),
            context_window: DEFAULT_ANTHROPIC_WINDOW,
            output_reserve: DEFAULT_ANTHROPIC_RESERVE,
            tokenizer: TokenizerFamily::Anthropic,
        };
    }

    let is_local_provider = matches!(provider_lower.as_str(), "ollama" | "lm_studio" | "lm-studio");

    for (id, ctx, reserve, tk) in OPENAI_MODELS {
        if matches_prefix(&lower, id) {
            return ModelSpec {
                model_id: model_id.to_string(),
                context_window: *ctx,
                output_reserve: *reserve,
                tokenizer: *tk,
            };
        }
    }

    for (id, ctx, reserve, tk) in OTHER_MODELS {
        if matches_prefix(&lower, id) {
            return ModelSpec {
                model_id: model_id.to_string(),
                context_window: *ctx,
                output_reserve: *reserve,
                tokenizer: *tk,
            };
        }
    }

    if is_local_provider {
        return ModelSpec {
            model_id: model_id.to_string(),
            context_window: DEFAULT_OLLAMA_WINDOW,
            output_reserve: 2_048,
            tokenizer: TokenizerFamily::Generic,
        };
    }

    ModelSpec {
        model_id: model_id.to_string(),
        context_window: DEFAULT_GENERIC_WINDOW,
        output_reserve: DEFAULT_GENERIC_RESERVE,
        tokenizer: TokenizerFamily::Generic,
    }
}

pub fn apply_overrides(spec: ModelSpec, context_window_override: Option<usize>) -> ModelSpec {
    match context_window_override {
        Some(w) if w >= 1_024 => {
            // Clamp output_reserve so usable_window never collapses to 0.
            let max_reserve = (w / 2).min(w.saturating_sub(512));
            let output_reserve = spec.output_reserve.min(max_reserve);
            ModelSpec { context_window: w, output_reserve, ..spec }
        },
        _ => spec,
    }
}

pub fn usable_window(spec: &ModelSpec) -> usize {
    spec.context_window.saturating_sub(spec.output_reserve)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_provider_uses_known_model_window_before_8k_fallback() {
        let known = resolve_spec("ollama", "qwen3:32b");
        assert!(known.context_window >= 32_000, "got {}", known.context_window);
        let unknown = resolve_spec("ollama", "my-tiny-custom-model");
        assert_eq!(unknown.context_window, DEFAULT_OLLAMA_WINDOW);
    }

    #[test]
    fn small_context_override_clamps_output_reserve() {
        let base = resolve_spec("openai", "gpt-5.4");
        let overridden = apply_overrides(base, Some(4_096));
        assert_eq!(overridden.context_window, 4_096);
        assert!(usable_window(&overridden) >= 2_048);
    }
}

pub mod anthropic;
pub mod openai;
pub mod responses;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::reasoning::ReasoningEffort;

pub use self::{
    anthropic::AnthropicChatFormatter, openai::OpenAIChatFormatter,
    responses::OpenAIResponsesFormatter,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingBlock {
    #[serde(rename = "type")]
    pub block_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<String>,
}

/// Provider-agnostic message representation.
pub struct LlmMessage {
    pub role: String,
    pub text_content: String,
    pub tool_calls: Option<Vec<LlmToolCall>>,
    pub tool_call_id: Option<String>,
    pub thinking: Option<String>,
    pub thinking_blocks: Option<Vec<ThinkingBlock>>,
}

pub struct LlmToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cached_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatRequestOptions {
    pub provider: String,
    pub max_output_tokens: Option<u32>,
    pub reasoning_effort: ReasoningEffort,
    pub supports_reasoning_override: Option<bool>,
    pub enable_prompt_cache: bool,
    pub prompt_cache_key: Option<String>,
    pub include_usage: bool,
}

impl ChatRequestOptions {
    pub fn from_settings(settings: &Value) -> Self {
        let provider =
            settings.get("provider").and_then(Value::as_str).unwrap_or_default().to_string();
        let max_output_tokens = settings
            .get("maxOutputTokens")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&v| v > 0);
        let reasoning_effort = settings
            .get("reasoningEffort")
            .and_then(Value::as_str)
            .map(ReasoningEffort::from_str_lossy)
            .unwrap_or_default();
        let supports_reasoning_override =
            settings.get("supportsReasoning").and_then(Value::as_bool);
        let enable_prompt_cache =
            settings.get("enablePromptCache").and_then(Value::as_bool).unwrap_or(false);
        let prompt_cache_key = settings
            .get("promptCacheKey")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let include_usage =
            settings.get("includeUsage").and_then(Value::as_bool).unwrap_or_else(|| {
                settings["apiCompatibility"] != "local"
                    && matches!(provider.to_ascii_lowercase().as_str(), "openai" | "open_ai")
            });
        Self {
            provider,
            max_output_tokens,
            reasoning_effort,
            supports_reasoning_override,
            enable_prompt_cache,
            prompt_cache_key,
            include_usage,
        }
    }
}

/// A single SSE event parsed by a ChatFormatter.
/// Not all fields are populated on every event — the accumulator merges them.
#[derive(Default, Debug)]
pub struct StreamDelta {
    pub content_delta: String,
    pub thinking_delta: String,
    pub thinking_signature_delta: String,
    pub thinking_block_started: bool,
    pub redacted_thinking_data: Option<String>,
    pub encrypted_reasoning_data: Option<String>,
    pub tool_call_deltas: Vec<StreamToolCallDelta>,
    pub finish_reason: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(Default, Debug)]
pub struct StreamToolCallDelta {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub arguments_delta: String,
}

/// Provider-agnostic formatter trait.
pub trait ChatFormatter: Send + Sync {
    /// The URL path for chat completions (e.g. "/chat/completions", "/responses", "/messages")
    fn chat_path(&self) -> &str;

    /// Build the HTTP request body from the internal message representation.
    fn build_request(
        &self,
        model: &str,
        system_prompt: Option<&str>,
        messages: &[LlmMessage],
        tools: Option<&serde_json::Value>,
        stream: bool,
    ) -> serde_json::Value;

    /// Build the HTTP request body with optional reasoning & token controls.
    fn build_request_with_options(
        &self,
        model: &str,
        system_prompt: Option<&str>,
        messages: &[LlmMessage],
        tools: Option<&serde_json::Value>,
        stream: bool,
        _options: &ChatRequestOptions,
    ) -> serde_json::Value {
        self.build_request(model, system_prompt, messages, tools, stream)
    }

    /// Parse a single SSE "data:" line into a StreamDelta.
    fn parse_chunk(&self, data: &str) -> Result<StreamDelta, String>;

    /// Extract plain assistant text from a non-streaming response JSON body.
    fn extract_non_streaming_text(&self, payload: &serde_json::Value) -> String {
        payload["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_owned()
    }
}

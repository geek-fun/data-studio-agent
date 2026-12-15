use serde_json::{json, Value};

use crate::reasoning::{apply_openai_reasoning, uses_max_completion_tokens};

use super::{
    ChatFormatter, ChatRequestOptions, LlmMessage, StreamDelta, StreamToolCallDelta, TokenUsage,
};

pub struct OpenAIChatFormatter {
    /// Whether to echo back `reasoning_content` from the prior assistant
    /// message into the next request body.
    ///
    /// - **DeepSeek** (deepseek-chat, deepseek-v3/v4): REQUIRED for tool-call
    ///   turns — the API returns 400 if reasoning_content is missing on a
    ///   subsequent request that references prior tool_calls.
    /// - **OpenAI Chat Completions** (o1, o3): NOT accepted — OpenAI rejects
    ///   requests that include `reasoning_content`. Reasoning state is
    ///   managed via the Responses API (`previous_response_id`).
    /// - **Anthropic**: has its own `AnthropicChatFormatter` — not affected.
    ///
    /// Default: `false` — opt-in per provider; matches the OpenAI Agents SDK
    /// `should_replay_reasoning_content` hook pattern.
    pub replay_reasoning: bool,
}

impl OpenAIChatFormatter {
    pub fn new() -> Self {
        Self { replay_reasoning: false }
    }
}

impl Default for OpenAIChatFormatter {
    fn default() -> Self {
        Self::new()
    }
}

impl ChatFormatter for OpenAIChatFormatter {
    fn chat_path(&self) -> &str {
        "/chat/completions"
    }

    fn build_request(
        &self,
        model: &str,
        system_prompt: Option<&str>,
        messages: &[LlmMessage],
        tools: Option<&Value>,
        stream: bool,
    ) -> Value {
        let mut result_messages: Vec<Value> = Vec::new();
        let top_sys = system_prompt.filter(|s| !s.is_empty());
        if let Some(sys) = top_sys {
            result_messages.push(json!({"role": "system", "content": sys}));
        }
        for (idx, msg) in messages.iter().enumerate() {
            // Defense-in-depth: avoid duplicating an identical leading system prompt.
            if idx == 0 && msg.role == "system" && top_sys == Some(msg.text_content.as_str()) {
                continue;
            }
            match msg.role.as_str() {
                "user" | "system" => {
                    result_messages.push(json!({"role": msg.role, "content": msg.text_content}));
                },
                "assistant" => {
                    let mut m = json!({"role": "assistant", "content": msg.text_content});
                    if self.replay_reasoning {
                        if let Some(ref thinking) = msg.thinking {
                            if !thinking.is_empty() {
                                m["reasoning_content"] = Value::String(thinking.clone());
                            }
                        }
                    }
                    if let Some(ref calls) = msg.tool_calls {
                        let tc: Vec<Value> = calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments
                                    }
                                })
                            })
                            .collect();
                        m["tool_calls"] = Value::Array(tc);
                    }
                    result_messages.push(m);
                },
                "tool" => {
                    result_messages.push(json!({
                        "role": "tool",
                        "tool_call_id": msg.tool_call_id,
                        "content": msg.text_content
                    }));
                },
                _ => result_messages.push(json!({"role": msg.role, "content": msg.text_content})),
            }
        }
        let mut body = json!({
            "model": model,
            "messages": result_messages,
            "stream": stream,
        });
        if let Some(t) = tools {
            if t.is_array() && !t.as_array().map(|a| a.is_empty()).unwrap_or(true) {
                body["tools"] = t.clone();
            }
        }
        body
    }

    fn build_request_with_options(
        &self,
        model: &str,
        system_prompt: Option<&str>,
        messages: &[LlmMessage],
        tools: Option<&Value>,
        stream: bool,
        options: &ChatRequestOptions,
    ) -> Value {
        let mut body = self.build_request(model, system_prompt, messages, tools, stream);
        if let Some(obj) = body.as_object_mut() {
            if let Some(tokens) = options.max_output_tokens {
                if tokens > 0 {
                    let key = if uses_max_completion_tokens(model) {
                        "max_completion_tokens"
                    } else {
                        "max_tokens"
                    };
                    obj.insert(key.to_string(), json!(tokens));
                }
            }
            if stream && options.include_usage {
                let prov = options.provider.to_ascii_lowercase();
                if !matches!(prov.as_str(), "ollama" | "lm_studio" | "lm-studio") {
                    obj.insert("stream_options".to_string(), json!({ "include_usage": true }));
                }
            }
            if options.enable_prompt_cache {
                if let Some(ref key) = options.prompt_cache_key {
                    let prov = options.provider.to_ascii_lowercase();
                    if matches!(prov.as_str(), "openai" | "open_ai") {
                        obj.insert("prompt_cache_key".to_string(), Value::String(key.clone()));
                    }
                }
            }
            apply_openai_reasoning(
                obj,
                &options.provider,
                model,
                options.reasoning_effort,
                false,
                options.supports_reasoning_override,
            );
        }
        body
    }

    fn parse_chunk(&self, data: &str) -> Result<StreamDelta, String> {
        if data == "[DONE]" {
            return Ok(StreamDelta {
                finish_reason: Some("stop".into()),
                ..StreamDelta::default()
            });
        }
        let v: Value =
            serde_json::from_str(data).map_err(|e| format!("JSON parse error: {}", e))?;
        if let Some(err) = v.get("error") {
            let msg =
                err.get("message").and_then(|m| m.as_str()).unwrap_or("Unknown OpenAI API error");
            return Err(format!("OpenAI API error: {}", msg));
        }
        let usage = v.get("usage").and_then(|u| {
            let input_tokens = u
                .get("prompt_tokens")
                .or_else(|| u.get("input_tokens"))
                .and_then(|n| n.as_u64())?;
            let output_tokens = u
                .get("completion_tokens")
                .or_else(|| u.get("output_tokens"))
                .and_then(|n| n.as_u64())
                .unwrap_or(0);
            let cached_tokens = u
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|n| n.as_u64())
                .or_else(|| u.get("prompt_cache_hit_tokens").and_then(|n| n.as_u64()));
            let reasoning_tokens = u
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(|n| n.as_u64());
            Some(TokenUsage { input_tokens, output_tokens, cached_tokens, reasoning_tokens })
        });
        let Some(choice) = v.get("choices").and_then(|c| c.get(0)) else {
            if usage.is_some() {
                return Ok(StreamDelta { usage, ..StreamDelta::default() });
            }
            return Err("no choices".to_string());
        };
        let delta = choice.get("delta").ok_or_else(|| "no delta".to_string())?;
        let content = delta.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
        let thinking = delta
            .get("reasoning_content")
            .or_else(|| delta.get("reasoning"))
            .or_else(|| delta.get("thinking"))
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        let finish_reason =
            choice.get("finish_reason").and_then(|r| r.as_str()).map(|s| s.to_string());
        let mut tool_call_deltas = Vec::new();
        if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
            for tc in tcs {
                let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                let id = tc.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let name = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let args = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                tool_call_deltas.push(StreamToolCallDelta {
                    index: idx,
                    id,
                    name,
                    arguments_delta: args,
                });
            }
        }
        Ok(StreamDelta {
            content_delta: content,
            thinking_delta: thinking,
            tool_call_deltas,
            finish_reason,
            usage,
            ..StreamDelta::default()
        })
    }

    fn extract_non_streaming_text(&self, payload: &Value) -> String {
        payload["choices"][0]["message"]["content"].as_str().unwrap_or_default().to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat_formatter::{LlmMessage, LlmToolCall},
        reasoning::ReasoningEffort,
    };

    fn make_fmt() -> OpenAIChatFormatter {
        OpenAIChatFormatter::new()
    }

    fn user_msg(text: &str) -> LlmMessage {
        LlmMessage {
            role: "user".into(),
            text_content: text.into(),
            tool_calls: None,
            tool_call_id: None,
            thinking: None,
            thinking_blocks: None,
        }
    }

    #[test]
    fn test_build_request_with_system_and_user() {
        let f = make_fmt();
        let msgs = vec![user_msg("Hello")];
        let body = f.build_request("gpt-4", Some("You are helpful."), &msgs, None, true);
        assert_eq!(body["model"], "gpt-4");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "system");
        assert_eq!(body["messages"][0]["content"], "You are helpful.");
        assert_eq!(body["messages"][1]["role"], "user");
        assert_eq!(body["messages"][1]["content"], "Hello");
    }

    #[test]
    fn test_build_request_no_system_prompt() {
        let f = make_fmt();
        let msgs = vec![user_msg("Hi")];
        let body = f.build_request("gpt-4", None, &msgs, None, false);
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(body["messages"][0]["role"], "user");
    }

    #[test]
    fn test_build_request_with_tool_call() {
        let f = OpenAIChatFormatter { replay_reasoning: true };
        let msgs = vec![LlmMessage {
            role: "assistant".into(),
            text_content: "Let me search".into(),
            tool_calls: Some(vec![LlmToolCall {
                id: "call_1".into(),
                name: "search".into(),
                arguments: r#"{"q":"test"}"#.into(),
            }]),
            tool_call_id: None,
            thinking: Some("I need to find this".into()),
            thinking_blocks: None,
        }];
        let body = f.build_request("gpt-4", None, &msgs, None, true);
        let assistant = &body["messages"][0];
        assert_eq!(assistant["role"], "assistant");
        assert_eq!(assistant["reasoning_content"], "I need to find this");
        assert_eq!(assistant["tool_calls"][0]["function"]["name"], "search");
    }

    #[test]
    fn test_build_request_with_tools_param() {
        let f = make_fmt();
        let msgs = vec![user_msg("Search for X")];
        let tools = json!([{
            "type": "function",
            "function": { "name": "search", "description": "Search tool", "parameters": { "type": "object" } }
        }]);
        let body = f.build_request("gpt-4", None, &msgs, Some(&tools), true);
        assert!(body["tools"].is_array());
        assert_eq!(body["tools"][0]["function"]["name"], "search");
    }

    #[test]
    fn test_build_request_tool_result() {
        let f = make_fmt();
        let msgs = vec![LlmMessage {
            role: "tool".into(),
            text_content: "Result data".into(),
            tool_calls: None,
            tool_call_id: Some("call_1".into()),
            thinking: None,
            thinking_blocks: None,
        }];
        let body = f.build_request("gpt-4", None, &msgs, None, true);
        assert_eq!(body["messages"][0]["role"], "tool");
        assert_eq!(body["messages"][0]["tool_call_id"], "call_1");
    }

    #[test]
    fn test_build_request_with_options_uses_max_completion_tokens_and_reasoning() {
        let f = make_fmt();
        let msgs = vec![user_msg("Plan carefully")];
        let opts = ChatRequestOptions {
            provider: "openai".into(),
            max_output_tokens: Some(4096),
            reasoning_effort: ReasoningEffort::Max,
            supports_reasoning_override: None,
            ..ChatRequestOptions::default()
        };
        let body = f.build_request_with_options("gpt-5.4", None, &msgs, None, true, &opts);
        assert_eq!(body["max_completion_tokens"], 4096);
        assert!(body.get("max_tokens").is_none());
        assert_eq!(body["reasoning_effort"], "xhigh");
    }

    #[test]
    fn test_parse_chunk_content_delta() {
        let f = make_fmt();
        let data = r#"{"choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.content_delta, "Hello");
        assert!(delta.finish_reason.is_none());
    }

    #[test]
    fn test_parse_chunk_thinking_delta() {
        let f = make_fmt();
        let data = r#"{"choices":[{"index":0,"delta":{"reasoning_content":"thinking..."},"finish_reason":null}]}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.thinking_delta, "thinking...");

        let data_alt = r#"{"choices":[{"index":0,"delta":{"reasoning":"alt thinking"},"finish_reason":null}]}"#;
        let delta_alt = f.parse_chunk(data_alt).unwrap();
        assert_eq!(delta_alt.thinking_delta, "alt thinking");
    }

    #[test]
    fn test_parse_chunk_tool_calls() {
        let f = make_fmt();
        let data = r#"{"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"search","arguments":"{\"q\":\"test\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.tool_call_deltas.len(), 1);
        assert_eq!(delta.tool_call_deltas[0].name, "search");
        assert_eq!(delta.finish_reason, Some("tool_calls".into()));
    }

    #[test]
    fn test_parse_chunk_done() {
        let f = make_fmt();
        let delta = f.parse_chunk("[DONE]").unwrap();
        assert_eq!(delta.finish_reason, Some("stop".into()));
    }

    #[test]
    fn test_parse_chunk_finish_reason() {
        let f = make_fmt();
        let data = r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.finish_reason, Some("stop".into()));
    }

    #[test]
    fn test_parse_chunk_invalid_json() {
        let f = make_fmt();
        let result = f.parse_chunk("not json");
        assert!(result.is_err());
    }

    #[test]
    fn test_deduplicates_matching_leading_system_prompt() {
        let f = make_fmt();
        let msgs = vec![
            LlmMessage {
                role: "system".into(),
                text_content: "Same prompt".into(),
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
                thinking_blocks: None,
            },
            user_msg("Hi"),
        ];
        let body = f.build_request("gpt-4o", Some("Same prompt"), &msgs, None, true);
        let system_count =
            body["messages"].as_array().unwrap().iter().filter(|m| m["role"] == "system").count();
        assert_eq!(system_count, 1);
    }

    #[test]
    fn test_parse_chunk_usage_only_and_stream_error() {
        let f = make_fmt();
        let usage_chunk = r#"{"choices":[],"usage":{"prompt_tokens":120,"completion_tokens":45,"prompt_tokens_details":{"cached_tokens":64}}}"#;
        let delta = f.parse_chunk(usage_chunk).unwrap();
        let usage = delta.usage.expect("usage should parse when choices is empty");
        assert_eq!(usage.input_tokens, 120);
        assert_eq!(usage.output_tokens, 45);
        assert_eq!(usage.cached_tokens, Some(64));

        let err_chunk = r#"{"error":{"message":"rate limit exceeded"}}"#;
        let err = f.parse_chunk(err_chunk).unwrap_err();
        assert!(err.contains("OpenAI API error"));
        assert!(err.contains("rate limit exceeded"));
    }
}

use serde_json::{json, Value};

use crate::reasoning::apply_anthropic_reasoning;

use super::{
    ChatFormatter, ChatRequestOptions, LlmMessage, StreamDelta, StreamToolCallDelta, TokenUsage,
};

pub struct AnthropicChatFormatter;

impl ChatFormatter for AnthropicChatFormatter {
    fn chat_path(&self) -> &str {
        "/messages"
    }

    fn build_request(
        &self,
        model: &str,
        system_prompt: Option<&str>,
        messages: &[LlmMessage],
        tools: Option<&Value>,
        stream: bool,
    ) -> Value {
        let mut system_parts = Vec::new();
        let top_sys = system_prompt.filter(|s| !s.is_empty());
        if let Some(sys) = top_sys {
            system_parts.push(sys.to_string());
        }
        let mut anthropic_msgs: Vec<Value> = Vec::new();
        for (idx, msg) in messages.iter().enumerate() {
            if msg.role == "system" {
                if !msg.text_content.is_empty()
                    && !(idx == 0 && top_sys == Some(msg.text_content.as_str()))
                {
                    system_parts.push(msg.text_content.clone());
                }
                continue;
            }
            match msg.role.as_str() {
                "user" => {
                    anthropic_msgs.push(json!({
                        "role": "user",
                        "content": [{"type": "text", "text": msg.text_content}]
                    }));
                },
                "assistant" => {
                    let mut content: Vec<Value> = vec![];
                    if let Some(ref blocks) = msg.thinking_blocks {
                        for block in blocks {
                            if block.block_type == "redacted_thinking" {
                                if let Some(ref data) = block.data {
                                    content.push(json!({
                                        "type": "redacted_thinking",
                                        "data": data,
                                    }));
                                }
                            } else if block.block_type == "thinking" {
                                if let (Some(ref thinking), Some(ref signature)) =
                                    (&block.thinking, &block.signature)
                                {
                                    if !signature.is_empty() {
                                        content.push(json!({
                                            "type": "thinking",
                                            "thinking": thinking,
                                            "signature": signature,
                                        }));
                                    }
                                }
                            }
                        }
                    }
                    if !msg.text_content.is_empty() {
                        content.push(json!({"type": "text", "text": msg.text_content}));
                    }
                    if let Some(ref tool_calls) = msg.tool_calls {
                        for tc in tool_calls {
                            let args: Value =
                                serde_json::from_str(&tc.arguments).unwrap_or(json!({}));
                            content.push(json!({
                                "type": "tool_use",
                                "id": tc.id,
                                "name": tc.name,
                                "input": args
                            }));
                        }
                    }
                    anthropic_msgs.push(json!({"role": "assistant", "content": content}));
                },
                "tool" => {
                    let result_block = json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id,
                        "content": msg.text_content
                    });
                    // Coalesce consecutive tool results into a single `user` turn
                    // as required by Anthropic's alternating-role API contract.
                    let can_append = anthropic_msgs.last().is_some_and(|prev| {
                        prev.get("role").and_then(Value::as_str) == Some("user")
                            && prev.get("content").and_then(Value::as_array).is_some_and(|blocks| {
                                blocks.first().and_then(|b| b.get("type")).and_then(Value::as_str)
                                    == Some("tool_result")
                            })
                    });
                    if can_append {
                        if let Some(arr) = anthropic_msgs
                            .last_mut()
                            .and_then(|prev| prev.get_mut("content"))
                            .and_then(Value::as_array_mut)
                        {
                            arr.push(result_block);
                        }
                    } else {
                        anthropic_msgs.push(json!({
                            "role": "user",
                            "content": [result_block]
                        }));
                    }
                },
                _ => {
                    anthropic_msgs.push(json!({
                        "role": msg.role,
                        "content": [{"type": "text", "text": msg.text_content}]
                    }));
                },
            }
        }
        let mut body = json!({
            "model": model,
            "messages": anthropic_msgs,
            "stream": stream,
            "max_tokens": 4096,
        });
        let system_text = system_parts.join("\n");
        if !system_text.is_empty() {
            body["system"] = Value::String(system_text);
        }
        if let Some(t) = tools {
            if t.is_array() && !t.as_array().map(|a| a.is_empty()).unwrap_or(true) {
                let formatted: Vec<Value> = t
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(|tool| {
                        let f = tool.get("function")?;
                        Some(json!({
                            "name": f.get("name")?.as_str()?,
                            "description": f.get("description")
                                .and_then(|d| d.as_str())
                                .unwrap_or(""),
                            "input_schema": f.get("parameters")
                                .cloned()
                                .unwrap_or(json!({"type": "object", "properties": {}}))
                        }))
                    })
                    .collect();
                body["tools"] = Value::Array(formatted);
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
            if options.enable_prompt_cache {
                if let Some(sys) = obj.get("system").and_then(Value::as_str).map(str::to_owned) {
                    if !sys.is_empty() {
                        obj.insert(
                            "system".to_string(),
                            json!([{
                                "type": "text",
                                "text": sys,
                                "cache_control": { "type": "ephemeral" }
                            }]),
                        );
                    }
                }
                if let Some(arr) = obj.get_mut("tools").and_then(Value::as_array_mut) {
                    if let Some(last) = arr.last_mut().and_then(Value::as_object_mut) {
                        last.insert("cache_control".to_string(), json!({ "type": "ephemeral" }));
                    }
                }
            }
            apply_anthropic_reasoning(
                obj,
                &options.provider,
                model,
                options.reasoning_effort,
                options.max_output_tokens,
                options.supports_reasoning_override,
            );
        }
        body
    }

    fn parse_chunk(&self, data: &str) -> Result<StreamDelta, String> {
        if data == "[DONE]" {
            return Ok(StreamDelta {
                finish_reason: Some("end_turn".into()),
                ..StreamDelta::default()
            });
        }
        let raw = data.strip_prefix("data: ").unwrap_or(data);
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("JSON parse error: {}", e))?;
        let event_type = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match event_type {
            "content_block_delta" => {
                let delta = v.get("delta").ok_or("no delta")?;
                let delta_type = delta.get("type").and_then(|t| t.as_str()).unwrap_or("");
                match delta_type {
                    "thinking_delta" => {
                        let thinking = delta
                            .get("thinking")
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string();
                        Ok(StreamDelta { thinking_delta: thinking, ..StreamDelta::default() })
                    },
                    "signature_delta" => {
                        let signature = delta
                            .get("signature")
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string();
                        Ok(StreamDelta {
                            thinking_signature_delta: signature,
                            ..StreamDelta::default()
                        })
                    },
                    "input_json_delta" => {
                        let partial = delta
                            .get("partial_json")
                            .and_then(|p| p.as_str())
                            .unwrap_or("")
                            .to_string();
                        let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                        Ok(StreamDelta {
                            tool_call_deltas: vec![StreamToolCallDelta {
                                index: idx,
                                id: String::new(),
                                name: String::new(),
                                arguments_delta: partial,
                            }],
                            ..StreamDelta::default()
                        })
                    },
                    _ => {
                        let text =
                            delta.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
                        Ok(StreamDelta { content_delta: text, ..StreamDelta::default() })
                    },
                }
            },
            "content_block_start" => {
                let block = v.get("content_block").ok_or("no content_block")?;
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("tool_use") => {
                        let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                        let id = block.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        let name =
                            block.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
                        Ok(StreamDelta {
                            tool_call_deltas: vec![StreamToolCallDelta {
                                index: idx,
                                id,
                                name,
                                arguments_delta: String::new(),
                            }],
                            ..StreamDelta::default()
                        })
                    },
                    Some("thinking") => {
                        let initial = block
                            .get("thinking")
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string();
                        let initial_sig = block
                            .get("signature")
                            .and_then(|s| s.as_str())
                            .unwrap_or("")
                            .to_string();
                        Ok(StreamDelta {
                            thinking_delta: initial,
                            thinking_signature_delta: initial_sig,
                            thinking_block_started: true,
                            ..StreamDelta::default()
                        })
                    },
                    Some("redacted_thinking") => {
                        let redacted =
                            block.get("data").and_then(|d| d.as_str()).map(|s| s.to_string());
                        Ok(StreamDelta {
                            redacted_thinking_data: redacted,
                            ..StreamDelta::default()
                        })
                    },
                    _ => Ok(StreamDelta::default()),
                }
            },
            "input_json_delta" => {
                let partial = v
                    .get("delta")
                    .and_then(|d| d.get("partial_json"))
                    .and_then(|p| p.as_str())
                    .unwrap_or("")
                    .to_string();
                let idx = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                Ok(StreamDelta {
                    tool_call_deltas: vec![StreamToolCallDelta {
                        index: idx,
                        id: String::new(),
                        name: String::new(),
                        arguments_delta: partial,
                    }],
                    ..StreamDelta::default()
                })
            },
            "message_start" => {
                let usage = v.get("message").and_then(|m| m.get("usage")).map(|u| {
                    let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cached_tokens = u.get("cache_read_input_tokens").and_then(Value::as_u64);
                    TokenUsage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        reasoning_tokens: None,
                    }
                });
                Ok(StreamDelta { usage, ..StreamDelta::default() })
            },
            "message_delta" => {
                let stop = v
                    .get("delta")
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(|s| s.as_str())
                    .map(|s| s.to_string());
                let usage = v.get("usage").map(|u| {
                    let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cached_tokens = u.get("cache_read_input_tokens").and_then(Value::as_u64);
                    TokenUsage {
                        input_tokens,
                        output_tokens,
                        cached_tokens,
                        reasoning_tokens: None,
                    }
                });
                Ok(StreamDelta { finish_reason: stop, usage, ..StreamDelta::default() })
            },
            "message_stop" => {
                Ok(StreamDelta { finish_reason: Some("end_turn".into()), ..StreamDelta::default() })
            },
            "ping" => Ok(StreamDelta::default()),
            "content_block_stop" => Ok(StreamDelta::default()),
            _ => {
                if v.get("error").is_some() {
                    let msg = v
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(|m| m.as_str())
                        .unwrap_or("Unknown Anthropic error");
                    Err(format!("Anthropic API error: {}", msg))
                } else {
                    Ok(StreamDelta::default())
                }
            },
        }
    }

    fn extract_non_streaming_text(&self, payload: &Value) -> String {
        payload["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|block| block["type"] == "text")
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        chat_formatter::{LlmMessage, LlmToolCall, ThinkingBlock},
        reasoning::ReasoningEffort,
    };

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
    fn test_build_request_system_user() {
        let f = AnthropicChatFormatter;
        let msgs = vec![user_msg("Hello")];
        let body = f.build_request("claude-sonnet-4", Some("Be helpful."), &msgs, None, true);
        assert_eq!(body["model"], "claude-sonnet-4");
        assert_eq!(body["system"], "Be helpful.");
        assert_eq!(body["stream"], true);
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"][0]["type"], "text");
        assert_eq!(body["messages"][0]["content"][0]["text"], "Hello");
    }

    #[test]
    fn test_build_request_tool_use_with_signed_thinking_replay() {
        let f = AnthropicChatFormatter;
        let msgs = vec![LlmMessage {
            role: "assistant".into(),
            text_content: "Using tool".into(),
            tool_calls: Some(vec![LlmToolCall {
                id: "tu_1".into(),
                name: "get_weather".into(),
                arguments: r#"{"city":"Paris"}"#.into(),
            }]),
            tool_call_id: None,
            thinking: Some("checking weather".into()),
            thinking_blocks: Some(vec![ThinkingBlock {
                block_type: "thinking".into(),
                thinking: Some("checking weather".into()),
                signature: Some("sig_abc123".into()),
                data: None,
            }]),
        }];
        let body = f.build_request("claude-4", None, &msgs, None, true);
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0]["type"], "thinking");
        assert_eq!(content[0]["signature"], "sig_abc123");
        assert_eq!(content[1]["type"], "text");
        assert_eq!(content[1]["text"], "Using tool");
        assert_eq!(content[2]["type"], "tool_use");
        assert_eq!(content[2]["id"], "tu_1");
        assert_eq!(content[2]["name"], "get_weather");
        assert_eq!(content[2]["input"]["city"], "Paris");
    }

    #[test]
    fn test_build_request_tool_result() {
        let f = AnthropicChatFormatter;
        let msgs = vec![LlmMessage {
            role: "tool".into(),
            text_content: "Sunny 25C".into(),
            tool_calls: None,
            tool_call_id: Some("tu_1".into()),
            thinking: None,
            thinking_blocks: None,
        }];
        let body = f.build_request("claude-4", None, &msgs, None, true);
        let msg = &body["messages"][0];
        assert_eq!(msg["role"], "user");
        assert_eq!(msg["content"][0]["type"], "tool_result");
        assert_eq!(msg["content"][0]["tool_use_id"], "tu_1");
        assert_eq!(msg["content"][0]["content"], "Sunny 25C");
    }

    #[test]
    fn test_build_request_with_tools_param() {
        let f = AnthropicChatFormatter;
        let msgs = vec![user_msg("Get weather")];
        let tools = json!([{
            "type": "function",
            "function": { "name": "get_weather", "description": "Get weather", "parameters": {"type": "object", "properties": {"city": {"type": "string"}} } }
        }]);
        let body = f.build_request("claude-4", None, &msgs, Some(&tools), false);
        assert!(body["tools"].is_array());
        assert_eq!(body["tools"][0]["name"], "get_weather");
        assert!(body["tools"][0]["input_schema"].is_object());
    }

    #[test]
    fn test_build_request_no_system() {
        let f = AnthropicChatFormatter;
        let msgs = vec![user_msg("Hi")];
        let body = f.build_request("claude-4", None, &msgs, None, false);
        assert!(body.get("system").is_none());
        assert_eq!(body["messages"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn test_build_request_with_options_claude_46_adaptive_max() {
        let f = AnthropicChatFormatter;
        let msgs = vec![user_msg("Debug kernel panic")];
        let opts = ChatRequestOptions {
            provider: "anthropic".into(),
            max_output_tokens: None,
            reasoning_effort: ReasoningEffort::Max,
            supports_reasoning_override: None,
            ..ChatRequestOptions::default()
        };
        let body =
            f.build_request_with_options("claude-sonnet-4-6", None, &msgs, None, true, &opts);
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "max");
    }

    #[test]
    fn test_parse_chunk_content_block_delta_text_thinking_signature_and_nested_input_json() {
        let f = AnthropicChatFormatter;
        let text = f
            .parse_chunk(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"Hello"}}"#,
            )
            .unwrap();
        assert_eq!(text.content_delta, "Hello");

        let thinking = f
            .parse_chunk(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 1"}}"#,
            )
            .unwrap();
        assert_eq!(thinking.thinking_delta, "step 1");

        let sig = f
            .parse_chunk(
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig_xyz"}}"#,
            )
            .unwrap();
        assert_eq!(sig.thinking_signature_delta, "sig_xyz");

        let nested_json = f
            .parse_chunk(
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"cmd\":\"ls\"}"}}"#,
            )
            .unwrap();
        assert_eq!(nested_json.tool_call_deltas.len(), 1);
        assert_eq!(nested_json.tool_call_deltas[0].index, 1);
        assert_eq!(nested_json.tool_call_deltas[0].arguments_delta, r#"{"cmd":"ls"}"#);
    }

    #[test]
    fn test_parse_chunk_tool_use_start() {
        let f = AnthropicChatFormatter;
        let data = r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"tu_1","name":"get_weather","input":{}}}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.tool_call_deltas.len(), 1);
        assert_eq!(delta.tool_call_deltas[0].id, "tu_1");
        assert_eq!(delta.tool_call_deltas[0].name, "get_weather");
    }

    #[test]
    fn test_parse_chunk_input_json_delta() {
        let f = AnthropicChatFormatter;
        let data = r#"{"type":"input_json_delta","index":0,"delta":{"partial_json":"{\"city\":\"Paris\"}"}}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.tool_call_deltas[0].arguments_delta, "{\"city\":\"Paris\"}");
    }

    #[test]
    fn test_parse_chunk_message_delta() {
        let f = AnthropicChatFormatter;
        let data =
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null}}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.finish_reason, Some("end_turn".into()));
    }

    #[test]
    fn test_parse_chunk_message_stop() {
        let f = AnthropicChatFormatter;
        let data = r#"{"type":"message_stop"}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.finish_reason, Some("end_turn".into()));
    }

    #[test]
    fn test_parse_chunk_ping() {
        let f = AnthropicChatFormatter;
        let delta = f.parse_chunk(r#"{"type":"ping"}"#).unwrap();
        assert!(delta.content_delta.is_empty());
        assert!(delta.finish_reason.is_none());
    }

    #[test]
    fn test_parse_chunk_content_block_stop() {
        let f = AnthropicChatFormatter;
        let delta = f.parse_chunk(r#"{"type":"content_block_stop","index":0}"#).unwrap();
        assert!(delta.content_delta.is_empty());
    }

    #[test]
    fn test_parse_chunk_error() {
        let f = AnthropicChatFormatter;
        let data = r#"{"type":"error","error":{"message":"Invalid API key"}}"#;
        let result = f.parse_chunk(data);
        assert!(result.is_err());
        assert!(result.unwrap_err().contains("Invalid API key"));
    }

    #[test]
    fn test_parse_chunk_data_prefix() {
        let f = AnthropicChatFormatter;
        let data = r#"data: {"type":"message_stop"}"#;
        let delta = f.parse_chunk(data).unwrap();
        assert_eq!(delta.finish_reason, Some("end_turn".into()));
    }

    #[test]
    fn test_coalesces_consecutive_tool_results_and_deduplicates_system_and_caches() {
        let f = AnthropicChatFormatter;
        let msgs = vec![
            LlmMessage {
                role: "system".into(),
                text_content: "Sys prompt".into(),
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
                thinking_blocks: None,
            },
            user_msg("Run two tools"),
            LlmMessage {
                role: "assistant".into(),
                text_content: String::new(),
                tool_calls: Some(vec![
                    LlmToolCall { id: "t1".into(), name: "a".into(), arguments: "{}".into() },
                    LlmToolCall { id: "t2".into(), name: "b".into(), arguments: "{}".into() },
                ]),
                tool_call_id: None,
                thinking: None,
                thinking_blocks: None,
            },
            LlmMessage {
                role: "tool".into(),
                text_content: "res 1".into(),
                tool_calls: None,
                tool_call_id: Some("t1".into()),
                thinking: None,
                thinking_blocks: None,
            },
            LlmMessage {
                role: "tool".into(),
                text_content: "res 2".into(),
                tool_calls: None,
                tool_call_id: Some("t2".into()),
                thinking: None,
                thinking_blocks: None,
            },
        ];
        let tools = json!([{
            "type": "function",
            "function": { "name": "a", "description": "desc", "parameters": {"type": "object"} }
        }]);
        let opts = ChatRequestOptions {
            provider: "anthropic".into(),
            enable_prompt_cache: true,
            ..ChatRequestOptions::default()
        };
        let body = f.build_request_with_options(
            "claude-sonnet-4",
            Some("Sys prompt"),
            &msgs,
            Some(&tools),
            true,
            &opts,
        );
        // System prompt is cached as a single block and NOT duplicated.
        let sys_blocks = body["system"].as_array().expect("cached system array");
        assert_eq!(sys_blocks.len(), 1);
        assert_eq!(sys_blocks[0]["text"], "Sys prompt");
        assert_eq!(sys_blocks[0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        // Consecutive tool messages are merged into ONE user message with two tool_result blocks.
        let out_msgs = body["messages"].as_array().unwrap();
        assert_eq!(out_msgs.len(), 3);
        assert_eq!(out_msgs[2]["role"], "user");
        let tool_blocks = out_msgs[2]["content"].as_array().unwrap();
        assert_eq!(tool_blocks.len(), 2);
        assert_eq!(tool_blocks[0]["tool_use_id"], "t1");
        assert_eq!(tool_blocks[1]["tool_use_id"], "t2");
    }
}

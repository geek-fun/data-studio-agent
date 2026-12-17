use serde_json::{json, Value};

use crate::reasoning::apply_openai_reasoning;

use super::{
    ChatFormatter, ChatRequestOptions, LlmMessage, StreamDelta, StreamToolCallDelta, TokenUsage,
};

/// OpenAI Responses API (`/responses`) formatter supporting streaming text,
/// reasoning summary/text deltas, function tool calls, and non-streaming text
/// extraction for compaction and model probing.
#[derive(Default)]
pub struct OpenAIResponsesFormatter;

impl OpenAIResponsesFormatter {
    pub fn new() -> Self {
        Self
    }

    // Some compatible gateways omit status. Explicit failure or partial output must
    // take precedence over any text or function arguments already received.
    fn is_complete(payload: &Value) -> bool {
        let completed = |item: &Value| item.get("status").is_none_or(|s| s == "completed");
        completed(payload)
            && payload["error"].is_null()
            && payload["incomplete_details"].is_null()
            && payload["output"].as_array().is_none_or(|items| {
                items
                    .iter()
                    .filter(|item| {
                        matches!(item["type"].as_str(), Some("message" | "function_call"))
                    })
                    .all(completed)
            })
    }
}

impl ChatFormatter for OpenAIResponsesFormatter {
    fn chat_path(&self) -> &str {
        "/responses"
    }

    fn build_request(
        &self,
        model: &str,
        system_prompt: Option<&str>,
        messages: &[LlmMessage],
        tools: Option<&Value>,
        stream: bool,
    ) -> Value {
        let mut instructions_parts: Vec<String> = Vec::new();
        let top_sys = system_prompt.filter(|s| !s.is_empty());
        if let Some(sys) = top_sys {
            instructions_parts.push(sys.to_string());
        }

        let mut input_items: Vec<Value> = Vec::new();
        for (idx, msg) in messages.iter().enumerate() {
            match msg.role.as_str() {
                "system" => {
                    if !msg.text_content.is_empty()
                        && !(idx == 0 && top_sys == Some(msg.text_content.as_str()))
                    {
                        instructions_parts.push(msg.text_content.clone());
                    }
                },
                "user" => {
                    input_items.push(json!({
                        "type": "message",
                        "role": "user",
                        "content": msg.text_content,
                    }));
                },
                "assistant" => {
                    if let Some(ref blocks) = msg.thinking_blocks {
                        for block in blocks {
                            if block.block_type == "reasoning_encrypted" {
                                if let Some(ref encrypted) = block.data {
                                    input_items.push(json!({
                                        "type": "reasoning",
                                        "summary": [],
                                        "encrypted_content": encrypted,
                                    }));
                                }
                            }
                        }
                    }
                    if !msg.text_content.is_empty() {
                        input_items.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "content": msg.text_content,
                        }));
                    }
                    if let Some(ref calls) = msg.tool_calls {
                        for tc in calls {
                            input_items.push(json!({
                                "type": "function_call",
                                "call_id": tc.id,
                                "name": tc.name,
                                "arguments": tc.arguments,
                            }));
                        }
                    }
                },
                "tool" => {
                    input_items.push(json!({
                        "type": "function_call_output",
                        "call_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "output": msg.text_content,
                    }));
                },
                other => {
                    input_items.push(json!({
                        "type": "message",
                        "role": other,
                        "content": msg.text_content,
                    }));
                },
            }
        }

        let mut body = json!({
            "model": model,
            "input": input_items,
            "stream": stream,
        });

        let instructions = instructions_parts.join("\n");
        if !instructions.is_empty() {
            body["instructions"] = Value::String(instructions);
        }

        if let Some(t) = tools {
            if let Some(arr) = t.as_array() {
                let formatted: Vec<Value> = arr
                    .iter()
                    .filter_map(|tool| {
                        let f = tool.get("function")?;
                        Some(json!({
                            "type": "function",
                            "name": f.get("name")?.as_str()?,
                            "description": f.get("description").and_then(Value::as_str).unwrap_or(""),
                            "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                        }))
                    })
                    .collect();
                if !formatted.is_empty() {
                    body["tools"] = Value::Array(formatted);
                }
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
                    obj.insert("max_output_tokens".to_string(), json!(tokens));
                }
            }
            if options.enable_prompt_cache {
                if let Some(ref key) = options.prompt_cache_key {
                    obj.insert("prompt_cache_key".to_string(), Value::String(key.clone()));
                }
            }
            apply_openai_reasoning(
                obj,
                &options.provider,
                model,
                options.reasoning_effort,
                true,
                options.supports_reasoning_override,
            );
            if obj.contains_key("reasoning") {
                // Request encrypted reasoning items so multi-turn tool calls retain context.
                obj.insert("include".to_string(), json!(["reasoning.encrypted_content"]));
            }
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
        let raw = data.strip_prefix("data: ").unwrap_or(data);
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("JSON parse error: {}", e))?;
        let event_type = v.get("type").and_then(Value::as_str).unwrap_or("");

        match event_type {
            "response.output_text.delta" => {
                let text = v.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                Ok(StreamDelta { content_delta: text, ..StreamDelta::default() })
            },
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                let thinking = v.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                Ok(StreamDelta { thinking_delta: thinking, ..StreamDelta::default() })
            },
            "response.output_item.added" => {
                let Some(item) = v.get("item") else {
                    return Ok(StreamDelta::default());
                };
                if item.get("type").and_then(Value::as_str) == Some("function_call") {
                    let index = v.get("output_index").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("").to_string();
                    let args =
                        item.get("arguments").and_then(Value::as_str).unwrap_or("").to_string();
                    Ok(StreamDelta {
                        tool_call_deltas: vec![StreamToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta: args,
                        }],
                        ..StreamDelta::default()
                    })
                } else {
                    Ok(StreamDelta::default())
                }
            },
            "response.function_call_arguments.delta" => {
                let index = v.get("output_index").and_then(Value::as_u64).unwrap_or(0) as usize;
                let partial = v.get("delta").and_then(Value::as_str).unwrap_or("").to_string();
                Ok(StreamDelta {
                    tool_call_deltas: vec![StreamToolCallDelta {
                        index,
                        id: String::new(),
                        name: String::new(),
                        arguments_delta: partial,
                    }],
                    ..StreamDelta::default()
                })
            },
            "response.output_item.done" => {
                let encrypted = v
                    .get("item")
                    .filter(|item| item.get("type").and_then(Value::as_str) == Some("reasoning"))
                    .and_then(|item| item.get("encrypted_content"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Ok(StreamDelta { encrypted_reasoning_data: encrypted, ..StreamDelta::default() })
            },
            "response.completed" if !Self::is_complete(&v["response"]) => {
                Err("OpenAI Responses error: response did not complete".into())
            },
            "response.completed" | "response.incomplete" => {
                let usage = v.get("response").and_then(|r| r.get("usage")).map(|u| {
                    let input_tokens = u.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let output_tokens = u.get("output_tokens").and_then(Value::as_u64).unwrap_or(0);
                    let cached_tokens = u
                        .get("input_tokens_details")
                        .and_then(|d| d.get("cached_tokens"))
                        .and_then(Value::as_u64);
                    let reasoning_tokens = u
                        .get("output_tokens_details")
                        .and_then(|d| d.get("reasoning_tokens"))
                        .and_then(Value::as_u64);
                    TokenUsage { input_tokens, output_tokens, cached_tokens, reasoning_tokens }
                });
                let finish_reason = if event_type == "response.incomplete" {
                    Some("length".into())
                } else {
                    Some("stop".into())
                };
                Ok(StreamDelta { finish_reason, usage, ..StreamDelta::default() })
            },
            "response.failed" | "response.cancelled" | "error" => {
                let msg = v
                    .get("response")
                    .and_then(|r| r.get("error"))
                    .or_else(|| v.get("error"))
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .or_else(|| v["message"].as_str())
                    .unwrap_or("Unknown Responses API error");
                Err(format!("OpenAI Responses error: {}", msg))
            },
            _ => Ok(StreamDelta::default()),
        }
    }

    fn extract_non_streaming_text(&self, payload: &Value) -> String {
        if !Self::is_complete(payload) {
            return String::new();
        }
        if let Some(direct) = payload.get("output_text").and_then(Value::as_str) {
            if !direct.trim().is_empty() {
                return direct.to_string();
            }
        }
        payload
            .get("output")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|item| item.get("content").and_then(Value::as_array))
            .flatten()
            .filter(|part| {
                matches!(part.get("type").and_then(Value::as_str), Some("output_text" | "text"))
            })
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{chat_formatter::LlmToolCall, reasoning::ReasoningEffort};

    #[test]
    fn only_complete_output_can_replace_history() {
        let formatter = OpenAIResponsesFormatter;
        for status in ["incomplete", "failed", "cancelled", "queued", "in_progress"] {
            let payload = json!({"status":status, "output_text":"Partial"});
            assert!(formatter.extract_non_streaming_text(&payload).is_empty());
            let event = json!({"type":"response.completed", "response":payload});
            assert!(formatter.parse_chunk(&event.to_string()).is_err());
        }
        for payload in [
            json!({"incomplete_details":{"reason":"max_output_tokens"},"output_text":"Partial"}),
            json!({"output":[{"type":"message","status":"incomplete"}],"output_text":"Partial"}),
            json!({"error":{"message":"Failed"},"output_text":"Partial"}),
        ] {
            assert!(formatter.extract_non_streaming_text(&payload).is_empty());
        }
        let complete = json!({"status":"completed", "output_text":"Summary"});
        assert_eq!(formatter.extract_non_streaming_text(&complete), "Summary");
    }

    #[test]
    fn builds_responses_request_with_reasoning_and_tools() {
        let f = OpenAIResponsesFormatter::new();
        let msgs = vec![
            LlmMessage {
                role: "user".into(),
                text_content: "Check disk space".into(),
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
                thinking_blocks: None,
            },
            LlmMessage {
                role: "assistant".into(),
                text_content: "".into(),
                tool_calls: Some(vec![LlmToolCall {
                    id: "call_1".into(),
                    name: "read_terminal".into(),
                    arguments: r#"{"lines":40}"#.into(),
                }]),
                tool_call_id: None,
                thinking: None,
                thinking_blocks: None,
            },
            LlmMessage {
                role: "tool".into(),
                text_content: "50% used".into(),
                tool_calls: None,
                tool_call_id: Some("call_1".into()),
                thinking: None,
                thinking_blocks: None,
            },
        ];
        let tools = json!([{
            "type": "function",
            "function": { "name": "read_terminal", "description": "Read", "parameters": { "type": "object" } }
        }]);
        let opts = ChatRequestOptions {
            provider: "openai".into(),
            max_output_tokens: Some(2048),
            reasoning_effort: ReasoningEffort::Max,
            supports_reasoning_override: None,
            ..ChatRequestOptions::default()
        };
        let body = f.build_request_with_options(
            "gpt-5.4",
            Some("Be concise"),
            &msgs,
            Some(&tools),
            true,
            &opts,
        );
        assert_eq!(body["instructions"], "Be concise");
        assert_eq!(body["max_output_tokens"], 2048);
        assert_eq!(body["reasoning"]["effort"], "xhigh");
        assert_eq!(body["input"][1]["type"], "function_call");
        assert_eq!(body["input"][2]["type"], "function_call_output");
        assert_eq!(body["tools"][0]["name"], "read_terminal");
    }

    #[test]
    fn parses_responses_sse_events() {
        let f = OpenAIResponsesFormatter::new();
        let text =
            f.parse_chunk(r#"{"type":"response.output_text.delta","delta":"Hello"}"#).unwrap();
        assert_eq!(text.content_delta, "Hello");

        let thought = f
            .parse_chunk(
                r#"{"type":"response.reasoning_summary_text.delta","delta":"Thinking..."}"#,
            )
            .unwrap();
        assert_eq!(thought.thinking_delta, "Thinking...");

        let added = f
            .parse_chunk(r#"{"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"fc_1","name":"run_cmd","arguments":""}}"#)
            .unwrap();
        assert_eq!(added.tool_call_deltas[0].id, "fc_1");
        assert_eq!(added.tool_call_deltas[0].name, "run_cmd");

        let args = f
            .parse_chunk(r#"{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"a\":1}"}"#)
            .unwrap();
        assert_eq!(args.tool_call_deltas[0].arguments_delta, r#"{"a":1}"#);
    }

    #[test]
    fn extracts_non_streaming_text_from_output_array() {
        let f = OpenAIResponsesFormatter::new();
        let payload = json!({
            "output": [
                {"type": "reasoning", "summary": []},
                {"type": "message", "content": [{"type": "output_text", "text": "Summary line"}]}
            ]
        });
        assert_eq!(f.extract_non_streaming_text(&payload), "Summary line");
    }

    #[test]
    fn replays_encrypted_reasoning_and_parses_completed_usage() {
        use crate::chat_formatter::ThinkingBlock;
        let f = OpenAIResponsesFormatter::new();
        let msgs = vec![
            LlmMessage {
                role: "system".into(),
                text_content: "Be brief".into(),
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
                thinking_blocks: None,
            },
            LlmMessage {
                role: "assistant".into(),
                text_content: "Done".into(),
                tool_calls: None,
                tool_call_id: None,
                thinking: None,
                thinking_blocks: Some(vec![ThinkingBlock {
                    block_type: "reasoning_encrypted".into(),
                    thinking: None,
                    signature: None,
                    data: Some("enc_blob_123".into()),
                }]),
            },
        ];
        let opts = ChatRequestOptions {
            provider: "openai".into(),
            reasoning_effort: ReasoningEffort::High,
            enable_prompt_cache: true,
            prompt_cache_key: Some("sess-42".into()),
            ..ChatRequestOptions::default()
        };
        let body =
            f.build_request_with_options("gpt-5.4", Some("Be brief"), &msgs, None, true, &opts);
        assert_eq!(body["instructions"], "Be brief");
        assert_eq!(body["prompt_cache_key"], "sess-42");
        assert_eq!(body["reasoning"]["summary"], "auto");
        assert!(
            body["input"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| item["type"] == "reasoning"
                    && item["encrypted_content"] == "enc_blob_123")
        );

        let done_item = f
            .parse_chunk(
                r#"{"type":"response.output_item.done","item":{"type":"reasoning","encrypted_content":"enc_xyz"}}"#,
            )
            .unwrap();
        assert_eq!(done_item.encrypted_reasoning_data.as_deref(), Some("enc_xyz"));

        let completed = f
            .parse_chunk(
                r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":500,"output_tokens":90,"input_tokens_details":{"cached_tokens":200},"output_tokens_details":{"reasoning_tokens":30}}}}"#,
            )
            .unwrap();
        let usage = completed.usage.expect("completed usage");
        assert_eq!(usage.input_tokens, 500);
        assert_eq!(usage.output_tokens, 90);
        assert_eq!(usage.cached_tokens, Some(200));
        assert_eq!(usage.reasoning_tokens, Some(30));
    }
}

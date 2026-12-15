use std::sync::OnceLock;

use serde_json::Value;
use tiktoken_rs::{cl100k_base, o200k_base, CoreBPE};

use crate::model_registry::{ModelSpec, TokenizerFamily};

const PER_MESSAGE_OVERHEAD: usize = 4;
const PER_REPLY_OVERHEAD: usize = 3;

static O200K_BPE: OnceLock<Option<CoreBPE>> = OnceLock::new();
static CL100K_BPE: OnceLock<Option<CoreBPE>> = OnceLock::new();

fn bpe_for(family: TokenizerFamily) -> Option<&'static CoreBPE> {
    match family {
        TokenizerFamily::OpenAiO200k => O200K_BPE.get_or_init(|| o200k_base().ok()).as_ref(),
        TokenizerFamily::OpenAiCl100k => CL100K_BPE.get_or_init(|| cl100k_base().ok()).as_ref(),
        _ => None,
    }
}

fn is_cjk_or_wide(c: char) -> bool {
    matches!(
        c as u32,
        0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFE30..=0xFE4F | 0xFF00..=0xFFEF | 0x20000..=0x2FA1F
    )
}

fn char_heuristic(text: &str, family: TokenizerFamily) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_like = 0usize;
    let mut cjk_wide = 0usize;
    for ch in text.chars() {
        if is_cjk_or_wide(ch) {
            cjk_wide += 1;
        } else {
            ascii_like += 1;
        }
    }
    let ascii_divisor: f64 = match family {
        TokenizerFamily::Anthropic => 3.5,
        TokenizerFamily::DeepSeek => 3.2,
        _ => 3.3,
    };
    let ascii_tokens = (ascii_like as f64) / ascii_divisor;
    // CJK characters average ~1.4–1.6 tokens per character in BPE tokenizers.
    let cjk_tokens = (cjk_wide as f64) * 1.5;
    (ascii_tokens + cjk_tokens).ceil() as usize
}

fn count_text(text: &str, family: TokenizerFamily) -> usize {
    if text.is_empty() {
        return 0;
    }
    if let Some(bpe) = bpe_for(family) {
        return bpe.encode_with_special_tokens(text).len();
    }
    char_heuristic(text, family)
}

pub fn count_chat_messages(messages: &[Value], spec: &ModelSpec) -> usize {
    let family = spec.tokenizer;
    let body_total: usize = messages.iter().map(|m| count_single_message(m, family)).sum();
    body_total + PER_REPLY_OVERHEAD
}

fn count_single_message(message: &Value, family: TokenizerFamily) -> usize {
    let role = message.get("role").and_then(|v| v.as_str()).unwrap_or("");
    let mut total = PER_MESSAGE_OVERHEAD + count_text(role, family);

    if let Some(content) = message.get("content") {
        total += count_value_text(content, family);
    }
    if let Some(reasoning) = message.get("reasoning_content").and_then(|v| v.as_str()) {
        total += count_text(reasoning, family);
    }
    if let Some(thinking_blocks) = message.get("thinking_blocks") {
        total += count_value_text(thinking_blocks, family);
    }
    if let Some(name) = message.get("name").and_then(|v| v.as_str()) {
        total += count_text(name, family);
    }
    if let Some(tcid) = message.get("tool_call_id").and_then(|v| v.as_str()) {
        total += count_text(tcid, family);
    }
    if let Some(tool_calls) = message.get("tool_calls").and_then(|v| v.as_array()) {
        for tc in tool_calls {
            if let Some(func) = tc.get("function") {
                if let Some(name) = func.get("name").and_then(|v| v.as_str()) {
                    total += count_text(name, family);
                }
                if let Some(args) = func.get("arguments").and_then(|v| v.as_str()) {
                    total += count_text(args, family);
                }
            }
        }
    }
    total
}

fn count_value_text(value: &Value, family: TokenizerFamily) -> usize {
    match value {
        Value::String(s) => count_text(s, family),
        Value::Null => 0,
        Value::Array(items) => items.iter().map(|v| count_value_text(v, family)).sum(),
        Value::Object(_) => count_text(&value.to_string(), family),
        other => count_text(&other.to_string(), family),
    }
}

pub fn estimate_stored_message(role: &str, content: &str, spec: &ModelSpec) -> usize {
    let family = spec.tokenizer;
    PER_MESSAGE_OVERHEAD + count_text(role, family) + count_text(content, family)
}

pub fn count_tools_tokens(tools: &Value, spec: &ModelSpec) -> usize {
    if !tools.is_array() {
        return 0;
    }
    let family = spec.tokenizer;
    count_text(&tools.to_string(), family)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cjk_heuristic_does_not_undercount_chinese_text() {
        let zh = "请检查这台生产服务器的磁盘空间、内存占用和失败的系统服务。";
        let tokens = char_heuristic(zh, TokenizerFamily::Anthropic);
        assert!(tokens >= zh.chars().count(), "expected >= 1 token/CJK char, got {tokens}");
    }

    #[test]
    fn bpe_singleton_pointer_is_reused() {
        let a = bpe_for(TokenizerFamily::OpenAiO200k).expect("o200k") as *const CoreBPE;
        let b = bpe_for(TokenizerFamily::OpenAiO200k).expect("o200k") as *const CoreBPE;
        assert_eq!(a, b);
    }

    #[test]
    fn count_single_message_includes_reasoning_content() {
        let base = json!({"role": "assistant", "content": "ok"});
        let with_reasoning = json!({
            "role": "assistant",
            "content": "ok",
            "reasoning_content": "Let me carefully analyze the host logs and metrics."
        });
        assert!(
            count_single_message(&with_reasoning, TokenizerFamily::DeepSeek)
                > count_single_message(&base, TokenizerFamily::DeepSeek)
        );
    }
}

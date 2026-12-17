use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::{
    capabilities::types::RiskLevel, chat_formatter::TokenUsage, harness::ErrorCategory,
    tool_executor::ToolEnvelope, traits::EventEmitter,
};

/// Strongly-typed runtime events emitted by `loop_runner` and `compact`.
///
/// Each variant maps 1:1 to a canonical string event name and JSON payload so
/// existing untyped `EventEmitter` listeners remain 100% wire-compatible while
/// newer hosts can match on typed variants directly.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum AgentEvent {
    ContextUsage {
        session_id: String,
        used_tokens: usize,
        capacity: usize,
        context_window: usize,
        output_reserve: usize,
        trigger_at: usize,
        should_compact: bool,
        model: String,
    },
    Iteration {
        session_id: String,
        iter_count: usize,
        max_iterations: usize,
    },
    Compacting {
        session_id: String,
        phase: String,
    },
    SummaryInjected {
        session_id: String,
        trigger: String,
        pre_tokens: usize,
        post_tokens: usize,
        removed_count: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        fallback_keep_pairs: Option<usize>,
    },
    Warning {
        session_id: String,
        warning: String,
    },
    WaitingLlm {
        session_id: String,
        iter_count: usize,
    },
    Delta {
        session_id: String,
        content: String,
    },
    ThinkingDelta {
        session_id: String,
        content: String,
    },
    StepDone {
        session_id: String,
        message_id: String,
    },
    ToolCall {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
        confirmation_required: Option<bool>,
        risk_level: Option<RiskLevel>,
    },
    ToolRetry {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        attempt: usize,
        max_attempts: usize,
        delay_secs: u64,
    },
    ToolResult {
        session_id: String,
        tool_call_id: String,
        envelope: ToolEnvelope,
        error: bool,
        denied: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        arguments: Option<Value>,
    },
    ToolStorageError {
        session_id: String,
        tool_call_id: String,
        tool_name: String,
        error: String,
    },
    Usage {
        session_id: String,
        usage: TokenUsage,
    },
    OutputTruncated {
        session_id: String,
        finish_reason: String,
    },
    Stopped {
        session_id: String,
        reason: String,
        message: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        category: Option<ErrorCategory>,
    },
    Error {
        session_id: String,
        error: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        category: Option<ErrorCategory>,
    },
    Done {
        session_id: String,
    },
}

impl AgentEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::ContextUsage { .. } => "agent-context-usage",
            Self::Iteration { .. } => "agent-loop-iteration",
            Self::Compacting { .. } => "agent-loop-compacting",
            Self::SummaryInjected { .. } => "agent-loop-summary-injected",
            Self::Warning { .. } => "agent-loop-warning",
            Self::WaitingLlm { .. } => "agent-loop-waiting-llm",
            Self::Delta { .. } => "agent-loop-delta",
            Self::ThinkingDelta { .. } => "agent-loop-thinking-delta",
            Self::StepDone { .. } => "agent-loop-step-done",
            Self::ToolCall { .. } => "agent-loop-tool-call",
            Self::ToolRetry { .. } => "agent-loop-tool-retry",
            Self::ToolResult { .. } => "agent-loop-tool-result",
            Self::ToolStorageError { .. } => "agent-loop-tool-storage-error",
            Self::Usage { .. } => "agent-loop-usage",
            Self::OutputTruncated { .. } => "agent-loop-output-truncated",
            Self::Stopped { .. } => "agent-loop-stopped",
            Self::Error { .. } => "agent-loop-error",
            Self::Done { .. } => "agent-loop-done",
        }
    }

    pub fn to_payload(&self) -> Value {
        let mut value = serde_json::to_value(self).unwrap_or_else(|_| json!({}));
        if let Some(obj) = value.as_object_mut() {
            obj.remove("event");
        }
        value
    }

    pub fn emit_to<E: EventEmitter + ?Sized>(&self, emitter: &E) {
        emitter.emit(self.event_name(), self.to_payload());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_payload_strips_tag_and_preserves_wire_names() {
        let ev = AgentEvent::Error {
            session_id: "s1".into(),
            error: "Unauthorized".into(),
            category: Some(ErrorCategory::Auth),
        };
        assert_eq!(ev.event_name(), "agent-loop-error");
        let payload = ev.to_payload();
        assert!(payload.get("event").is_none());
        assert_eq!(payload["session_id"], "s1");
        assert_eq!(payload["category"], "auth");
    }
}

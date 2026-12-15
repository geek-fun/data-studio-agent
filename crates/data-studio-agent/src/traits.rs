use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;

use crate::tool_executor::ToolExecutor;

// ---------------------------------------------------------------------------
// Session, hydration & audit data models
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    pub status: String,
    pub scope_id: Option<String>,
    pub permissions_mode: String,
    pub model_id: Option<String>,
    pub pinned_at: Option<i64>,
    pub archived_at: Option<i64>,
    pub title_customized: bool,
    pub created_at: i64,
    pub updated_at: i64,
    pub message_count: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HydratedToolCall {
    pub id: String,
    pub message_id: String,
    pub tool_name: String,
    pub arguments: String,
    pub status: String,
    pub full_result: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HydratedMessage {
    pub id: String,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
    pub tool_calls: Vec<HydratedToolCall>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogEntry {
    pub id: String,
    pub timestamp_ms: i64,
    pub actor_kind: String,
    pub actor_name: String,
    pub target_id: Option<String>,
    pub target_label: Option<String>,
    pub session_id: Option<String>,
    pub tool_name: String,
    pub command_or_summary: String,
    pub risk_level: String,
    pub decision: String,
    pub exit_status: Option<i64>,
    pub duration_ms: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AuditLogFilter {
    pub actor_kind: Option<String>,
    pub target_id: Option<String>,
    pub risk_level: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfirmationRule {
    pub id: String,
    pub session_id: String,
    pub tool_name: String,
    pub action: String,
    pub created_at: i64,
}

// ---------------------------------------------------------------------------
// SessionStore — application-provided persistence layer
// ---------------------------------------------------------------------------

/// Application-provided trait for all session/message/tool persistence.
/// Each app implements this with its own SQLite (or other) backend.
#[async_trait]
pub trait SessionStore: Send + Sync {
    /// Load messages visible in the current compaction window for the session.
    /// Returns (id, role, content) tuples ordered by created_at ASC.
    async fn load_active_history(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, String, String)>, String>;

    /// Write a message to the session's message log.
    async fn write_message(
        &self,
        id: &str,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<(), String>;

    /// Update the session's status (e.g. "running", "idle").
    async fn update_session_status(&self, session_id: &str, status: &str) -> Result<(), String>;

    /// Insert a tool call record.
    async fn insert_tool_call(
        &self,
        id: &str,
        message_id: &str,
        session_id: &str,
        tool_name: &str,
        arguments: &str,
        status: &str,
    ) -> Result<(), String>;

    /// Update a tool call's status.
    async fn update_tool_call_status(&self, id: &str, status: &str) -> Result<(), String>;

    /// Insert tool execution result; returns the result row id.
    async fn insert_tool_result(
        &self,
        tool_call_id: &str,
        full_result: &str,
    ) -> Result<String, String>;

    /// Load messages from the last compaction boundary for compaction evaluation.
    async fn load_messages_for_compact(
        &self,
        session_id: &str,
    ) -> Result<Vec<StoredMessage>, String>;

    /// Load ALL messages for the session (ignoring compaction boundaries).
    async fn load_all_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, String>;

    /// Get the per-session compaction lock. Only one compaction runs per session at a time.
    fn compact_lock(&self, session_id: &str) -> Arc<AsyncMutex<()>>;

    // -- Defaulted enterprise persistence extensions (opt-in / implemented on SqliteSessionStore) --

    /// Retrieve the full stored tool result for a completed tool call.
    async fn get_tool_full_result(&self, _tool_call_id: &str) -> Result<String, String> {
        Err("get_tool_full_result is not implemented for this SessionStore".to_string())
    }

    /// Load full hydrated messages (including linked tool calls and stored results).
    async fn load_hydrated_messages(
        &self,
        _session_id: &str,
    ) -> Result<Vec<HydratedMessage>, String> {
        Err("load_hydrated_messages is not implemented for this SessionStore".to_string())
    }

    /// Delete `message_id` and all subsequent messages in `session_id` (for Edit/Regenerate).
    async fn rewind_from_message(
        &self,
        _session_id: &str,
        _message_id: &str,
    ) -> Result<usize, String> {
        Err("rewind_from_message is not implemented for this SessionStore".to_string())
    }

    /// Append an immutable audit record (survives session deletion/clearing).
    async fn record_audit_entry(&self, _entry: AuditLogEntry) -> Result<(), String> {
        Ok(())
    }

    /// Query immutable audit log records.
    async fn list_audit_entries(
        &self,
        _filter: AuditLogFilter,
    ) -> Result<Vec<AuditLogEntry>, String> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------------------
// EventEmitter — application-provided event/streaming notification layer
// ---------------------------------------------------------------------------

/// Application-provided trait for emitting structured events during
/// agent loop execution (streaming deltas, status changes, errors).
pub trait EventEmitter: Send + Sync {
    fn emit(&self, event: &str, payload: Value);
}

// ---------------------------------------------------------------------------
// Structured message used by compaction and the projection layer.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct StoredMessage {
    pub id: String,
    pub role: String,
    pub content: String,
}

// ---------------------------------------------------------------------------
// AgentContext — the full context needed to run the agent loop.
// Bundles all the trait dependencies into a single struct for convenience.
// ---------------------------------------------------------------------------

pub type ConfirmMap = Arc<std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<bool>>>>;
pub type CancelMap = Arc<std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<()>>>>;

/// Bundled context for running the agent loop.
pub struct AgentContext<S: SessionStore, E: EventEmitter> {
    pub store: Arc<S>,
    pub emitter: Arc<E>,
    pub tool_executor: Arc<dyn ToolExecutor>,
    pub confirm_map: ConfirmMap,
}

use std::{collections::HashMap, sync::Arc};

use async_trait::async_trait;
use rusqlite::OptionalExtension;
use tokio::sync::Mutex as AsyncMutex;

use crate::{
    storage::db::AgentDb,
    traits::{
        AuditLogEntry, AuditLogFilter, ConfirmationRule, HydratedMessage, HydratedToolCall,
        SessionStore, SessionSummary, StoredMessage,
    },
};

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// SQLite-backed implementation of SessionStore.
pub struct SqliteSessionStore {
    db: AgentDb,
}

impl SqliteSessionStore {
    pub fn new(db: AgentDb) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &AgentDb {
        &self.db
    }

    /// Create or ensure a session exists with optional `scope_id`, `permissions_mode`, and `model_id`.
    pub async fn create_session(
        &self,
        id: &str,
        title: &str,
        scope_id: Option<&str>,
        permissions_mode: &str,
        model_id: Option<&str>,
    ) -> Result<SessionSummary, String> {
        let db = self.db.clone();
        let id = id.to_string();
        let title = title.to_string();
        let scope_id = scope_id.map(str::to_owned);
        let permissions_mode = permissions_mode.to_string();
        let model_id = model_id.map(str::to_owned);
        tokio::task::spawn_blocking(move || -> Result<SessionSummary, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let now = now_ms();
            conn.execute(
                "INSERT OR IGNORE INTO agent_sessions (
                    id, title, status, scope_id, permissions_mode, model_id,
                    title_customized, created_at, updated_at
                 ) VALUES (?1, ?2, 'idle', ?3, ?4, ?5, 0, ?6, ?6)",
                rusqlite::params![id, title, scope_id, permissions_mode, model_id, now],
            )
            .map_err(|e| format!("Failed to create session: {e}"))?;
            read_session_summary(&conn, &id)?
                .ok_or_else(|| format!("Session '{id}' not found after create"))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    /// List sessions optionally filtered by `scope_id` and archive state.
    pub async fn list_sessions(
        &self,
        scope_id: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<SessionSummary>, String> {
        let db = self.db.clone();
        let scope_id = scope_id.map(str::to_owned);
        tokio::task::spawn_blocking(move || -> Result<Vec<SessionSummary>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut sql = String::from(
                "SELECT s.id, s.title, s.status, s.scope_id, s.permissions_mode, s.model_id, \
                        s.pinned_at, s.archived_at, s.title_customized, s.created_at, s.updated_at, \
                        (SELECT COUNT(*) FROM agent_messages m WHERE m.session_id = s.id) \
                 FROM agent_sessions s WHERE 1=1",
            );
            let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(scope) = scope_id {
                sql.push_str(" AND s.scope_id = ?");
                params_vec.push(rusqlite::types::Value::Text(scope));
            }
            if !include_archived {
                sql.push_str(" AND s.archived_at IS NULL");
            }
            sql.push_str(
                " ORDER BY (s.pinned_at IS NOT NULL) DESC, s.pinned_at DESC, s.updated_at DESC",
            );
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(params_vec), map_session_summary)
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn get_session(&self, session_id: &str) -> Result<Option<SessionSummary>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<SessionSummary>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            read_session_summary(&conn, &sid)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn rename_session(
        &self,
        session_id: &str,
        title: &str,
        customized: bool,
    ) -> Result<Option<SessionSummary>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let title = title.trim().to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<SessionSummary>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if customized {
                conn.execute(
                    "UPDATE agent_sessions SET title = ?1, title_customized = 1 WHERE id = ?2",
                    rusqlite::params![title, sid],
                )
                .map_err(|e| e.to_string())?;
            } else {
                conn.execute(
                    "UPDATE agent_sessions SET title = ?1 \
                     WHERE id = ?2 AND title_customized = 0",
                    rusqlite::params![title, sid],
                )
                .map_err(|e| e.to_string())?;
            }
            read_session_summary(&conn, &sid)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn update_session_permissions_mode(
        &self,
        session_id: &str,
        permissions_mode: &str,
    ) -> Result<Option<SessionSummary>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let mode = permissions_mode.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<SessionSummary>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE agent_sessions SET permissions_mode = ?1 WHERE id = ?2",
                rusqlite::params![mode, sid],
            )
            .map_err(|e| e.to_string())?;
            read_session_summary(&conn, &sid)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn set_session_pinned(
        &self,
        session_id: &str,
        pinned: bool,
    ) -> Result<Option<SessionSummary>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<SessionSummary>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let ts = pinned.then(now_ms);
            conn.execute(
                "UPDATE agent_sessions SET pinned_at = ?1 WHERE id = ?2",
                rusqlite::params![ts, sid],
            )
            .map_err(|e| e.to_string())?;
            read_session_summary(&conn, &sid)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn set_session_archived(
        &self,
        session_id: &str,
        archived: bool,
    ) -> Result<Option<SessionSummary>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<SessionSummary>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            if archived {
                conn.execute(
                    "UPDATE agent_sessions SET archived_at = COALESCE(archived_at, ?1), pinned_at = NULL WHERE id = ?2",
                    rusqlite::params![now_ms(), sid],
                )
                .map_err(|e| e.to_string())?;
            } else {
                conn.execute(
                    "UPDATE agent_sessions SET archived_at = NULL WHERE id = ?1",
                    rusqlite::params![sid],
                )
                .map_err(|e| e.to_string())?;
            }
            read_session_summary(&conn, &sid)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<(), String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute("DELETE FROM agent_sessions WHERE id = ?1", rusqlite::params![sid])
                .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn set_confirmation_rule(
        &self,
        session_id: &str,
        tool_name: &str,
        action: &str,
    ) -> Result<ConfirmationRule, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let tool_name = tool_name.to_string();
        let action = action.to_string();
        tokio::task::spawn_blocking(move || -> Result<ConfirmationRule, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let id = new_id();
            let now = now_ms();
            conn.execute(
                "INSERT INTO confirmation_rules (id, session_id, tool_name, action, created_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5) \
                 ON CONFLICT(session_id, tool_name) DO UPDATE SET action = excluded.action",
                rusqlite::params![id, sid, tool_name, action, now],
            )
            .map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT id, session_id, tool_name, action, created_at \
                 FROM confirmation_rules WHERE session_id = ?1 AND tool_name = ?2",
                rusqlite::params![sid, tool_name],
                |row| {
                    Ok(ConfirmationRule {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        tool_name: row.get(2)?,
                        action: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                },
            )
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn get_confirmation_rule(
        &self,
        session_id: &str,
        tool_name: &str,
    ) -> Result<Option<ConfirmationRule>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let tool_name = tool_name.to_string();
        tokio::task::spawn_blocking(move || -> Result<Option<ConfirmationRule>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT id, session_id, tool_name, action, created_at \
                 FROM confirmation_rules WHERE session_id = ?1 AND tool_name = ?2",
                rusqlite::params![sid, tool_name],
                |row| {
                    Ok(ConfirmationRule {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        tool_name: row.get(2)?,
                        action: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                },
            )
            .optional()
            .map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn list_confirmation_rules(
        &self,
        session_id: &str,
    ) -> Result<Vec<ConfirmationRule>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<ConfirmationRule>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, session_id, tool_name, action, created_at \
                     FROM confirmation_rules WHERE session_id = ?1 ORDER BY created_at ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![sid], |row| {
                    Ok(ConfirmationRule {
                        id: row.get(0)?,
                        session_id: row.get(1)?,
                        tool_name: row.get(2)?,
                        action: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    pub async fn delete_confirmation_rule(
        &self,
        session_id: &str,
        tool_name: &str,
    ) -> Result<(), String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let tool_name = tool_name.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "DELETE FROM confirmation_rules WHERE session_id = ?1 AND tool_name = ?2",
                rusqlite::params![sid, tool_name],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

fn map_session_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    let customized: i64 = row.get(8)?;
    let count: i64 = row.get(11)?;
    Ok(SessionSummary {
        id: row.get(0)?,
        title: row.get(1)?,
        status: row.get(2)?,
        scope_id: row.get(3)?,
        permissions_mode: row.get(4)?,
        model_id: row.get(5)?,
        pinned_at: row.get(6)?,
        archived_at: row.get(7)?,
        title_customized: customized != 0,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        message_count: count.max(0) as usize,
    })
}

fn read_session_summary(
    conn: &rusqlite::Connection,
    session_id: &str,
) -> Result<Option<SessionSummary>, String> {
    conn.query_row(
        "SELECT s.id, s.title, s.status, s.scope_id, s.permissions_mode, s.model_id, \
                s.pinned_at, s.archived_at, s.title_customized, s.created_at, s.updated_at, \
                (SELECT COUNT(*) FROM agent_messages m WHERE m.session_id = s.id) \
         FROM agent_sessions s WHERE s.id = ?1",
        rusqlite::params![session_id],
        map_session_summary,
    )
    .optional()
    .map_err(|e| e.to_string())
}

#[async_trait]
impl SessionStore for SqliteSessionStore {
    async fn load_active_history(
        &self,
        session_id: &str,
    ) -> Result<Vec<(String, String, String)>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<(String, String, String)>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, role, content FROM agent_messages \
                     WHERE session_id = ?1 \
                     ORDER BY rowid ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![sid], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
            Ok(out)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn write_message(
        &self,
        id: &str,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<(), String> {
        let db = self.db.clone();
        let id = id.to_string();
        let sid = session_id.to_string();
        let role = role.to_string();
        let content = content.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO agent_messages (id, session_id, role, content, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![id, sid, role, content, now_ms()],
            )
            .map_err(|e| format!("Failed to insert message: {}", e))?;
            conn.execute(
                "UPDATE agent_sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![now_ms(), sid],
            )
            .map_err(|e| format!("Failed to update session: {}", e))?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn update_session_status(&self, session_id: &str, status: &str) -> Result<(), String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let status = status.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE agent_sessions SET status = ?1, updated_at = ?2 WHERE id = ?3",
                rusqlite::params![status, now_ms(), sid],
            )
            .map_err(|e| format!("Failed to update session status: {}", e))?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn insert_tool_call(
        &self,
        id: &str,
        message_id: &str,
        session_id: &str,
        tool_name: &str,
        arguments: &str,
        status: &str,
    ) -> Result<(), String> {
        let db = self.db.clone();
        let id = id.to_string();
        let mid = message_id.to_string();
        let sid = session_id.to_string();
        let name = tool_name.to_string();
        let args = arguments.to_string();
        let st = status.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO agent_tool_calls (id, message_id, session_id, tool_name, arguments, status, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![id, mid, sid, name, args, st, now_ms()],
            )
            .map_err(|e| format!("Failed to insert tool_call: {}", e))?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn update_tool_call_status(&self, id: &str, status: &str) -> Result<(), String> {
        let db = self.db.clone();
        let id = id.to_string();
        let status = status.to_string();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "UPDATE agent_tool_calls SET status = ?1 WHERE id = ?2",
                rusqlite::params![status, id],
            )
            .map_err(|e| e.to_string())?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn insert_tool_result(
        &self,
        tool_call_id: &str,
        full_result: &str,
    ) -> Result<String, String> {
        let db = self.db.clone();
        let result_id = new_id();
        let tcid = tool_call_id.to_string();
        let result = full_result.to_string();
        tokio::task::spawn_blocking(move || -> Result<String, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.execute(
                "INSERT INTO tool_result_store (id, tool_call_id, full_result, created_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![&result_id, tcid, result, now_ms()],
            )
            .map_err(|e| format!("Failed to insert tool_result: {}", e))?;
            Ok(result_id)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn load_messages_for_compact(
        &self,
        session_id: &str,
    ) -> Result<Vec<StoredMessage>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<StoredMessage>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, role, content FROM agent_messages \
                     WHERE session_id = ?1 \
                     ORDER BY rowid ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![sid], |row| {
                    Ok(StoredMessage {
                        id: row.get::<_, String>(0)?,
                        role: row.get::<_, String>(1)?,
                        content: row.get::<_, String>(2)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
            Ok(out)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn load_all_messages(&self, session_id: &str) -> Result<Vec<StoredMessage>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<StoredMessage>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut stmt = conn
                .prepare(
                    "SELECT id, role, content FROM agent_messages \
                     WHERE session_id = ?1 \
                     ORDER BY rowid ASC",
                )
                .map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params![sid], |row| {
                    Ok(StoredMessage {
                        id: row.get::<_, String>(0)?,
                        role: row.get::<_, String>(1)?,
                        content: row.get::<_, String>(2)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r.map_err(|e| e.to_string())?);
            }
            Ok(out)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn compact_lock(&self, session_id: &str) -> Arc<AsyncMutex<()>> {
        // Unified with conversation::lock_for() — single source of truth
        // prevents race between manual compact, in-loop compact, and background compact.
        crate::conversation::lock_for(session_id)
    }

    async fn get_tool_full_result(&self, tool_call_id: &str) -> Result<String, String> {
        let db = self.db.clone();
        let tcid = tool_call_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<String, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            conn.query_row(
                "SELECT full_result FROM tool_result_store \
                 WHERE tool_call_id = ?1 ORDER BY rowid DESC LIMIT 1",
                rusqlite::params![tcid],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Tool result not found for '{tcid}'"))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn load_hydrated_messages(
        &self,
        session_id: &str,
    ) -> Result<Vec<HydratedMessage>, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<Vec<HydratedMessage>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut tc_stmt = conn
                .prepare(
                    "SELECT tc.id, tc.message_id, tc.tool_name, tc.arguments, tc.status, tc.created_at, \
                            (SELECT tr.full_result FROM tool_result_store tr \
                             WHERE tr.tool_call_id = tc.id ORDER BY tr.rowid DESC LIMIT 1) \
                     FROM agent_tool_calls tc \
                     WHERE tc.session_id = ?1 ORDER BY tc.rowid ASC",
                )
                .map_err(|e| e.to_string())?;
            let tc_rows = tc_stmt
                .query_map(rusqlite::params![sid], |row| {
                    Ok(HydratedToolCall {
                        id: row.get(0)?,
                        message_id: row.get(1)?,
                        tool_name: row.get(2)?,
                        arguments: row.get(3)?,
                        status: row.get(4)?,
                        created_at: row.get(5)?,
                        full_result: row.get(6)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            let mut by_message: HashMap<String, Vec<HydratedToolCall>> = HashMap::new();
            for tc in tc_rows {
                let tc = tc.map_err(|e| e.to_string())?;
                by_message.entry(tc.message_id.clone()).or_default().push(tc);
            }

            let mut msg_stmt = conn
                .prepare(
                    "SELECT id, session_id, role, content, created_at \
                     FROM agent_messages WHERE session_id = ?1 ORDER BY rowid ASC",
                )
                .map_err(|e| e.to_string())?;
            let msg_rows = msg_stmt
                .query_map(rusqlite::params![sid], |row| {
                    let id: String = row.get(0)?;
                    Ok((
                        id,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for item in msg_rows {
                let (id, session_id, role, content, created_at) =
                    item.map_err(|e| e.to_string())?;
                let tool_calls = by_message.remove(&id).unwrap_or_default();
                out.push(HydratedMessage { id, session_id, role, content, created_at, tool_calls });
            }
            Ok(out)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn rewind_from_message(
        &self,
        session_id: &str,
        message_id: &str,
    ) -> Result<usize, String> {
        let db = self.db.clone();
        let sid = session_id.to_string();
        let mid = message_id.to_string();
        tokio::task::spawn_blocking(move || -> Result<usize, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let target_rowid: Option<i64> = conn
                .query_row(
                    "SELECT rowid FROM agent_messages WHERE session_id = ?1 AND id = ?2",
                    rusqlite::params![sid, mid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let Some(rowid) = target_rowid else {
                return Ok(0);
            };
            let deleted = conn
                .execute(
                    "DELETE FROM agent_messages WHERE session_id = ?1 AND rowid >= ?2",
                    rusqlite::params![sid, rowid],
                )
                .map_err(|e| e.to_string())?;
            let _ = conn.execute(
                "UPDATE agent_sessions SET updated_at = ?1 WHERE id = ?2",
                rusqlite::params![now_ms(), sid],
            );
            Ok(deleted)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn record_audit_entry(&self, entry: AuditLogEntry) -> Result<(), String> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let id = if entry.id.is_empty() { new_id() } else { entry.id };
            let ts = if entry.timestamp_ms <= 0 { now_ms() } else { entry.timestamp_ms };
            conn.execute(
                "INSERT INTO agent_audit_log (
                    id, timestamp_ms, actor_kind, actor_name, target_id, target_label,
                    session_id, tool_name, command_or_summary, risk_level, decision,
                    exit_status, duration_ms, error
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                rusqlite::params![
                    id,
                    ts,
                    entry.actor_kind,
                    entry.actor_name,
                    entry.target_id,
                    entry.target_label,
                    entry.session_id,
                    entry.tool_name,
                    entry.command_or_summary,
                    entry.risk_level,
                    entry.decision,
                    entry.exit_status,
                    entry.duration_ms,
                    entry.error,
                ],
            )
            .map_err(|e| format!("Failed to record audit entry: {e}"))?;
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    async fn list_audit_entries(
        &self,
        filter: AuditLogFilter,
    ) -> Result<Vec<AuditLogEntry>, String> {
        let db = self.db.clone();
        tokio::task::spawn_blocking(move || -> Result<Vec<AuditLogEntry>, String> {
            let conn = db.0.lock().map_err(|e| e.to_string())?;
            let mut sql = String::from(
                "SELECT id, timestamp_ms, actor_kind, actor_name, target_id, target_label, \
                        session_id, tool_name, command_or_summary, risk_level, decision, \
                        exit_status, duration_ms, error \
                 FROM agent_audit_log WHERE 1=1",
            );
            let mut params_vec: Vec<rusqlite::types::Value> = Vec::new();
            if let Some(actor) = filter.actor_kind.filter(|s| !s.is_empty()) {
                sql.push_str(" AND actor_kind = ?");
                params_vec.push(rusqlite::types::Value::Text(actor));
            }
            if let Some(target) = filter.target_id.filter(|s| !s.is_empty()) {
                sql.push_str(" AND target_id = ?");
                params_vec.push(rusqlite::types::Value::Text(target));
            }
            if let Some(risk) = filter.risk_level.filter(|s| !s.is_empty()) {
                sql.push_str(" AND risk_level = ?");
                params_vec.push(rusqlite::types::Value::Text(risk));
            }
            let limit = filter.limit.unwrap_or(200).clamp(1, 2_000) as i64;
            sql.push_str(" ORDER BY timestamp_ms DESC, rowid DESC LIMIT ?");
            params_vec.push(rusqlite::types::Value::Integer(limit));
            let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
            let rows = stmt
                .query_map(rusqlite::params_from_iter(params_vec), |row| {
                    Ok(AuditLogEntry {
                        id: row.get(0)?,
                        timestamp_ms: row.get(1)?,
                        actor_kind: row.get(2)?,
                        actor_name: row.get(3)?,
                        target_id: row.get(4)?,
                        target_label: row.get(5)?,
                        session_id: row.get(6)?,
                        tool_name: row.get(7)?,
                        command_or_summary: row.get(8)?,
                        risk_level: row.get(9)?,
                        decision: row.get(10)?,
                        exit_status: row.get(11)?,
                        duration_ms: row.get(12)?,
                        error: row.get(13)?,
                    })
                })
                .map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::storage::db;

    fn test_store() -> (AgentDb, SqliteSessionStore) {
        let db = AgentDb(Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap())));
        db::migrate(&db).unwrap();
        (db.clone(), SqliteSessionStore::new(db))
    }

    #[tokio::test]
    async fn session_crud_hydration_rewind_and_immutable_audit_log() {
        let (db, store) = test_store();
        let s1 = store
            .create_session("sess-1", "Deploy check", Some("prod-1"), "Ask", None)
            .await
            .unwrap();
        let s2 = store
            .create_session("sess-2", "Other host", Some("staging-1"), "Auto", None)
            .await
            .unwrap();

        store.set_session_pinned(&s1.id, true).await.unwrap();
        let prod_list = store.list_sessions(Some("prod-1"), false).await.unwrap();
        assert_eq!(prod_list.len(), 1);
        assert!(prod_list[0].pinned_at.is_some());

        let renamed = store.rename_session(&s1.id, "Nginx incident", true).await.unwrap().unwrap();
        assert!(renamed.title_customized);
        assert_eq!(renamed.title, "Nginx incident");

        store.write_message("u1", &s1.id, "user", "Check disk").await.unwrap();
        store.write_message("a1", &s1.id, "assistant", "Checking").await.unwrap();
        store
            .insert_tool_call(
                "call_1",
                "a1",
                &s1.id,
                "run_command",
                r#"{"command":"df -h"}"#,
                "completed",
            )
            .await
            .unwrap();
        store.insert_tool_result("call_1", "FULL DF OUTPUT").await.unwrap();
        store.write_message("u2", &s1.id, "user", "Second turn").await.unwrap();

        assert_eq!(store.get_tool_full_result("call_1").await.unwrap(), "FULL DF OUTPUT");

        let hydrated = store.load_hydrated_messages(&s1.id).await.unwrap();
        assert_eq!(hydrated.len(), 3);
        assert_eq!(hydrated[1].tool_calls.len(), 1);
        assert_eq!(hydrated[1].tool_calls[0].id, "call_1");

        // Rewind from second user turn keeps first exchange intact.
        let removed = store.rewind_from_message(&s1.id, "u2").await.unwrap();
        assert_eq!(removed, 1);
        let after_rewind = store.load_hydrated_messages(&s1.id).await.unwrap();
        assert_eq!(after_rewind.len(), 2);
        assert_eq!(after_rewind[0].id, "u1");

        // Simulate crash leaving session running and a tool call executing.
        store.update_session_status(&s1.id, "running").await.unwrap();
        store
            .insert_tool_call("call_orphan", "a1", &s1.id, "run_command", "{}", "executing")
            .await
            .unwrap();
        {
            let conn = db.0.lock().unwrap();
            db::recover_stuck_sessions(&conn).unwrap();
            let sess_status: String = conn
                .query_row("SELECT status FROM agent_sessions WHERE id = 'sess-1'", [], |r| {
                    r.get(0)
                })
                .unwrap();
            assert_eq!(sess_status, "idle");
            let orphan_status: String = conn
                .query_row(
                    "SELECT status FROM agent_tool_calls WHERE id = 'call_orphan'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(orphan_status, "interrupted");
        }

        // Record immutable audit entry and verify it survives session deletion.
        store
            .record_audit_entry(AuditLogEntry {
                id: String::new(),
                timestamp_ms: 0,
                actor_kind: "assistant".into(),
                actor_name: "Terminal Assistant".into(),
                target_id: Some("prod-1".into()),
                target_label: Some("ops@prod-1:22".into()),
                session_id: Some(s1.id.clone()),
                tool_name: "anyterm__run_command".into(),
                command_or_summary: "df -h".into(),
                risk_level: "Safe".into(),
                decision: "auto_approved".into(),
                exit_status: Some(0),
                duration_ms: Some(42),
                error: None,
            })
            .await
            .unwrap();

        store.delete_session(&s1.id).await.unwrap();
        store.set_session_archived(&s2.id, true).await.unwrap();
        let archived = store.list_sessions(Some("staging-1"), true).await.unwrap();
        assert_eq!(archived.len(), 1);
        assert!(archived[0].archived_at.is_some());

        let audit = store
            .list_audit_entries(AuditLogFilter {
                actor_kind: Some("assistant".into()),
                target_id: Some("prod-1".into()),
                risk_level: None,
                limit: Some(10),
            })
            .await
            .unwrap();
        assert_eq!(audit.len(), 1);
        assert_eq!(audit[0].command_or_summary, "df -h");
    }
}

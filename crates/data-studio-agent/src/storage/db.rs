use std::{
    path::Path,
    sync::{Arc, Mutex},
};

/// A thread-safe SQLite connection pool (single connection with Mutex).
/// Each app creates one AgentDb instance pointing to its own SQLite file.
#[derive(Clone)]
pub struct AgentDb(pub Arc<Mutex<rusqlite::Connection>>);

/// Open (or create) a SQLite database at the given path.
/// Creates parent directories if they don't exist.
pub fn open(path: &Path) -> Result<AgentDb, String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create db dir: {}", e))?;
    }
    let conn =
        rusqlite::Connection::open(path).map_err(|e| format!("Failed to open database: {}", e))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA busy_timeout=5000; PRAGMA foreign_keys = ON;",
    )
    .map_err(|e| format!("Failed to set pragma: {}", e))?;
    Ok(AgentDb(Arc::new(Mutex::new(conn))))
}

/// Read the schema version from the database.
pub fn get_schema_version(db: &AgentDb) -> Result<i32, String> {
    let conn = db.0.lock().map_err(|e| format!("Failed to lock db: {}", e))?;
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| format!("Failed to read user_version: {}", e))
}

/// Run canonical schema migration. Creates all tables if they don't exist,
/// and applies incremental migrations up to the latest version.
pub fn migrate(db: &AgentDb) -> Result<(), String> {
    let conn = db.0.lock().map_err(|e| format!("Failed to lock db: {}", e))?;

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS agent_sessions (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'idle',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS agent_messages (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            role TEXT NOT NULL,
            content TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            FOREIGN KEY (session_id) REFERENCES agent_sessions(id) ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS agent_tool_calls (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            tool_name TEXT NOT NULL,
            arguments TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            created_at INTEGER NOT NULL,
            FOREIGN KEY (message_id) REFERENCES agent_messages(id) ON DELETE CASCADE
        );
        CREATE TABLE IF NOT EXISTS tool_result_store (
            id TEXT PRIMARY KEY,
            tool_call_id TEXT NOT NULL,
            full_result TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            FOREIGN KEY (tool_call_id) REFERENCES agent_tool_calls(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_agent_messages_session ON agent_messages(session_id, created_at);
        CREATE INDEX IF NOT EXISTS idx_agent_tool_calls_session ON agent_tool_calls(session_id);
        CREATE INDEX IF NOT EXISTS idx_tool_result_store_call ON tool_result_store(tool_call_id);
        "#,
    )
    .map_err(|e| format!("Failed to create initial tables: {}", e))?;

    let current_version: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| format!("Failed to read user_version: {}", e))?;

    if current_version < 1 {
        let alter_statements = [
            "ALTER TABLE agent_sessions ADD COLUMN sources TEXT NOT NULL DEFAULT '[]'",
            "ALTER TABLE agent_sessions ADD COLUMN permissions_mode TEXT NOT NULL DEFAULT 'Ask'",
            "ALTER TABLE agent_sessions ADD COLUMN model_id TEXT",
        ];

        for stmt in &alter_statements {
            if let Err(e) = conn.execute(stmt, []) {
                eprintln!("[db/migrate] warning (column may already exist): {e}");
            }
        }

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS confirmation_rules (
                id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                tool_name TEXT NOT NULL,
                action TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                FOREIGN KEY (session_id) REFERENCES agent_sessions(id) ON DELETE CASCADE,
                UNIQUE(session_id, tool_name)
            );
            CREATE TABLE IF NOT EXISTS attached_sources (
                id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                alias TEXT,
                name TEXT,
                database_type TEXT,
                file_type TEXT,
                file_path TEXT,
                connection_id INTEGER,
                created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL
            );
            "#,
        )
        .map_err(|e| format!("Failed to create version-1 tables: {e}"))?;

        conn.execute_batch("PRAGMA user_version = 1;")
            .map_err(|e| format!("Failed to set user_version: {e}"))?;
    }

    // Desktop hosts already used version 2 for pinning and archiving.
    // Earlier shared v2 builds also need the desktop indexes.
    if current_version < 3 {
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        let existing_cols = table_columns(&conn, "agent_sessions")?;
        let additive = [
            ("scope_id", "ALTER TABLE agent_sessions ADD COLUMN scope_id TEXT"),
            ("pinned_at", "ALTER TABLE agent_sessions ADD COLUMN pinned_at INTEGER"),
            ("archived_at", "ALTER TABLE agent_sessions ADD COLUMN archived_at INTEGER"),
            (
                "title_customized",
                "ALTER TABLE agent_sessions ADD COLUMN title_customized INTEGER NOT NULL DEFAULT 0",
            ),
        ];
        for (col, sql) in additive {
            if !existing_cols.iter().any(|c| c == col) {
                conn.execute(sql, [])
                    .map_err(|e| format!("Failed to add column {col} to agent_sessions: {e}"))?;
            }
        }

        conn.execute_batch(
            r#"
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_pinned
                ON agent_sessions(pinned_at) WHERE pinned_at IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_archived
                ON agent_sessions(archived_at) WHERE archived_at IS NOT NULL;
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_scope
                ON agent_sessions(scope_id, updated_at DESC);

            CREATE TABLE IF NOT EXISTS agent_audit_log (
                id TEXT PRIMARY KEY,
                timestamp_ms INTEGER NOT NULL,
                actor_kind TEXT NOT NULL,
                actor_name TEXT NOT NULL,
                target_id TEXT,
                target_label TEXT,
                session_id TEXT,
                tool_name TEXT NOT NULL,
                command_or_summary TEXT NOT NULL,
                risk_level TEXT NOT NULL,
                decision TEXT NOT NULL,
                exit_status INTEGER,
                duration_ms INTEGER,
                error TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_agent_audit_log_time
                ON agent_audit_log(timestamp_ms DESC);
            CREATE INDEX IF NOT EXISTS idx_agent_audit_log_target
                ON agent_audit_log(target_id, timestamp_ms DESC);

            PRAGMA user_version = 3;
            "#,
        )
        .map_err(|e| format!("Failed to apply version-3 migration: {e}"))?;
        tx.commit().map_err(|e| e.to_string())?;
    }

    Ok(())
}

fn table_columns(conn: &rusqlite::Connection, table: &str) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|e| format!("Failed to inspect {table}: {e}"))?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(1))
        .map_err(|e| format!("Failed to read {table} columns: {e}"))?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|e| format!("Failed to collect {table} columns: {e}"))
}

/// Reset stuck sessions (`running` or `waiting_confirmation` → `idle`) and
/// orphaned in-flight `agent_tool_calls` (`pending` / `approved` / `executing`
/// → `interrupted`) on startup recovery.
pub fn recover_stuck_sessions(conn: &rusqlite::Connection) -> Result<(), String> {
    let sessions_changed = conn
        .execute(
            "UPDATE agent_sessions SET status = 'idle' \
             WHERE status IN ('running', 'waiting_confirmation')",
            [],
        )
        .map_err(|e| e.to_string())?;
    let tools_changed = conn
        .execute(
            "UPDATE agent_tool_calls SET status = 'interrupted' \
             WHERE status IN ('pending', 'approved', 'executing')",
            [],
        )
        .map_err(|e| e.to_string())?;
    if sessions_changed > 0 || tools_changed > 0 {
        eprintln!(
            "[db] Recovered {} stuck session(s) and {} orphaned tool call(s)",
            sessions_changed, tools_changed
        );
    }
    Ok(())
}

use std::{borrow::Cow, sync::Arc};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Risk level for a capability — governs whether the UI shows a confirmation
/// dialog before execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RiskLevel {
    Safe,
    Elevated,
    Destructive,
}

/// The kind of source this capability operates on.
/// AppLocal capabilities always show up (they don't need a database connection).
/// Database capabilities are filtered by matching source_kind against attached connections.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceKind {
    /// Database type string, e.g. "ELASTICSEARCH", "DYNAMODB", "MONGODB", "POSTGRESQL", etc.
    Database(&'static str),
    /// Matches any SQL database type (PostgreSQL, MySQL, SQL Server, SQLite, ClickHouse, etc.)
    SqlDatabase,
    /// Matches any Elasticsearch-API-compatible search engine
    /// (Elasticsearch, OpenSearch, EasySearch, etc.)
    SearchEngine,
    /// Reads from local files — no connection config needed
    File,
    /// Reads local application state — always available
    AppLocal,
}

impl SourceKind {
    /// Returns true if this SourceKind matches a database type string
    /// (case-insensitive comparison).
    pub fn matches_db_type(&self, db_type: &str) -> bool {
        match self {
            SourceKind::Database(t) => t.eq_ignore_ascii_case(db_type),
            SourceKind::SqlDatabase => matches!(
                db_type.to_uppercase().as_str(),
                "POSTGRESQL"
                    | "MYSQL"
                    | "SQLSERVER"
                    | "SQLITE"
                    | "CLICKHOUSE"
                    | "MARIADB"
                    | "TIDB"
                    | "COCKROACHDB"
                    | "CASSANDRA"
                    | "SCYLLADB"
            ),
            SourceKind::SearchEngine => matches!(
                db_type.to_uppercase().as_str(),
                "ELASTICSEARCH" | "OPENSEARCH" | "EASYSEARCH"
            ),
            _ => false,
        }
    }
}

/// A callable handler for a single capability.
#[async_trait]
pub trait CapabilityHandler: Send + Sync {
    /// Execute this capability.
    ///
    /// `args` — JSON arguments matching the capability's `input_schema`.
    /// `connection_config` — optional connection configuration.
    async fn handle(
        &self,
        args: &Value,
        connection_config: Option<&Value>,
    ) -> Result<String, String>;
}

/// A registered capability — the single definition of an operation
/// that can be consumed by both the UI and the agent loop.
pub struct Capability {
    pub name: &'static str,
    pub description: &'static str,
    pub handler: Arc<dyn CapabilityHandler>,
    pub input_schema: Value,
    pub risk_level: RiskLevel,
    pub required_permission: &'static str,
    pub source_kind: SourceKind,
    /// Which surfaces expose this capability: "agent", "ui", or both.
    pub tags: &'static [&'static str],
    /// Whether this capability can run in parallel with other capabilities.
    pub parallel_ok: bool,
}

/// Extensible dynamic capability descriptor supporting runtime-composed,
/// per-session, or plugin/MCP capabilities alongside static [`Capability`] rows.
#[derive(Clone)]
pub struct DynamicCapability {
    pub name: Cow<'static, str>,
    pub description: Cow<'static, str>,
    pub handler: Arc<dyn CapabilityHandler>,
    pub input_schema: Value,
    pub risk_level: RiskLevel,
    pub required_permission: Cow<'static, str>,
    pub source_kind: SourceKind,
    pub tags: Vec<Cow<'static, str>>,
    pub parallel_ok: bool,
    pub idempotent: bool,
    pub timeout_secs: Option<u64>,
}

impl DynamicCapability {
    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|t| t.as_ref() == tag)
    }
}

impl From<&Capability> for DynamicCapability {
    fn from(cap: &Capability) -> Self {
        Self {
            name: Cow::Borrowed(cap.name),
            description: Cow::Borrowed(cap.description),
            handler: Arc::clone(&cap.handler),
            input_schema: cap.input_schema.clone(),
            risk_level: cap.risk_level,
            required_permission: Cow::Borrowed(cap.required_permission),
            source_kind: cap.source_kind.clone(),
            tags: cap.tags.iter().map(|t| Cow::Borrowed(*t)).collect(),
            parallel_ok: cap.parallel_ok,
            idempotent: cap.risk_level == RiskLevel::Safe,
            timeout_secs: None,
        }
    }
}

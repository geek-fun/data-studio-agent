use std::{collections::HashMap, sync::OnceLock};

use serde_json::Value;

use super::types::{Capability, DynamicCapability};

static REGISTRY: OnceLock<CapabilityRegistry> = OnceLock::new();

/// Global capability registry, populated once at app startup.
pub fn registry() -> &'static CapabilityRegistry {
    REGISTRY.get().expect("CapabilityRegistry not initialized — call init_registry() on startup")
}

/// Non-panicking lookup for the global capability registry.
/// Returns `None` when a host supplies a custom `ToolExecutor` without initializing it.
pub fn try_registry() -> Option<&'static CapabilityRegistry> {
    REGISTRY.get()
}

/// The capability registry — a name-indexed collection of all
/// capabilities in the application (static built-in + optional dynamic entries).
pub struct CapabilityRegistry {
    capabilities: HashMap<&'static str, Capability>,
    dynamic_capabilities: HashMap<String, DynamicCapability>,
}

impl Default for CapabilityRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CapabilityRegistry {
    pub fn new() -> Self {
        Self { capabilities: HashMap::new(), dynamic_capabilities: HashMap::new() }
    }

    /// Register a single static capability. Panics on duplicate names to catch
    /// registration errors early.
    pub fn register(&mut self, capability: Capability) {
        let name = capability.name;
        if self.capabilities.contains_key(name) || self.dynamic_capabilities.contains_key(name) {
            panic!("Duplicate capability registration: {}", name);
        }
        self.capabilities.insert(name, capability);
    }

    /// Register a dynamic or per-session capability (e.g., host-conditional or MCP tools).
    pub fn register_dynamic(&mut self, capability: DynamicCapability) -> Result<(), String> {
        let key = capability.name.as_ref().to_owned();
        if self.capabilities.contains_key(key.as_str())
            || self.dynamic_capabilities.contains_key(&key)
        {
            return Err(format!("Duplicate capability registration: {}", key));
        }
        self.dynamic_capabilities.insert(key, capability);
        Ok(())
    }

    /// Look up a static capability by name.
    pub fn get(&self, name: &str) -> Option<&Capability> {
        self.capabilities.get(name)
    }

    /// Look up either a static or dynamic capability as a [`DynamicCapability`].
    pub fn get_any(&self, name: &str) -> Option<DynamicCapability> {
        if let Some(cap) = self.capabilities.get(name) {
            return Some(DynamicCapability::from(cap));
        }
        self.dynamic_capabilities.get(name).cloned()
    }

    /// Return all agent-tagged capabilities (both static and dynamic) as descriptors.
    pub fn agent_tools_any(&self) -> Vec<DynamicCapability> {
        let mut out: Vec<DynamicCapability> = self
            .capabilities
            .values()
            .filter(|cap| cap.tags.contains(&"agent"))
            .map(DynamicCapability::from)
            .collect();
        out.extend(self.dynamic_capabilities.values().filter(|cap| cap.has_tag("agent")).cloned());
        out
    }

    /// Iterate over all registered static capabilities.
    pub fn iter(&self) -> impl Iterator<Item = &Capability> {
        self.capabilities.values()
    }

    /// Return agent-tagged capabilities matching any of the given database type strings.
    /// AppLocal capabilities are always included regardless of db_types.
    pub fn matching_sources(&self, db_types: &[String]) -> Vec<&Capability> {
        self.capabilities
            .values()
            .filter(|cap| {
                if !cap.tags.contains(&"agent") {
                    return false;
                }
                if matches!(cap.source_kind, super::types::SourceKind::AppLocal) {
                    return true;
                }
                db_types.iter().any(|dt| cap.source_kind.matches_db_type(dt))
            })
            .collect()
    }

    /// Return all capabilities tagged for the agent surface.
    pub fn agent_tools(&self) -> Vec<&Capability> {
        self.capabilities.values().filter(|cap| cap.tags.contains(&"agent")).collect()
    }

    /// Return all capabilities tagged for the UI surface.
    pub fn ui_capabilities(&self) -> Vec<&Capability> {
        self.capabilities.values().filter(|cap| cap.tags.contains(&"ui")).collect()
    }
}

/// Initialize the global capability registry with app-specific registrations.
/// Call ONCE during app startup with the registration functions for this app.
/// Each function receives a mutable reference to the registry to register capabilities.
pub fn init_registry(register_fns: &[fn(&mut CapabilityRegistry)]) {
    let mut reg = CapabilityRegistry::new();
    for f in register_fns {
        f(&mut reg);
    }
    REGISTRY.set(reg).ok();
}

/// Invoke a capability by name with the given arguments and optional
/// connection config. Returns the raw result string.
pub async fn invoke_capability_inner(
    name: &str,
    args: Value,
    connection_config: Option<Value>,
) -> Result<String, String> {
    let cap = registry().get(name).ok_or_else(|| format!("Unknown capability: {}", name))?;

    let config_ref = connection_config.as_ref();
    cap.handler.handle(&args, config_ref).await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::capabilities::types::{Capability, CapabilityHandler, RiskLevel, SourceKind};

    struct TestHandler;

    #[async_trait]
    impl CapabilityHandler for TestHandler {
        async fn handle(&self, _: &Value, _: Option<&Value>) -> Result<String, String> {
            Ok("ok".to_string())
        }
    }

    fn make_cap(
        name: &'static str,
        source: SourceKind,
        tags: &'static [&'static str],
    ) -> Capability {
        Capability {
            name,
            description: "test capability",
            handler: Arc::new(TestHandler),
            input_schema: json!({"type": "object", "properties": {}}),
            risk_level: RiskLevel::Safe,
            required_permission: "read",
            parallel_ok: false,
            source_kind: source,
            tags,
        }
    }

    #[test]
    fn test_matching_sources_filters_by_db_type() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("es_tool", SourceKind::Database("ELASTICSEARCH"), &["agent"]));
        reg.register(make_cap("dynamo_tool", SourceKind::Database("DYNAMODB"), &["agent"]));

        let results = reg.matching_sources(&["ELASTICSEARCH".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "es_tool");

        let results = reg.matching_sources(&["DYNAMODB".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "dynamo_tool");

        let results = reg.matching_sources(&["ELASTICSEARCH".to_string(), "DYNAMODB".to_string()]);
        assert_eq!(results.len(), 2);
    }

    #[test]
    fn test_sql_database_capabilities_surface_for_cql_engines() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("sql_query", SourceKind::SqlDatabase, &["agent"]));

        for db_type in ["CASSANDRA", "SCYLLADB", "cassandra", "scylladb"] {
            let results = reg.matching_sources(&[db_type.to_string()]);
            assert_eq!(
                results.len(),
                1,
                "db_type {db_type} should surface SqlDatabase capabilities"
            );
            assert_eq!(results[0].name, "sql_query");
        }
    }

    #[test]
    fn test_matching_sources_excludes_non_agent_tags() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("ui_only", SourceKind::Database("ELASTICSEARCH"), &["ui"]));
        reg.register(make_cap("agent_tool", SourceKind::Database("ELASTICSEARCH"), &["agent"]));

        let results = reg.matching_sources(&["ELASTICSEARCH".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "agent_tool");
    }

    #[test]
    fn test_matching_sources_applocal_always_included() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("app_tool", SourceKind::AppLocal, &["agent"]));

        let results = reg.matching_sources(&["UNKNOWN_DB".to_string()]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "app_tool");
    }

    #[test]
    fn test_matching_sources_empty_db_types() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("app_tool", SourceKind::AppLocal, &["agent"]));
        reg.register(make_cap("es_tool", SourceKind::Database("ELASTICSEARCH"), &["agent"]));

        let results = reg.matching_sources(&[]);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].name, "app_tool");
    }

    #[test]
    fn test_agent_tools_returns_only_agent_tagged() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("agent_cap", SourceKind::AppLocal, &["agent"]));
        reg.register(make_cap("ui_cap", SourceKind::AppLocal, &["ui"]));
        reg.register(make_cap("both_cap", SourceKind::AppLocal, &["agent", "ui"]));

        let results = reg.agent_tools();
        assert_eq!(results.len(), 2);
        let names: Vec<_> = results.iter().map(|c| c.name).collect();
        assert!(names.contains(&"agent_cap"));
        assert!(names.contains(&"both_cap"));
        assert!(!names.contains(&"ui_cap"));
    }

    #[test]
    fn test_ui_capabilities_returns_only_ui_tagged() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("agent_cap", SourceKind::AppLocal, &["agent"]));
        reg.register(make_cap("ui_cap", SourceKind::AppLocal, &["ui"]));
        reg.register(make_cap("both_cap", SourceKind::AppLocal, &["agent", "ui"]));

        let results = reg.ui_capabilities();
        assert_eq!(results.len(), 2);
        let names: Vec<_> = results.iter().map(|c| c.name).collect();
        assert!(names.contains(&"ui_cap"));
        assert!(names.contains(&"both_cap"));
        assert!(!names.contains(&"agent_cap"));
    }

    #[test]
    fn test_matching_sources_sqldatabase_matches_sql_types() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("sql_tool", SourceKind::SqlDatabase, &["agent"]));

        let pg = reg.matching_sources(&["POSTGRESQL".to_string()]);
        assert_eq!(pg.len(), 1);
        assert_eq!(pg[0].name, "sql_tool");

        let mysql = reg.matching_sources(&["MYSQL".to_string()]);
        assert_eq!(mysql.len(), 1);

        let sqlite = reg.matching_sources(&["SQLITE".to_string()]);
        assert_eq!(sqlite.len(), 1);

        let sqlserver = reg.matching_sources(&["SQLSERVER".to_string()]);
        assert_eq!(sqlserver.len(), 1);

        let clickhouse = reg.matching_sources(&["CLICKHOUSE".to_string()]);
        assert_eq!(clickhouse.len(), 1);

        // Should NOT match non-SQL types
        let es = reg.matching_sources(&["ELASTICSEARCH".to_string()]);
        assert_eq!(es.len(), 0);
    }

    #[test]
    fn test_matching_sources_searchengine_matches_es_family() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("es_tool", SourceKind::SearchEngine, &["agent"]));

        let elasticsearch = reg.matching_sources(&["ELASTICSEARCH".to_string()]);
        assert_eq!(elasticsearch.len(), 1);
        assert_eq!(elasticsearch[0].name, "es_tool");

        let opensearch = reg.matching_sources(&["OPENSEARCH".to_string()]);
        assert_eq!(opensearch.len(), 1);

        let easysearch = reg.matching_sources(&["EASYSEARCH".to_string()]);
        assert_eq!(easysearch.len(), 1);

        let mongo = reg.matching_sources(&["MONGODB".to_string()]);
        assert_eq!(mongo.len(), 0);
    }

    #[test]
    #[should_panic(expected = "Duplicate capability registration")]
    fn test_register_duplicate_panics() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("dup_cap", SourceKind::AppLocal, &["agent"]));
        reg.register(make_cap("dup_cap", SourceKind::AppLocal, &["agent"]));
    }

    #[test]
    fn test_get_existing_and_missing() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("exists", SourceKind::AppLocal, &["agent"]));

        assert!(reg.get("exists").is_some());
        assert!(reg.get("does_not_exist").is_none());
    }

    #[test]
    fn test_parallel_ok_field() {
        let mut reg = CapabilityRegistry::new();
        reg.register(make_cap("read_tool", SourceKind::AppLocal, &["agent"]));
        reg.register(Capability {
            parallel_ok: true,
            ..make_cap("parallel_tool", SourceKind::AppLocal, &["agent"])
        });
        assert!(!reg.get("read_tool").unwrap().parallel_ok);
        assert!(reg.get("parallel_tool").unwrap().parallel_ok);
    }
}

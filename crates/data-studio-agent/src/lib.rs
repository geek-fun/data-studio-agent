pub mod capabilities;
pub mod chat_formatter;
pub mod common;
pub mod compact;
pub mod conversation;
pub mod events;
pub mod harness;
pub mod loop_runner;
pub mod loop_runner_support;
pub mod mcp_bridge_auth;
pub mod model_registry;
pub mod provider_adapter;
pub mod reasoning;
pub mod token_counter;
pub mod tool_executor;
pub mod tools;
pub mod traits;

#[cfg(feature = "net")]
pub mod net;

#[cfg(feature = "sqlite-storage")]
pub mod storage;

// Re-exports for convenience
pub use chat_formatter::ChatFormatter;
pub use provider_adapter::{build_headers, get_base_url, map_to_api_compatibility};
pub use tool_executor::{
    ToolCallPreparation, ToolEnvelope, ToolExecutionError, ToolExecutor, ToolResultMetadata,
};

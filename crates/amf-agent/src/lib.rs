//! Chat agent runtime, agent registry, context assembly, tools/MCP, preferences, and step mode.
//!
//! Owner: **Worker B2** (`crates/amf-agent/**` and `crates/amf-chat-http/**`).

pub mod context;
pub mod llm;
pub mod mcp;
pub mod models;
pub mod preference;
pub mod registry;
pub mod runtime;
pub mod step_mode;
pub mod tools;
pub(crate) mod turn_loop;

pub use context::{ContextAssemblyHook, DefaultContextAssembler};
pub use llm::OpenAICompatLlmClient;
pub use mcp::{McpClient, McpServerConfig, McpToolSpec, StdioMcpClient, StreamableHttpMcpClient};
pub use models::{
    ChatMessage, ChatRequest, ChatResponse, ChatStreamEvent, RunListItem, RunListResponse,
    RunTraceResponse,
};
pub use preference::{extract_preferences_rule_based, PreferenceCandidate};
pub use registry::{builtin_agent_definitions, AgentDefinition, AgentRegistry, DiscoveredAgent};
pub use runtime::{
    AgentRuntime, AgentRuntimeDeps, ChatCallContext, LlmClient, CHAT_LLM_NOT_CONFIGURED_MESSAGE,
};
pub use step_mode::{
    build_confirmation_message, build_wm_state_for_steps, is_cancel, is_yes, normalize_steps,
    parse_numbered_steps, parse_step_mode_decider_json, StepModeDraft,
};
pub use tools::{ToolDefinition, ToolHandler, ToolRegistry};

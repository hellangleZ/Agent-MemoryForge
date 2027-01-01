//! Chat agent runtime, agent registry, context assembly, tools/MCP, preferences, and step mode.
//!
//! Owner: **Worker B2** (`crates/amf-agent/**` and `crates/amf-chat-http/**`).

pub mod context;
pub mod context_builder;
pub mod conversation;
pub mod execution;
pub mod llm;
pub mod mcp;
pub mod models;
pub mod preference;
pub mod registry;
pub mod replay;
pub mod runtime;
pub mod task_graph;
pub mod step_mode;
pub mod tool_intent;
pub mod tools;
pub mod tools_bridge;
pub mod wm;
pub(crate) mod turn_loop;
pub(crate) mod turn_support;
pub(crate) mod util;

pub use tool_intent::{
    is_external_tool_name, query_mentions_tool_name, query_matches_tool_description,
    should_discover_external_tools, should_discover_namespace, should_expose_tool,
    tool_namespace,
};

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

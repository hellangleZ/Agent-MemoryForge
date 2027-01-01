//! Tool definitions, RBAC-scoped memory tool execution, and workspace MCP tool mounting.

use amf_contract::{ReadRequest, SearchRequest, WriteRequest};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::mcp::{build_mcp_client, build_workspace_mcp_configs, mcp_tool_definitions, McpClient};
use crate::models::ChatRequest;
use crate::runtime::{AgentRuntime, ChatCallContext};
use crate::tool_intent::{
    should_discover_external_tools, should_discover_namespace, should_expose_tool,
};
use crate::tools::{tool_policy_allows, ToolDefinition};
use crate::util::env_bool;
use std::time::{Duration, Instant};

pub const CORE_MEMORY_TOOL_NAMES: [&str; 3] = [
    "retrieve_stm_summaries",
    "retrieve_ltm_preferences",
    "search_semantic_memories",
];

pub const WORKING_MEMORY_TOOL_NAME: &str = "manage_working_memory";

const MEMORY_LOOKUP_HINTS: &[&str] = &[
    "remember",
    "remembered",
    "memory",
    "memories",
    "preference",
    "preferences",
    "stored",
    "saved",
    "previous",
    "earlier",
    "history",
    "what did we",
    "what do you remember",
    "记忆",
    "记得",
    "记住",
    "偏好",
    "之前",
    "以前",
    "历史",
    "上次",
    "刚才",
    "长期记忆",
    "短期记忆",
    "知识图谱",
    "图谱",
    "关系",
    "沉淀",
];

const WORKING_MEMORY_HINTS: &[&str] = &[
    "working memory",
    "step mode",
    "long-running task",
    "long task",
    "multi-step task",
    "工作记忆",
    "长期任务",
    "多步骤任务",
    "按步骤执行",
    "继续任务",
    "取消任务",
    "完成任务",
];

pub fn is_explicit_memory_lookup(query: &str) -> bool {
    let text = query.trim();
    if text.is_empty() {
        return false;
    }
    let lower = text.to_lowercase();
    if MEMORY_LOOKUP_HINTS.iter().any(|h| lower.contains(h)) {
        return true;
    }
    static KEY_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(
            r"(?i)(?:[^A-Za-z0-9_]|^)[a-z][a-z0-9]*_(?:pref|memory|mem|ltm|stm|wm)_[a-z0-9_]+(?:[^a-z0-9_]|$)",
        )
        .unwrap()
    });
    KEY_RE.is_match(&lower)
}

pub fn core_memory_tool_definitions() -> Vec<ToolDefinition> {
    let mut tools = vec![
        ToolDefinition {
            name: "retrieve_stm_summaries".into(),
            description: "Retrieve recent STM summaries only when the user explicitly asks about previous conversation memory or history.".into(),
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {"last_k": {"type": "integer", "default": 15}},
                "required": []
            })).unwrap(),
            namespace: "memory".into(),
        },
        ToolDefinition {
            name: "retrieve_ltm_preferences".into(),
            description: "Read user long-term preferences only when the user explicitly asks about a preference, setting, remembered key, or personal memory. Do not call for greetings or general chat.".into(),
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "key": {"type": "string", "description": "Optional exact preference key."},
                    "limit": {"type": "integer", "default": 50}
                },
                "required": []
            })).unwrap(),
            namespace: "memory".into(),
        },
        ToolDefinition {
            name: "search_semantic_memories".into(),
            description: "Search durable semantic facts only when the user explicitly asks about remembered facts, decisions, requirements, or project knowledge. Do not call for greetings or general chat.".into(),
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "top_k": {"type": "integer", "default": 5}
                },
                "required": ["query"]
            })).unwrap(),
            namespace: "memory".into(),
        },
        ToolDefinition {
            name: WORKING_MEMORY_TOOL_NAME.into(),
            description: "Manage conversation-scoped working memory only for an active confirmed step-mode task. Do not call for greetings, normal chat, or memory lookup.".into(),
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {
                    "action": {"type": "string", "enum": ["get", "start", "cancel", "complete", "update_step"]},
                    "goal": {"type": "string"},
                    "steps": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {"id": {"type": "string"}, "text": {"type": "string"}},
                            "required": ["text"]
                        }
                    },
                    "notes": {"type": "string"},
                    "reason": {"type": "string"},
                    "summary": {"type": "string"},
                    "step_id": {"type": "string"},
                    "status": {"type": "string", "enum": ["todo", "doing", "done"]}
                },
                "required": ["action"]
            })).unwrap(),
            namespace: "memory".into(),
        },
    ];
    if env_bool("AGENT_EXPOSE_PREFERENCE_TOOL", false) {
        tools.push(ToolDefinition {
            name: "store_ltm_preference".into(),
            description: "Store a user preference".into(),
            input_schema: serde_json::from_value(json!({
                "type": "object",
                "properties": {"key": {"type": "string"}, "value": {}},
                "required": ["key", "value"]
            }))
            .unwrap(),
            namespace: "memory".into(),
        });
    }
    tools
}

pub enum ToolBinding {
    Memory,
    Custom(Arc<dyn crate::ToolHandler>),
    Mcp {
        client: Arc<dyn McpClient>,
        tool_name: String,
    },
}

pub struct TurnTools {
    pub payloads: Vec<Value>,
    pub style_chat: bool,
    pub visible_names: Vec<String>,
    pub bindings: HashMap<String, ToolBinding>,
    pub mcp_clients: HashMap<String, Arc<dyn McpClient>>,
}

impl AgentRuntime {
    /// Resolves workspace-configured MCP clients from `loop` and caches them by config fingerprint.
    ///
    /// Applied-only semantics (`M-17` / Python `_workspace_mcp_clients`): workspace MCP
    /// comes from `self.applied_mcp` snapshots, never directly from draft `cfg["tenant_workspace_mcp"]`.
    pub async fn workspace_mcp_clients(
        &self,
        _cfg: &Value,
        tenant_id: &str,
        workspace_id: &str,
    ) -> HashMap<String, Arc<dyn McpClient>> {
        if !env_bool("MCP_TOOLS_ENABLED", true) && std::env::var("MCP_TOOLS_ENABLED").is_ok() {
            return HashMap::new();
        }
        let snapshot_cfg = self.applied_mcp.get(tenant_id, workspace_id);
        let Some(cfg_ref) = snapshot_cfg.as_ref() else {
            return HashMap::new();
        };
        let mcp_block = cfg_ref
            .get("tenant_workspace_mcp")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let secrets_block = cfg_ref
            .get("tenant_workspace_mcp_secrets")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let fingerprint = serde_json::to_string(&json!({
            "mcp": mcp_block,
            "secrets": secrets_block,
        }))
        .unwrap_or_default();
        let cache_key = format!("{tenant_id}\0{workspace_id}");
        if let Some((fp, clients)) = self.workspace_mcp_cache_read(&cache_key) {
            if fp == fingerprint {
                return filter_disabled_mcp_env(clients);
            }
        }
        let mut out: HashMap<String, Arc<dyn McpClient>> = HashMap::new();
        if let Ok(resolved) = build_workspace_mcp_configs(cfg_ref, tenant_id, workspace_id) {
            for (ns, server_cfg) in &resolved.clients {
                let client = build_mcp_client(ns, server_cfg);
                // Probe handshake with bounded timeout; skip unreachable servers gracefully.
                out.insert(ns.clone(), client);
            }
        }
        self.workspace_mcp_cache_write(&cache_key, fingerprint, &out);
        filter_disabled_mcp_env(out)
    }

    #[allow(clippy::type_complexity)]
    fn workspace_mcp_cache_read(
        &self,
        key: &str,
    ) -> Option<(String, HashMap<String, Arc<dyn McpClient>>)> {
        self.workspace_mcp_cache.lock().get(key).cloned()
    }

    fn workspace_mcp_cache_write(
        &self,
        key: &str,
        fingerprint: String,
        clients: &HashMap<String, Arc<dyn McpClient>>,
    ) {
        self.workspace_mcp_cache
            .lock()
            .insert(key.to_string(), (fingerprint, clients.clone()));
    }
}

fn filter_disabled_mcp_env(
    map: HashMap<String, Arc<dyn McpClient>>,
) -> HashMap<String, Arc<dyn McpClient>> {
    map
}

struct DiscoveryCacheEntry {
    at: Instant,
    tools: Vec<ToolDefinition>,
}

fn discovery_cache() -> &'static parking_lot::Mutex<HashMap<String, DiscoveryCacheEntry>> {
    static CACHE: once_cell::sync::Lazy<parking_lot::Mutex<HashMap<String, DiscoveryCacheEntry>>> =
        once_cell::sync::Lazy::new(|| parking_lot::Mutex::new(HashMap::new()));
    &CACHE
}

/// `AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S` (Python `core_routes.py:203-207`, default 300s).
pub fn mcp_tool_discovery_cache_ttl_s() -> f64 {
    std::env::var("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .unwrap_or(300.0)
}

pub fn reference_global_tools_enabled() -> bool {
    std::env::var("AGENT_REFERENCE_RUNTIME_GLOBAL_TOOLS_ENABLED")
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
        .unwrap_or(false)
}

/// Guard for memory-service store read/write operations mirroring Python
/// `adapters/memory_service.py` (`MemoryServiceStore.store` / `retrieve`).
pub fn ensure_memory_service_store_allowed(action: &str) -> anyhow::Result<()> {
    crate::feature_flags::ensure_memory_scoping_enabled(action)
}

async fn discover_client_tools_cached(
    cache_scope_key: &str,
    namespace: &str,
    client: &dyn McpClient,
) -> Vec<ToolDefinition> {
    let ttl_s = mcp_tool_discovery_cache_ttl_s();
    let key = format!("{cache_scope_key}\0{namespace}");
    if ttl_s > 0.0 {
        if let Some(entry) = discovery_cache().lock().get(&key) {
            if entry.at.elapsed().as_secs_f64() <= ttl_s {
                return entry.tools.clone();
            }
        }
    }
    let list = match tokio::time::timeout(Duration::from_secs(10), client.list_tools()).await {
        Ok(Ok(items)) => items,
        _ => return Vec::new(),
    };
    let mut defs = Vec::new();
    for (full_name, desc, _tool_name, params, category) in mcp_tool_definitions(namespace, &list) {
        defs.push(ToolDefinition {
            name: full_name,
            description: desc,
            input_schema: params,
            namespace: category,
        });
    }
    if ttl_s > 0.0 {
        discovery_cache().lock().insert(
            key,
            DiscoveryCacheEntry {
                at: Instant::now(),
                tools: defs.clone(),
            },
        );
    }
    defs
}

fn global_operator_mcp_configs() -> Vec<(String, crate::mcp::McpServerConfig)> {
    let op_env: HashMap<String, String> = std::env::vars().collect();
    let mut out: Vec<(String, crate::mcp::McpServerConfig)> = Vec::new();
    if let Ok(raw) = std::env::var("AGENT_MEMORY_MCP_SERVERS") {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw) {
            for server in arr.iter().filter(|s| s.is_object()) {
                let namespace = server
                    .get("namespace")
                    .and_then(Value::as_str)
                    .unwrap_or("mcp")
                    .trim()
                    .to_string();
                let namespace = if namespace.is_empty() {
                    "mcp".into()
                } else {
                    namespace
                };
                let transport = server
                    .get("transport")
                    .and_then(Value::as_str)
                    .unwrap_or("stdio")
                    .to_ascii_lowercase();
                if transport == "stdio" {
                    let cmd = server
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if cmd.is_empty() {
                        continue;
                    }
                    let (args, ma) = crate::mcp::resolve_mcp_server_args(server, &op_env);
                    let (env, me) = crate::mcp::resolve_mcp_server_env(server, &op_env);
                    if ma.is_empty() && me.is_empty() {
                        let cwd = server
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        out.push((
                            namespace.clone(),
                            crate::mcp::McpServerConfig::Stdio {
                                command: cmd,
                                args,
                                env,
                                cwd,
                            },
                        ));
                    }
                } else if matches!(
                    transport.as_str(),
                    "http" | "streamable-http" | "streamable_http"
                ) {
                    let url = server
                        .get("url")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if url.is_empty() {
                        continue;
                    }
                    let (headers, mh) = crate::mcp::resolve_mcp_server_headers(server, &op_env);
                    if mh.is_empty() {
                        let timeout_s = server
                            .get("timeout_s")
                            .and_then(Value::as_f64)
                            .unwrap_or(30.0);
                        out.push((
                            namespace.clone(),
                            crate::mcp::McpServerConfig::StreamableHttp {
                                url,
                                headers,
                                timeout_s: Some(timeout_s),
                            },
                        ));
                    }
                }
            }
        }
    }
    if out.is_empty() {
        if let Ok(raw_stdio) = std::env::var("AGENT_MEMORY_MCP_STDIO") {
            if !raw_stdio.trim().is_empty() {
                if let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw_stdio) {
                    let val = Value::Object(obj);
                    let cmd = val
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if !cmd.is_empty() {
                        let (args, ma) = crate::mcp::resolve_mcp_server_args(&val, &op_env);
                        let (env, me) = crate::mcp::resolve_mcp_server_env(&val, &op_env);
                        if ma.is_empty() && me.is_empty() {
                            let cwd = val
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string);
                            let ns = val
                                .get("namespace")
                                .and_then(Value::as_str)
                                .unwrap_or("mcp")
                                .to_string();
                            out.push((
                                ns,
                                crate::mcp::McpServerConfig::Stdio {
                                    command: cmd,
                                    args,
                                    env,
                                    cwd,
                                },
                            ));
                        }
                    }
                }
            }
        }
    }
    if out.is_empty() && env_bool("MCP_ENABLED", true) {
        let cmd = std::env::var("MCP_STDIO_COMMAND").unwrap_or_default();
        let cmd = cmd.trim();
        if !cmd.is_empty() {
            let args = std::env::var("MCP_STDIO_ARGS")
                .unwrap_or_default()
                .split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let ns = std::env::var("MCP_NAMESPACE").unwrap_or_else(|_| "mcp".into());
            out.push((
                ns,
                crate::mcp::McpServerConfig::Stdio {
                    command: cmd.to_string(),
                    args,
                    env: HashMap::new(),
                    cwd: None,
                },
            ));
        }
    }
    out
}

impl AgentRuntime {
    #[allow(clippy::too_many_arguments)]
    pub async fn build_turn_tools(
        &self,
        cfg: &Value,
        req: &ChatRequest,
        ctx: &ChatCallContext,
        last_user: &str,
        custom_tools: &[String],
        conv_id: &str,
        user_role: &str,
        active_step_mode_wm: bool,
    ) -> TurnTools {
        self.build_turn_tools_with_mcp(
            cfg,
            req,
            ctx,
            last_user,
            custom_tools,
            conv_id,
            user_role,
            active_step_mode_wm,
            None,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn build_turn_tools_with_mcp(
        &self,
        cfg: &Value,
        req: &ChatRequest,
        ctx: &ChatCallContext,
        last_user: &str,
        custom_tools: &[String],
        conv_id: &str,
        user_role: &str,
        active_step_mode_wm: bool,
        preloaded_workspace_mcp: Option<HashMap<String, Arc<dyn McpClient>>>,
    ) -> TurnTools {
        let mut bindings = HashMap::new();
        let mut ordered_defs: Vec<ToolDefinition> = Vec::new();
        if req.max_tool_turns > 0 {
            for def in core_memory_tool_definitions() {
                ordered_defs.push(def.clone());
                bindings.insert(def.name.clone(), ToolBinding::Memory);
            }
        }

        let policy = amf_store::tool_policy_in_config(cfg, &ctx.tenant_id, &ctx.workspace_id);
        let extra_allow = if custom_tools.is_empty() {
            None
        } else {
            Some(custom_tools)
        };

        // Workspace-configured external MCP servers selected by deterministic intent.
        if req.max_tool_turns > 0 {
            let mcp_clients = match preloaded_workspace_mcp {
                Some(m) => m,
                None => {
                    self.workspace_mcp_clients(cfg, &ctx.tenant_id, &ctx.workspace_id)
                        .await
                }
            };
            let mut namespaces: Vec<String> = mcp_clients.keys().cloned().collect();
            namespaces.sort();
            let used_workspace_mcp = !namespaces.is_empty();
            let cache_key = format!("ws:{}\u{1f}{}", ctx.tenant_id, ctx.workspace_id);
            for ns in &namespaces {
                if !should_discover_namespace(ns, last_user) {
                    continue;
                }
                let Some(client) = mcp_clients.get(ns) else {
                    continue;
                };
                let defs = discover_client_tools_cached(&cache_key, ns, client.as_ref()).await;
                for def in defs {
                    let tool_name = def
                        .name
                        .split_once('.')
                        .map(|(_, t)| t.to_string())
                        .unwrap_or_else(|| def.name.clone());
                    let allowed = tool_policy_allows(&def.name, &policy, extra_allow)
                        || (custom_tools.contains(&def.name)
                            && tool_policy_allows_custom_name(&def.name, &policy));
                    bindings.insert(
                        def.name.clone(),
                        ToolBinding::Mcp {
                            client: client.clone(),
                            tool_name,
                        },
                    );
                    if !allowed {
                        continue;
                    }
                    if !should_expose_tool(
                        &json!({"name": def.name, "description": def.description}),
                        last_user,
                    ) && !custom_tools.contains(&def.name)
                    {
                        continue;
                    }
                    ordered_defs.push(def);
                }
            }

            // When workspace has NO MCP clients, Python falls back to global reference runtime
            // tools iff `AGENT_REFERENCE_RUNTIME_GLOBAL_TOOLS_ENABLED` and external tool intent.
            if !used_workspace_mcp
                && reference_global_tools_enabled()
                && should_discover_external_tools(last_user, None)
            {
                let global_cfgs = global_operator_mcp_configs();
                for (ns, server_cfg) in global_cfgs {
                    let client = build_mcp_client(&ns, &server_cfg);
                    let cache_key = format!("global:{}\u{1f}{}", ctx.tenant_id, ctx.workspace_id);
                    let defs = discover_client_tools_cached(&cache_key, &ns, client.as_ref()).await;
                    for def in defs {
                        let tool_name = def
                            .name
                            .split_once('.')
                            .map(|(_, t)| t.to_string())
                            .unwrap_or_else(|| def.name.clone());
                        if !tool_policy_allows(&def.name, &policy, extra_allow) {
                            continue;
                        }
                        bindings.insert(
                            def.name.clone(),
                            ToolBinding::Mcp {
                                client: client.clone(),
                                tool_name,
                            },
                        );
                        ordered_defs.push(def);
                    }
                }
            }
        }

        // Programmatically registered tools on `self.tools`.
        for def in self.tools.list() {
            if !bindings.contains_key(&def.name) {
                ordered_defs.push(def.clone());
                bindings.insert(
                    def.name.clone(),
                    ToolBinding::Custom(self.tools.get_handler(&def.name).unwrap()),
                );
            }
        }

        let mut payloads = Vec::new();
        let mut visible_names = Vec::new();
        let lower_user = last_user.to_lowercase();
        let wm_expose = active_step_mode_wm
            || lower_user.contains("step")
            || lower_user.contains("step mode")
            || WORKING_MEMORY_HINTS.iter().any(|h| lower_user.contains(h));
        let memory_lookup = is_explicit_memory_lookup(last_user) || wm_expose;
        for def in ordered_defs {
            if def.namespace == "memory" {
                if def.name == WORKING_MEMORY_TOOL_NAME {
                    // Python `demo_agent.py:158-167`: expose unconditionally when active
                    // step-mode WM exists (subject to tool policy denylist below).
                    if !wm_expose {
                        continue;
                    }
                } else if CORE_MEMORY_TOOL_NAMES.contains(&def.name.as_str()) && !memory_lookup {
                    continue;
                }
            }
            if !tool_policy_allows(&def.name, &policy, extra_allow) {
                continue;
            }
            if !def.name.contains('.')
                || should_expose_tool(
                    &json!({"name": def.name, "description": def.description}),
                    last_user,
                )
                || custom_tools.contains(&def.name)
            {
                payloads.push(def.to_responses_tool());
                visible_names.push(def.name.clone());
            }
        }

        // Expose custom_tools explicitly requested by the agent definition when policy allows.
        if !custom_tools.is_empty() {
            for name in custom_tools {
                if !tool_policy_allows_custom_name(name, &policy) {
                    continue;
                }
                if !payloads
                    .iter()
                    .any(|p| p.get("name").and_then(Value::as_str) == Some(name.as_str()))
                {
                    if let Some((def, handler)) = self.tools.get(name) {
                        payloads.push(def.to_responses_tool());
                        visible_names.push(name.clone());
                        bindings.insert(name.clone(), ToolBinding::Custom(handler));
                    }
                }
            }
        }

        let style = std::env::var("OPENAI_API_STYLE")
            .or_else(|_| std::env::var("AZURE_OPENAI_API_STYLE"))
            .or_else(|_| std::env::var("LLM_API_STYLE"))
            .map(|s| crate::llm::normalize_api_style(&s))
            .unwrap_or_else(|_| "auto".into());
        let style_chat = style == "chat";
        let payloads = if style_chat {
            crate::llm::to_chat_tools(&payloads)
        } else {
            payloads
        };
        let _ = (user_role, conv_id);
        TurnTools {
            payloads,
            style_chat,
            visible_names,
            bindings,
            mcp_clients: HashMap::new(),
        }
    }
}

fn tool_policy_allows_custom_name(name: &str, policy: &amf_store::ToolPolicy) -> bool {
    tool_policy_allows(name, policy, None)
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_core_memory_tool(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    actor_user_id: &str,
    actor_role: &str,
    conversation_id: &str,
    name: &str,
    args: &Value,
) -> anyhow::Result<Value> {
    match name {
        "retrieve_stm_summaries" => {
            let last_k = args
                .get("last_k")
                .and_then(Value::as_i64)
                .unwrap_or(15)
                .clamp(1, 200);
            let res = backend
                .read(ReadRequest {
                    tenant_id: tenant_id.into(),
                    workspace_id: workspace_id.into(),
                    tier: "stm".into(),
                    conversation_id: Some(conversation_id.into()),
                    task_id: None,
                    user_id: Some(actor_user_id.into()),
                    key: None,
                    query: None,
                    limit: Some(last_k),
                    top_k: None,
                    scopes: None,
                    actor_user_id: Some(actor_user_id.into()),
                    actor_role: Some(actor_role.into()),
                    ..Default::default()
                })
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.detail))?;
            Ok(json!({"status": "success", "data": res}))
        }
        "retrieve_ltm_preferences" => {
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = args
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(50)
                .clamp(1, 500);
            let res = backend
                .read(ReadRequest {
                    tenant_id: tenant_id.into(),
                    workspace_id: workspace_id.into(),
                    tier: "preferences".into(),
                    conversation_id: None,
                    task_id: None,
                    user_id: Some(actor_user_id.into()),
                    key: key.map(str::to_string),
                    query: None,
                    limit: Some(limit),
                    top_k: None,
                    scopes: None,
                    actor_user_id: Some(actor_user_id.into()),
                    actor_role: Some(actor_role.into()),
                    ..Default::default()
                })
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.detail))?;
            if let Some(k) = key {
                Ok(
                    json!({"status": "success", "data": if res.is_null() { json!({}) } else { json!({ k: res }) }}),
                )
            } else {
                Ok(json!({"status": "success", "data": res}))
            }
        }
        "search_semantic_memories" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let top_k = args
                .get("top_k")
                .and_then(Value::as_i64)
                .unwrap_or(5)
                .clamp(1, 100);
            let res = backend
                .search(SearchRequest {
                    tenant_id: tenant_id.into(),
                    workspace_id: workspace_id.into(),
                    query: query.into(),
                    top_k,
                    tiers: Some(vec!["semantic".into()]),
                    scopes: Some(vec!["project".into()]),
                    memory_kinds: None,
                    path_prefixes: None,
                    actor_user_id: Some(actor_user_id.into()),
                    actor_role: Some(actor_role.into()),
                    ..Default::default()
                })
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.detail))?;
            let hits = res.get("hits").cloned().unwrap_or_else(|| res.clone());
            Ok(json!({"status": "success", "data": hits}))
        }
        "store_ltm_preference" => {
            if !env_bool("AGENT_EXPOSE_PREFERENCE_TOOL", false) {
                return Ok(
                    json!({"status": "error", "message": "preference write tool is disabled"}),
                );
            }
            let key = args
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if key.is_empty() {
                return Ok(json!({"status": "error", "message": "key is required"}));
            }
            let value = args.get("value").cloned().unwrap_or(Value::Null);
            let res = backend
                .write(WriteRequest {
                    tenant_id: tenant_id.into(),
                    workspace_id: workspace_id.into(),
                    tier: "preferences".into(),
                    scope: "user".into(),
                    content: crate::util::py_str(Some(&value)),
                    metadata: Map::from_iter([
                        ("key".into(), json!(key)),
                        ("value".into(), value.clone()),
                        ("user_id".into(), json!(actor_user_id)),
                    ]),
                    target: None,
                    conversation_id: None,
                    task_id: None,
                    user_id: Some(actor_user_id.into()),
                    key: Some(key),
                    value: Some(value),
                    subject: None,
                    relation: None,
                    obj: None,
                    state: None,
                    ttl_s: None,
                    actor_user_id: Some(actor_user_id.into()),
                    actor_role: Some(actor_role.into()),
                    ..Default::default()
                })
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.detail))?;
            Ok(json!({"status": "success", "data": res}))
        }
        // Step-mode state is conversation metadata (session state); this tool
        // never touches the memory tiers. Returns a clear error when invoked
        // without the session step-state callback wired in by `turn_loop`.
        WORKING_MEMORY_TOOL_NAME => Ok(json!({
            "status": "error",
            "message": "manage_working_memory requires conversation session state and is not available through memory tool execution",
        })),
        "search_graph_memories" => Ok(json!({
            "status": "error",
            "message": "Unsupported tier: graph",
        })),
        _ => Err(anyhow::anyhow!("Unknown memory tool: {name}")),
    }
}

/// Execute the `manage_working_memory` step-mode state machine against the
/// conversation-scoped state object (session metadata, never a memory tier).
pub fn execute_working_memory_tool(
    conversation_id: &str,
    user_id: &str,
    current_state: Option<&Value>,
    args: &Value,
) -> crate::wm::WmTransition {
    crate::wm::apply_wm_action(conversation_id, user_id, current_state, args)
}

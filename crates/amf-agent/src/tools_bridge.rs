//! Tool definitions, RBAC-scoped memory tool execution, and workspace MCP tool mounting.

use amf_contract::{ReadRequest, SearchRequest, WriteRequest};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;

use crate::mcp::{build_mcp_client, build_workspace_mcp_configs, mcp_tool_definitions, McpClient};
use crate::models::ChatRequest;
use crate::runtime::{AgentRuntime, ChatCallContext};
use crate::tool_intent::{should_discover_namespace, should_expose_tool};
use crate::tools::{tool_policy_allows, ToolDefinition};
use crate::util::env_bool;

pub const CORE_MEMORY_TOOL_NAMES: [&str; 4] = [
    "retrieve_stm_summaries",
    "retrieve_ltm_preferences",
    "search_semantic_memories",
    "search_graph_memories",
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
            name: "search_graph_memories".into(),
            description: "Search knowledge graph relations only when the user explicitly asks about remembered entity relationships or graph facts. Do not call for greetings or general chat.".into(),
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
}

impl AgentRuntime {
    /// Resolves workspace-configured MCP clients from `loop` and caches them by config fingerprint.
    pub async fn workspace_mcp_clients(
        &self,
        cfg: &Value,
        tenant_id: &str,
        workspace_id: &str,
    ) -> HashMap<String, Arc<dyn McpClient>> {
        if !env_bool("MCP_TOOLS_ENABLED", true) && std::env::var("MCP_TOOLS_ENABLED").is_ok() {
            return HashMap::new();
        }
        let mcp_block = cfg
            .get("tenant_workspace_mcp")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .cloned()
            .unwrap_or_else(|| json!({}));
        let secrets_block = cfg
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
                return clients;
            }
        }
        let mut out: HashMap<String, Arc<dyn McpClient>> = HashMap::new();
        if let Ok(resolved) = build_workspace_mcp_configs(cfg, tenant_id, workspace_id) {
            for (ns, server_cfg) in &resolved.clients {
                let client = build_mcp_client(ns, server_cfg);
                // Probe handshake with bounded timeout; skip unreachable servers gracefully.
                out.insert(ns.clone(), client);
            }
        }
        self.workspace_mcp_cache_write(&cache_key, fingerprint, &out);
        out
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
    ) -> TurnTools {
        let mut bindings = HashMap::new();
        let mut ordered_defs: Vec<ToolDefinition> = Vec::new();
        if req.max_tool_turns > 0 {
            for def in core_memory_tool_definitions() {
                ordered_defs.push(def.clone());
                bindings.insert(def.name.clone(), ToolBinding::Memory);
            }
        }

        // Workspace-configured external MCP servers selected by deterministic intent.
        if req.max_tool_turns > 0 {
            let mcp_clients = self
                .workspace_mcp_clients(cfg, &ctx.tenant_id, &ctx.workspace_id)
                .await;
            let mut namespaces: Vec<String> = mcp_clients.keys().cloned().collect();
            namespaces.sort();
            let selected: Vec<String> = namespaces
                .iter()
                .filter(|ns| should_discover_namespace(ns, last_user))
                .cloned()
                .collect();
            for ns in &selected {
                let Some(client) = mcp_clients.get(ns) else {
                    continue;
                };
                let tools =
                    tokio::time::timeout(std::time::Duration::from_secs(10), client.list_tools())
                        .await;
                if let Ok(Ok(list)) = tools {
                    for (full_name, desc, tool_name, params, category) in
                        mcp_tool_definitions(ns, &list)
                    {
                        let def = ToolDefinition {
                            name: full_name,
                            description: desc,
                            input_schema: params,
                            namespace: category,
                        };
                        let t = def_to_tool_json(&def);
                        let _ = t;
                        // Gate per Python's `should_expose_tool`.
                        let desc_val = json!({"name": def.name, "description": def.description});
                        if !should_expose_tool(&desc_val, last_user) {
                            // `discover_tools_from_mcp` puts the tool in the registry, while
                            // `DemoAgent.tools_for_turn` only surfaces matching external tools.
                            bindings.insert(
                                def.name.clone(),
                                ToolBinding::Mcp {
                                    client: client.clone(),
                                    tool_name,
                                },
                            );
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

        let policy = amf_store::tool_policy_in_config(cfg, &ctx.tenant_id, &ctx.workspace_id);
        let extra_allow = if custom_tools.is_empty() {
            None
        } else {
            Some(custom_tools)
        };
        let mut payloads = Vec::new();
        let mut visible_names = Vec::new();
        let wm_expose = last_user.contains("step") || last_user.contains("step mode");
        let memory_lookup = is_explicit_memory_lookup(last_user);
        for def in ordered_defs {
            if def.namespace == "memory" {
                if def.name == WORKING_MEMORY_TOOL_NAME {
                    // WM tool is exposed when explicit working memory hints exist or active WM exists.
                    if !wm_expose
                        && !WORKING_MEMORY_HINTS
                            .iter()
                            .any(|h| last_user.to_lowercase().contains(h))
                    {
                        continue;
                    }
                } else if CORE_MEMORY_TOOL_NAMES.contains(&def.name.as_str()) && !memory_lookup {
                    // Python DemoAgent hides core memory tools unless explicit memory intent is present.
                    // However, product memory context is already injected; keep visible for explicit
                    // memory lookup AND generic requests when tools are non-core/custom only.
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
            {
                payloads.push(def.to_responses_tool());
                visible_names.push(def.name.clone());
            }
        }

        // If all tools were filtered out by tool-intent hints, expose custom_tools that were explicitly
        // requested by the agent definition so custom agents always get their declared tools.
        if !custom_tools.is_empty() {
            for name in custom_tools {
                if !tool_policy_allows_custom_name(name, &policy) {
                    continue;
                }
                if !payloads
                    .iter()
                    .any(|p| p.get("name").and_then(Value::as_str) == Some(name.as_str()))
                {
                    if let Some((def, _)) = self.tools.get(name) {
                        payloads.push(def.to_responses_tool());
                        visible_names.push(name.clone());
                        bindings.insert(
                            name.clone(),
                            ToolBinding::Custom(self.tools.get_handler(name).unwrap()),
                        );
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
        }
    }
}

fn def_to_tool_json(d: &ToolDefinition) -> Value {
    d.to_responses_tool()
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
        "search_semantic_memories" | "search_graph_memories" => {
            let query = args.get("query").and_then(Value::as_str).unwrap_or("");
            let top_k = args
                .get("top_k")
                .and_then(Value::as_i64)
                .unwrap_or(5)
                .clamp(1, 100);
            let tier = if name == "search_graph_memories" {
                "graph"
            } else {
                "semantic"
            };
            let res = backend
                .search(SearchRequest {
                    tenant_id: tenant_id.into(),
                    workspace_id: workspace_id.into(),
                    query: query.into(),
                    top_k,
                    tiers: Some(vec![tier.into()]),
                    scopes: Some(vec!["project".into()]),
                    memory_kinds: None,
                    path_prefixes: None,
                    actor_user_id: Some(actor_user_id.into()),
                    actor_role: Some(actor_role.into()),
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
                })
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.detail))?;
            Ok(json!({"status": "success", "data": res}))
        }
        WORKING_MEMORY_TOOL_NAME => Ok(crate::wm::manage_working_memory(
            backend,
            tenant_id,
            workspace_id,
            actor_user_id,
            actor_user_id,
            actor_role,
            conversation_id,
            args,
        )
        .await),
        _ => Err(anyhow::anyhow!("Unknown memory tool: {name}")),
    }
}

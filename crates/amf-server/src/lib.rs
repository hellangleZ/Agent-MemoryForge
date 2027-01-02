use axum::middleware::Next;
use axum::{
    body::Bytes,
    extract::State,
    http::{header, StatusCode},
    middleware,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use reqwest::Method;
use serde_json::{json, Map, Value};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

const TIERS: [&str; 3] = ["preferences", "semantic", "stm"];

/// Identity values injected into tool arguments when omitted by the caller.
#[derive(Debug, Clone, Default)]
pub struct McpIdentity {
    pub conversation_id: Option<String>,
    pub user_id: Option<String>,
    pub workspace_id: Option<String>,
    pub tenant_id: Option<String>,
}

impl McpIdentity {
    pub fn from_env() -> Self {
        fn non_empty(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        Self {
            conversation_id: non_empty("MEMORY_CONVERSATION_ID"),
            user_id: non_empty("MEMORY_USER_ID"),
            workspace_id: non_empty("MEMORY_WORKSPACE_ID"),
            tenant_id: non_empty("MEMORY_TENANT_ID"),
        }
    }
}

/// Credentials for the upstream AMF gateway, read from environment variables only.
#[derive(Debug, Clone, Default)]
pub struct McpCredentials {
    pub service_key: Option<String>,
    pub jwt: Option<String>,
    pub workspace_id: Option<String>,
}

impl McpCredentials {
    pub fn from_env() -> Self {
        fn non_empty(name: &str) -> Option<String> {
            std::env::var(name)
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        }
        Self {
            service_key: non_empty("MEMORY_SERVICE_API_KEY"),
            jwt: non_empty("MEMORY_JWT_TOKEN"),
            workspace_id: non_empty("MEMORY_WORKSPACE_ID"),
        }
    }

    fn expect_credentials(&self) -> Result<(), String> {
        let has_key = self
            .service_key
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let has_jwt = self
            .jwt
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        if has_key || has_jwt {
            Ok(())
        } else {
            Err("MCP HTTP authentication is not configured".into())
        }
    }

    fn authorize_http(&self, headers: &header::HeaderMap) -> Result<(), &'static str> {
        let supplied = headers
            .get("x-agent-memory-service-key")
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(expected) = self
            .service_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let ok = supplied
                .map(|k| {
                    k.len() == expected.len() && k.as_bytes().ct_eq(expected.as_bytes()).into()
                })
                .unwrap_or(false);
            return if ok { Ok(()) } else { Err("Unauthorized") };
        }
        let expected_jwt = self.jwt.as_deref().map(str::trim).filter(|s| !s.is_empty());
        if let Some(expected) = expected_jwt {
            let token = headers
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|h| {
                    let mut parts = h.splitn(2, ' ');
                    let scheme = parts.next().unwrap_or("");
                    let token = parts.next().unwrap_or("").trim();
                    if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                        Some(token)
                    } else {
                        None
                    }
                });
            let ok = token
                .map(|t| {
                    t.len() == expected.len() && t.as_bytes().ct_eq(expected.as_bytes()).into()
                })
                .unwrap_or(false);
            return if ok { Ok(()) } else { Err("Unauthorized") };
        }
        Err("MCP HTTP authentication is not configured")
    }

    fn apply(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        if let Some(key) = self
            .service_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req = req.header("x-agent-memory-service-key", key);
        } else if let Some(token) = self.jwt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            req = req.bearer_auth(token);
        }
        if let Some(ws) = self
            .workspace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            req = req.header("x-workspace-id", ws);
        }
        req
    }
}

/// Shared MCP tool handler and gateway client used by both stdio and streamable HTTP.
///
/// Boundary: MCP is a memory/context adapter for coding-agent LLMs (Codex, Claude Code).
/// Final answer generation belongs to the client LLM. This server never calls Muse,
/// `/api/query`, or any chat/completions endpoint; it only proxies the eight
/// `memory_*` tools to `/v1/memory/*` routes.
pub struct McpServer {
    gateway_url: String,
    client: reqwest::Client,
    identity: McpIdentity,
    credentials: McpCredentials,
}

impl McpServer {
    pub fn new(gateway_url: String) -> anyhow::Result<Self> {
        Ok(Self {
            gateway_url: gateway_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()?,
            identity: McpIdentity::from_env(),
            credentials: McpCredentials::from_env(),
        })
    }

    pub fn with_identity_and_credentials(
        gateway_url: String,
        identity: McpIdentity,
        credentials: McpCredentials,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            gateway_url: gateway_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(30))
                .build()?,
            identity,
            credentials,
        })
    }

    pub fn tool_definitions() -> Value {
        json!([
            tool_def(
                "memory_context",
                "Build scoped memory context for a query from the 3 canonical tiers: `preferences` (cache-stable key->JSON value block returned as `stable_prefix`), `semantic` (query-ranked text facts/constraints/decisions/contracts in `dynamic_context`), and `stm` (chronological conversation summary chunks in `dynamic_context`). Supports bitemporal filters `as_of`/`valid_at`/`include_superseded` and `exclude_recent_turns` for STM non-overlap.",
                json!({
                    "query": str_prop("Your task or question. Memory carries preferences and decisions. Cite document evidence separately."),
                    "source": {"type":"string","enum":["auto","memory","documents","both"],"description":"Default auto. Memory never traverses a graph."},
                    "budget_ms": int_prop("Total budget for both evidence sources"),
                    "require_documents": {"type":"boolean","description":"Require complete document evidence for this task"},
                    "conversation_id": str_prop("Conversation scope (defaults to MEMORY_CONVERSATION_ID); STM summaries are scoped to it"),
                    "task_id": str_prop("Optional legacy metadata tag (accepted for compatibility; the wm memory tier was removed)"),
                    "user_id": str_prop("User scope (defaults to MEMORY_USER_ID)"),
                    "max_chars": int_prop("Maximum characters in returned context"),
                    "top_k": int_prop("Maximum number of retrieved semantic items"),
                    "tiers": tiers_array_prop(),
                    "scopes": string_array_prop("Scopes to include"),
                    "memory_kinds": string_array_prop("Memory kinds to include"),
                    "path_prefixes": string_array_prop("Path prefixes to include"),
                    "include_preferences": {"type": "boolean", "description": "Include the preferences lane in stable_prefix"},
                    "include_semantic": {"type": "boolean", "description": "Include the semantic lane in dynamic_context"},
                    "include_stm": {"type": "boolean", "description": "Include the STM conversation summary lane in dynamic_context"},
                    "exclude_recent_turns": int_prop("For STM: keep only summaries covering turns at or before (latest turn - N) so the model's recent window does not duplicate them"),
                    "as_of": timestamp_prop("Record-time point-in-time filter (recorded_at <= as_of); ISO-8601 string or epoch seconds"),
                    "valid_at": timestamp_prop("Event/valid-time filter (occurred_* and valid_from/valid_until window); ISO-8601 string or epoch seconds"),
                    "include_superseded": {"type": "boolean", "description": "Include superseded entries in results"},
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!(["query"])
            ),
            tool_def(
                "memory_write",
                "Write a memory entry to one of the 3 canonical tiers. `preferences`: key->native JSON value (key/value or data {key, value, valid_from, valid_until}); `semantic`: text fact/constraint/decision/contract with optional category/tags/importance and a relationship {subject, relation, object}; `stm`: conversation summary chunk with summary/covers_from_turn/covers_to_turn.",
                json!({
                    "tier": tier_prop(),
                    "content": str_prop("Text content to store (fallback when data is not supplied)"),
                    "idempotency_key": str_prop("Stable ID for retries of the same write"),
                    "fact_key": str_prop("Key for a single-valued shared decision"),
                    "expected_entry_id": str_prop("Exact entry version to correct"),
                    "source_event_id": str_prop("Original event for provenance and forgetting"),
                    "derived_from": string_array_prop("Entry IDs this item was derived from"),
                    "scope": str_prop("Memory scope (e.g. project, user)"),
                    "key": str_prop("Preference key (preferences tier)"),
                    "value": {"description": "Preference value as native JSON (string, number, boolean, object, or array)"},
                    "data": {"description": "Canonical per-tier JSON payload (object or string; alias `json`): preferences {key,value,valid_from,valid_until}, semantic {text,category,tags,importance,relationship,occurred_at,valid_from,valid_until,supersedes}, stm {summary,content,covers_from_turn,covers_to_turn,round_id,key_points,occurred_at,occurred_from,occurred_to}. Nullable time fields inside take precedence over top-level fields."},
                    "metadata": {"type": "object"},
                    "category": str_prop("Semantic category: fact | decision | constraint | contract"),
                    "tags": string_array_prop("Semantic tags"),
                    "importance": {"type": "number", "description": "Semantic importance in [0, 1]"},
                    "relationship": {"type": "object", "description": "Semantic relationship {subject, relation, object, ...}"},
                    "occurred_at": timestamp_prop("Event time (ISO-8601 string or epoch seconds); semantic facts and stm summary end time"),
                    "occurred_from": timestamp_prop("Event window start (stm chunks); ISO-8601 string or epoch seconds"),
                    "occurred_to": timestamp_prop("Event window end (stm chunks); ISO-8601 string or epoch seconds"),
                    "valid_from": timestamp_prop("Validity window start (preferences/semantic); ISO-8601 string or epoch seconds"),
                    "valid_until": timestamp_prop("Validity window end (preferences/semantic); ISO-8601 string or epoch seconds"),
                    "expires_at": timestamp_prop("Hard expiry time (ISO-8601 string or epoch seconds); expired entries are hidden from reads/searches"),
                    "supersedes": string_array_prop("Entry ids this write supersedes"),
                    "auto_supersede": {"type": "boolean", "description": "Automatically supersede prior single-valued semantic relationship entries (hosted_in, deployed_in, reports_to, belongs_to)"},
                    "subject": str_prop("Legacy relation triple subject (semantic tier; folded into metadata.subject)"),
                    "relation": str_prop("Legacy relation triple predicate (semantic tier; folded into metadata.relation)"),
                    "obj": str_prop("Legacy relation triple object (semantic tier; folded into metadata.obj)"),
                    "covers_from_turn": int_prop("STM chunk: first conversation turn covered"),
                    "covers_to_turn": int_prop("STM chunk: last conversation turn covered"),
                    "round_id": str_prop("STM chunk: round/conversation-round identifier"),
                    "conversation_id": str_prop("Conversation scope (stm)"),
                    "task_id": str_prop("Optional legacy metadata tag (accepted for compatibility; the wm memory tier was removed)"),
                    "user_id": str_prop("User scope (private tier owner)"),
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!(["tier", "content"])
            ),
            tool_def(
                "memory_search",
                "Search memories across the 3 canonical tiers (preferences, semantic, stm) and scopes. Supports bitemporal `as_of`/`valid_at`/`include_superseded` filters and semantic relationship filters `entity`/`relation`.",
                json!({
                    "query": str_prop("Search query"),
                    "top_k": int_prop("Maximum results"),
                    "tiers": tiers_array_prop(),
                    "scopes": string_array_prop("Scopes to search"),
                    "memory_kinds": string_array_prop("Memory kinds to search"),
                    "path_prefixes": string_array_prop("Path prefixes to search"),
                    "as_of": timestamp_prop("Record-time point-in-time filter (recorded_at <= as_of); ISO-8601 string or epoch seconds"),
                    "valid_at": timestamp_prop("Event/valid-time filter (occurred_* and valid_from/valid_until window); ISO-8601 string or epoch seconds"),
                    "include_superseded": {"type": "boolean", "description": "Include superseded entries in hits"},
                    "entity": str_prop("Filter semantic hits whose relationship subject or object equals this entity (ASCII case-insensitive)"),
                    "relation": str_prop("Filter semantic hits whose relationship relation equals this predicate"),
                    "conversation_id": str_prop("Conversation filter"),
                    "task_id": str_prop("Optional legacy metadata tag filter (accepted for compatibility; the wm memory tier was removed)"),
                    "user_id": str_prop("User filter"),
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!(["query"])
            ),
            tool_def(
                "memory_read",
                "Read entries from one of the 3 canonical tiers: `preferences` (key->JSON map), `semantic` (text facts with optional bitemporal as_of/valid_at/include_superseded filters), or `stm` (conversation summary chunks with optional exclude_recent_turns non-overlap).",
                json!({
                    "tier": tier_prop(),
                    "query": str_prop("Optional query"),
                    "key": str_prop("Optional preference key"),
                    "scopes": string_array_prop("Scopes to read"),
                    "limit": int_prop("Item cap for the tier"),
                    "top_k": int_prop("Maximum results"),
                    "exclude_recent_turns": int_prop("STM: keep only summaries covering turns at or before (latest turn - N)"),
                    "as_of": timestamp_prop("Record-time point-in-time filter (recorded_at <= as_of); ISO-8601 string or epoch seconds"),
                    "valid_at": timestamp_prop("Event/valid-time filter (occurred_* and valid_from/valid_until window); ISO-8601 string or epoch seconds"),
                    "include_superseded": {"type": "boolean", "description": "Include superseded entries"},
                    "conversation_id": str_prop("Conversation scope (stm)"),
                    "task_id": str_prop("Optional legacy metadata tag (accepted for compatibility; the wm memory tier was removed)"),
                    "user_id": str_prop("User scope"),
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!(["tier"])
            ),
            tool_def(
                "memory_get",
                "Read a file-backed memory by path and optional line range",
                json!({
                    "path": str_prop("Memory path"),
                    "start_line": int_prop("1-based start line"),
                    "max_lines": int_prop("Maximum lines to return"),
                    "user_id": str_prop("User filter"),
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!(["path"])
            ),
            tool_def(
                "memory_delete",
                "Delete memory entries by path (optionally one preference key) or by entry id",
                json!({
                    "path": str_prop("Memory path (may be empty when entry_id is supplied)"),
                    "key": str_prop("Memory key"),
                    "entry_id": str_prop("Single entry id to delete"),
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!([])
            ),
            tool_def(
                "memory_stats",
                "Return memory store statistics for the scoped workspace",
                json!({
                    "tenant_id": str_prop("Tenant ID"),
                    "workspace_id": str_prop("Workspace ID"),
                }),
                json!([])
            ),
            tool_def(
                "memory_status",
                "Return gateway and memory backend status (takes no arguments)",
                json!({}),
                json!([])
            )
        ])
    }

    /// Dispatch a single JSON-RPC 2.0 message. Returns `None` for notifications.
    pub async fn handle_message(&self, msg: &Value) -> Option<Value> {
        if !msg.is_object() || msg.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            return Some(rpc_error(id, -32600, "Invalid Request", None));
        }
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        match method {
            "initialize" => id.map(|id| {
                rpc_result(
                    id,
                    json!({
                        "protocolVersion": MCP_PROTOCOL_VERSION,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "amf-memory", "version": env!("CARGO_PKG_VERSION")}
                    }),
                )
            }),
            "ping" => id.map(|id| rpc_result(id, json!({}))),
            "tools/list" => id.map(|id| rpc_result(id, json!({"tools": Self::tool_definitions()}))),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let args = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                if !args.is_object() {
                    return id.map(|id| {
                        rpc_result(id, tool_error_payload("arguments must be a JSON object"))
                    });
                }
                match self
                    .call_tool(name, args.as_object().unwrap().clone())
                    .await
                {
                    Ok(result) => id.map(|id| rpc_result(id, result)),
                    Err(validation_msg) => {
                        id.map(|id| rpc_result(id, tool_error_payload(&validation_msg)))
                    }
                }
            }
            "notifications/initialized" | "notifications/cancelled" => None,
            _ => id.map(|id| rpc_error(id, -32601, "Method not found", None)),
        }
    }

    /// Execute an AMF tool. The `Err` arm carries a client-facing validation message.
    pub async fn call_tool(
        &self,
        name: &str,
        mut args: Map<String, Value>,
    ) -> Result<Value, String> {
        let route = match name {
            "memory_context" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/context",
            },
            "memory_write" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/write",
            },
            "memory_search" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/search",
            },
            "memory_read" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/read",
            },
            "memory_get" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/get",
            },
            "memory_delete" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/delete",
            },
            "memory_stats" => ToolRoute {
                method: Method::POST,
                path: "/v1/memory/stats",
            },
            "memory_status" => ToolRoute {
                method: Method::GET,
                path: "/v1/memory/status",
            },
            _ => return Err(format!("unsupported tool {name}")),
        };

        self.inject_identity(&mut args);
        if name == "memory_write" && args.get("scope").map(|v| v.is_null()).unwrap_or(true) {
            args.insert("scope".into(), Value::String("project".into()));
        }
        // `json` is the documented alias for `data` on writes; normalize to the canonical key.
        if name == "memory_write" && !args.contains_key("data") {
            if let Some(j) = args.remove("json") {
                args.insert("data".into(), j);
            }
        }
        validate_args(name, &args)?;
        // All validated arguments (including 3-tier canonical fields such as `data`, `entity`,
        // `exclude_recent_turns`, `as_of`, `valid_at`, ...) are forwarded verbatim to the gateway.
        let args_value = Value::Object(args);

        let url = format!("{}{}", self.gateway_url, route.path);
        let mut req = if route.method == Method::GET {
            self.client.request(Method::GET, url)
        } else {
            self.client.post(url).json(&args_value)
        };
        req = self.credentials.apply(req);

        let resp = req
            .send()
            .await
            .map_err(|e| format!("gateway request failed: {e}"))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("failed to read gateway response: {e}"))?;
        let parsed: Value = serde_json::from_str(&body).unwrap_or_else(|_| json!(body));

        if !status.is_success() {
            // Preserve upstream JSON error faithfully in MCP tool result content.
            return Ok(json!({
                "content": [{"type": "text", "text": serde_json::to_string(&parsed).unwrap_or_else(|_| body.clone())}],
                "structuredContent": {
                    "http_status": status.as_u16(),
                    "error": parsed
                },
                "isError": true
            }));
        }

        let text = serde_json::to_string(&parsed).unwrap_or(body);
        Ok(json!({
            "content": [{"type": "text", "text": text}],
            "structuredContent": parsed,
            "isError": false
        }))
    }

    fn inject_identity(&self, args: &mut Map<String, Value>) {
        fn inject_field(args: &mut Map<String, Value>, key: &str, val: &Option<String>) {
            if let Some(v) = val.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                if !args.contains_key(key) {
                    args.insert(key.to_string(), Value::String(v.to_string()));
                }
            }
        }
        inject_field(args, "conversation_id", &self.identity.conversation_id);
        inject_field(args, "user_id", &self.identity.user_id);
        inject_field(args, "workspace_id", &self.identity.workspace_id);
        inject_field(args, "tenant_id", &self.identity.tenant_id);
    }
}

struct ToolRoute {
    method: Method,
    path: &'static str,
}

/// Backwards-compatible stdio entry point retained for callers of the original helper.
pub async fn run_stdio_mcp(
    gateway_url: String,
    service_key: Option<String>,
    jwt: Option<String>,
) -> anyhow::Result<()> {
    let identity = McpIdentity::from_env();
    let mut credentials = McpCredentials::from_env();
    if service_key.is_some() {
        credentials.service_key = service_key;
    }
    if jwt.is_some() {
        credentials.jwt = jwt;
    }
    if identity.workspace_id.is_some() && credentials.workspace_id.is_none() {
        credentials.workspace_id = identity.workspace_id.clone();
    }
    let server = Arc::new(McpServer::with_identity_and_credentials(
        gateway_url,
        identity,
        credentials,
    )?);
    serve_stdio_io(server, tokio::io::stdin(), tokio::io::stdout()).await
}

/// Serve newline-delimited JSON-RPC 2.0 over generic async reader/writer (used by tests and stdin/stdout).
pub async fn serve_stdio_io<R, W>(
    server: Arc<McpServer>,
    reader: R,
    mut writer: W,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        let reply = match serde_json::from_str::<Value>(&line) {
            Ok(msg) => server.handle_message(&msg).await,
            Err(e) => Some(rpc_error(
                Value::Null,
                -32700,
                "Parse error",
                Some(json!({"message": e.to_string()})),
            )),
        };
        if let Some(reply) = reply {
            let mut bytes = serde_json::to_vec(&reply)?;
            bytes.push(b'\n');
            writer.write_all(&bytes).await?;
            writer.flush().await?;
        }
    }
    Ok(())
}

/// Build an authenticated axum router for a minimal streamable HTTP MCP endpoint.
pub fn streamable_http_router(server: Arc<McpServer>) -> Router {
    Router::new()
        .route("/mcp", post(mcp_http_post).get(mcp_http_get))
        .layer(middleware::from_fn_with_state(server.clone(), mcp_auth_mw))
        .with_state(server)
}

async fn mcp_auth_mw(
    State(server): State<Arc<McpServer>>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    match server.credentials.expect_credentials() {
        Ok(()) => match server.credentials.authorize_http(req.headers()) {
            Ok(()) => next.run(req).await,
            Err(detail) => {
                (StatusCode::UNAUTHORIZED, Json(json!({"detail": detail}))).into_response()
            }
        },
        Err(detail) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": detail})),
        )
            .into_response(),
    }
}

async fn mcp_http_get() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Json(json!({"error": "MCP streamable HTTP endpoint accepts JSON-RPC via POST"})),
    )
        .into_response()
}

async fn mcp_http_post(State(server): State<Arc<McpServer>>, body: Bytes) -> Response {
    let msg: Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            let reply = rpc_error(
                Value::Null,
                -32700,
                "Parse error",
                Some(json!({"message": e.to_string()})),
            );
            return (StatusCode::BAD_REQUEST, Json(reply)).into_response();
        }
    };
    if msg.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    match server.handle_message(&msg).await {
        Some(reply) => ([(header::CONTENT_TYPE, "application/json")], Json(reply)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

pub async fn run_streamable_http_mcp(
    server: Arc<McpServer>,
    listen_addr: &str,
) -> anyhow::Result<()> {
    server
        .credentials
        .expect_credentials()
        .map_err(|e| anyhow::anyhow!(e))?;
    let listener = tokio::net::TcpListener::bind(listen_addr).await?;
    tracing::info!(addr = %listener.local_addr()?, "MCP streamable HTTP server listening");
    axum::serve(listener, streamable_http_router(server)).await?;
    Ok(())
}

fn rpc_result(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({"code": code, "message": message});
    if let Some(d) = data {
        error["data"] = d;
    }
    json!({"jsonrpc": "2.0", "id": id, "error": error})
}

fn tool_error_payload(message: &str) -> Value {
    json!({
        "content": [{"type": "text", "text": message}],
        "isError": true
    })
}

fn tool_def(name: &str, description: &str, properties: Value, required: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": true
        }
    })
}

fn str_prop(desc: &str) -> Value {
    json!({"type": "string", "description": desc})
}

fn int_prop(desc: &str) -> Value {
    json!({"type": "integer", "description": desc})
}

/// ISO-8601 string or epoch (seconds) integer accepted by `as_of`/`valid_at` and write timestamps.
fn timestamp_prop(desc: &str) -> Value {
    json!({"type": ["string", "integer"], "description": desc})
}

fn tier_prop() -> Value {
    json!({"type": "string", "enum": TIERS})
}

fn tiers_array_prop() -> Value {
    json!({"type": "array", "items": tier_prop()})
}

fn string_array_prop(desc: &str) -> Value {
    json!({"type": "array", "items": {"type": "string"}, "description": desc})
}

fn validate_args(name: &str, args: &Map<String, Value>) -> Result<(), String> {
    let required_strings: &[&str] = match name {
        "memory_context" | "memory_search" => &["query"],
        "memory_write" => &["tier", "content"],
        "memory_read" => &["tier"],
        "memory_get" => &["path"],
        "memory_delete" | "memory_stats" | "memory_status" => &[],
        _ => return Err(format!("unsupported tool {name}")),
    };
    for key in required_strings {
        match args.get(*key).and_then(Value::as_str) {
            Some(s) if !s.trim().is_empty() => {}
            _ => return Err(format!("missing or invalid required string field `{key}`")),
        }
    }

    if let Some(tier) = args.get("tier") {
        validate_tier(tier, "tier")?;
    }
    if let Some(tiers) = args.get("tiers") {
        let arr = tiers
            .as_array()
            .ok_or_else(|| "`tiers` must be an array of tier strings".to_string())?;
        for item in arr {
            validate_tier(item, "tiers")?;
        }
    }
    for key in ["scopes", "memory_kinds", "path_prefixes"] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            let arr = v
                .as_array()
                .ok_or_else(|| format!("`{key}` must be an array of strings"))?;
            if arr.iter().any(|item| !item.is_string()) {
                return Err(format!("`{key}` must contain only strings"));
            }
        }
    }
    for key in [
        "top_k",
        "limit",
        "max_chars",
        "start_line",
        "max_lines",
        "scope",
        "key",
        "entry_id",
        "path",
        "subject",
        "relation",
        "obj",
        "tenant_id",
        "workspace_id",
        "conversation_id",
        "task_id",
        "user_id",
        "entity",
        "relation",
        "covers_from_turn",
        "covers_to_turn",
        "round_id",
        "category",
    ] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            let ok = match key {
                "top_k" | "limit" | "max_chars" | "max_lines" => {
                    v.as_i64().map(|n| n >= 0).unwrap_or(false)
                }
                "start_line" => v.as_i64().map(|n| n >= 1).unwrap_or(false),
                "exclude_recent_turns" => v.as_i64().map(|n| n >= 0).unwrap_or(false),
                "covers_from_turn" | "covers_to_turn" => v.as_i64().is_some(),
                _ => v.is_string(),
            };
            if !ok {
                return Err(format!("invalid type for field `{key}`"));
            }
        }
    }
    if let Some(v) = args.get("include_superseded").filter(|v| !v.is_null()) {
        if !v.is_boolean() {
            return Err("invalid type for field `include_superseded`".into());
        }
    }
    if let Some(v) = args.get("auto_supersede").filter(|v| !v.is_null()) {
        if !v.is_boolean() {
            return Err("invalid type for field `auto_supersede`".into());
        }
    }
    if let Some(v) = args.get("supersedes").filter(|v| !v.is_null()) {
        let ok = v
            .as_array()
            .is_some_and(|arr| arr.iter().all(Value::is_string));
        if !ok {
            return Err("`supersedes` must be an array of entry id strings".into());
        }
    }
    if let Some(v) = args.get("tags").filter(|v| !v.is_null()) {
        let ok = v
            .as_array()
            .is_some_and(|arr| arr.iter().all(Value::is_string));
        if !ok {
            return Err("`tags` must be an array of strings".into());
        }
    }
    if let Some(v) = args.get("importance").filter(|v| !v.is_null()) {
        if !v.is_number() {
            return Err("invalid type for field `importance`".into());
        }
    }
    if let Some(v) = args.get("relationship").filter(|v| !v.is_null()) {
        if !v.is_object() {
            return Err("`relationship` must be an object".into());
        }
    }
    for key in [
        "occurred_at",
        "occurred_from",
        "occurred_to",
        "valid_from",
        "valid_until",
        "expires_at",
        "as_of",
        "valid_at",
    ] {
        if let Some(v) = args.get(key).filter(|v| !v.is_null()) {
            let ok = v.is_string() || v.is_i64() || v.is_u64();
            if !ok {
                return Err(format!("invalid type for field `{key}`"));
            }
        }
    }
    if let Some(v) = args.get("data").filter(|v| !v.is_null()) {
        if !(v.is_object() || v.is_string()) {
            return Err("`data` must be an object or string".into());
        }
    }
    if name == "memory_write"
        && args
            .get("metadata")
            .is_some_and(|m| !m.is_object() && !m.is_null())
    {
        return Err("`metadata` must be an object".into());
    }
    Ok(())
}

fn validate_tier(v: &Value, field: &str) -> Result<(), String> {
    match v.as_str() {
        Some(s) if TIERS.contains(&s) => Ok(()),
        _ => Err(format!(
            "invalid tier in `{field}`: expected one of {}",
            TIERS.join("|")
        )),
    }
}

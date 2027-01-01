//! HTTP routes for `/v1/chat`, `/v1/chat/stream`, `/v1/runs`, `/v1/runs/{trace_id}`, and `/v1/agents`.
//!
//! Mirrors `agent_runtime.templates` (`core_routes.py`) contracts and error shapes.

use amf_agent::{
    should_discover_namespace, AgentRuntime, AgentRuntimeDeps, ChatCallContext, ChatMessage,
    ChatRequest, ChatStreamEvent, RunListItem, RunListResponse,
};

use amf_agent::models::{RunTraceResponse, TraceEvent, TraceResponse, TraceSpan};
use amf_store::{
    assert_workspace_access_in_config, resolve_portal_identity, AuditEvent, AuditQuery,
    MetricPoint, MetricQuery, ObsStore, PortalIdentity,
};
use axum::{
    extract::{Path, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use futures::{Stream, StreamExt};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
    future::Future,
    pin::Pin,
    sync::Arc,
};

#[derive(Clone)]
pub struct ChatHttpState {
    pub runtime: Arc<AgentRuntime>,
    pub obs: Arc<dyn ObsStore>,
    pub jwt_secret: String,
    pub jwt_alg: String,
    pub jwt_audience: String,
    pub applied_mcp: Arc<amf_contract::AppliedMcpRegistry>,
}

impl ChatHttpState {
    pub fn new(runtime: Arc<AgentRuntime>, obs: Arc<dyn ObsStore>) -> Self {
        Self::from_env(runtime, obs)
    }

    pub fn from_env(runtime: Arc<AgentRuntime>, obs: Arc<dyn ObsStore>) -> Self {
        Self {
            runtime,
            obs,
            jwt_secret: std::env::var("AUTH_JWT_SECRET").unwrap_or_else(|_| "dev-secret".into()),
            jwt_alg: std::env::var("AUTH_JWT_ALG").unwrap_or_else(|_| "HS256".into()),
            jwt_audience: std::env::var("AUTH_JWT_AUDIENCE").unwrap_or_else(|_| "portal".into()),
            applied_mcp: Arc::new(amf_contract::AppliedMcpRegistry::new()),
        }
    }
}

pub fn router(state: Arc<ChatHttpState>) -> Router<Arc<ChatHttpState>> {
    let _ = state;
    chat_router()
}

pub fn routes(state: Arc<ChatHttpState>) -> Router<Arc<ChatHttpState>> {
    router(state)
}

pub fn chat_router() -> Router<Arc<ChatHttpState>> {
    Router::new()
        .route("/v1/chat", post(chat_handler))
        .route("/v1/chat/stream", post(chat_stream_handler))
        .route("/v1/runs", get(list_runs_handler))
        .route("/v1/runs/{trace_id}", get(get_run_trace_handler))
        .route("/v1/agents", get(list_agents_handler))
}

fn error_json(status: StatusCode, detail: Value) -> Response {
    (status, Json(json!({"detail": detail}))).into_response()
}

async fn authenticate(
    state: &ChatHttpState,
    headers: &HeaderMap,
    require_workspace: bool,
) -> Result<(PortalIdentity, String, ChatCallContext), Response> {
    let id = resolve_portal_identity(
        headers,
        &state.jwt_secret,
        &state.jwt_alg,
        &state.jwt_audience,
        state.runtime.deps.auth_store.as_ref(),
    )
    .await
    .map_err(|e| error_json(StatusCode::UNAUTHORIZED, json!(e.message())))?;

    let ws_hdr = headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if require_workspace && ws_hdr.is_none() {
        return Err(error_json(
            StatusCode::BAD_REQUEST,
            json!("Missing x-workspace-id"),
        ));
    }
    let ws = ws_hdr.unwrap_or_else(|| "ws_default".into());
    let mut header_map = HashMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            header_map.insert(k.as_str().to_string(), s.to_string());
        }
    }
    let trace_id = headers
        .get("x-trace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let request_id = header_map.get("x-request-id").cloned();
    let role = id.role.clone();
    let call_ctx = ChatCallContext {
        tenant_id: id.tenant_id.clone(),
        workspace_id: ws.clone(),
        user_role: Some(role.clone()),
        actor_role: Some(role),
        trace_id,
        request_id,
        headers: header_map,
    };
    Ok((id, ws, call_ctx))
}

async fn assert_workspace_access_for(
    state: &ChatHttpState,
    id: &PortalIdentity,
    ws: &str,
    write: bool,
) -> Result<(), Response> {
    let cfg = state
        .runtime
        .deps
        .config_store
        .load()
        .await
        .unwrap_or_else(|_| json!({}));
    assert_workspace_access_in_config(&cfg, id, ws, write).map_err(|e| {
        error_json(
            StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::FORBIDDEN),
            json!(e.message()),
        )
    })
}

fn perr_item(kind: &str, loc: Vec<Value>, input: &Value) -> Value {
    perr_msg(
        kind,
        loc,
        input,
        match kind {
            "missing" => "Field required",
            "string_type" => "Input should be a valid string",
            "list_type" => "Input should be a valid list",
            "model_attributes_type" => {
                "Input should be a valid dictionary or object to extract fields from"
            }
            "literal_error" => "Input should be 'system', 'user', 'assistant' or 'tool'",
            "json_invalid" => "JSON decode error",
            _ => "Input is invalid",
        },
    )
}

fn perr_msg(kind: &str, loc: Vec<Value>, input: &Value, msg: &str) -> Value {
    let mut item = json!({"type": kind, "loc": loc, "msg": msg, "input": input});
    if kind == "literal_error" {
        item["ctx"] = json!({"expected": "'system', 'user', 'assistant' or 'tool'"});
    }
    item
}

/// Pydantic `ChatRequest` validation with exact field order and error shapes.
fn parse_chat_request_bytes(bytes: &[u8]) -> Result<ChatRequest, Response> {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(unprocessable_detail(json!([perr_item(
            "missing",
            vec![json!("body")],
            &Value::Null
        )])));
    }
    let value: Value = serde_json::from_slice(bytes).map_err(|e| {
        unprocessable_detail(json!([perr_msg(
            "json_invalid",
            vec![json!("body")],
            &Value::Null,
            &format!("JSON decode error: {e}"),
        )]))
    })?;
    if value.is_null() {
        return Err(unprocessable_detail(json!([perr_item(
            "missing",
            vec![json!("body")],
            &Value::Null
        )])));
    }
    let Some(obj) = value.as_object() else {
        return Err(unprocessable_detail(json!([perr_item(
            "model_attributes_type",
            vec![json!("body")],
            &value
        )])));
    };

    let mut errors: Vec<Value> = Vec::new();
    // Field order in `chat_models.ChatRequest`: `agent`, `user_id`, `conversation_id`, `messages`, ...
    if let Some(v) = obj.get("agent") {
        if !v.is_string() {
            errors.push(perr_item(
                "string_type",
                vec![json!("body"), json!("agent")],
                v,
            ));
        }
    }
    match obj.get("user_id") {
        None => errors.push(perr_item(
            "missing",
            vec![json!("body"), json!("user_id")],
            &value,
        )),
        Some(v) if !v.is_string() => errors.push(perr_item(
            "string_type",
            vec![json!("body"), json!("user_id")],
            v,
        )),
        _ => {}
    }
    if let Some(v) = obj.get("conversation_id") {
        if !v.is_null() && !v.is_string() {
            errors.push(perr_item(
                "string_type",
                vec![json!("body"), json!("conversation_id")],
                v,
            ));
        }
    }
    match obj.get("messages") {
        None => errors.push(perr_item(
            "missing",
            vec![json!("body"), json!("messages")],
            &value,
        )),
        Some(Value::Array(arr)) => {
            for (idx, m) in arr.iter().enumerate() {
                let loc = vec![json!("body"), json!("messages"), json!(idx)];
                let Some(mobj) = m.as_object() else {
                    errors.push(perr_item("model_attributes_type", loc, m));
                    continue;
                };
                match mobj.get("role") {
                    None => {
                        let mut l = loc.clone();
                        l.push(json!("role"));
                        errors.push(perr_item("missing", l, m));
                    }
                    Some(v) => {
                        let ok = v.as_str().map(ChatMessage::is_valid_role).unwrap_or(false);
                        if !ok {
                            let mut l = loc.clone();
                            l.push(json!("role"));
                            errors.push(perr_item("literal_error", l, v));
                        }
                    }
                }
                for (field, want_list_or_dict) in [
                    ("content", 0u8),
                    ("tool_call_id", 0),
                    ("tool_name", 0),
                    ("tool_arguments", 2),
                ] {
                    if let Some(v) = mobj.get(field) {
                        if v.is_null() {
                            continue;
                        }
                        let bad = if want_list_or_dict == 2 {
                            !v.is_object()
                        } else {
                            !v.is_string()
                        };
                        if bad {
                            let mut l = loc.clone();
                            l.push(json!(field));
                            errors.push(perr_item(
                                if want_list_or_dict == 2 {
                                    "dict_type"
                                } else {
                                    "string_type"
                                },
                                l,
                                v,
                            ));
                        }
                    }
                }
            }
        }
        Some(v) => errors.push(perr_item(
            "list_type",
            vec![json!("body"), json!("messages")],
            v,
        )),
    }
    if !errors.is_empty() {
        return Err(unprocessable_detail(Value::Array(errors)));
    }

    let mut chat_req: ChatRequest = serde_json::from_value(value)
        .map_err(|e| error_json(StatusCode::UNPROCESSABLE_ENTITY, json!(e.to_string())))?;
    chat_req.user_id = chat_req.user_id.clone();
    Ok(chat_req)
}

fn unprocessable_detail(detail: Value) -> Response {
    error_json(StatusCode::UNPROCESSABLE_ENTITY, detail)
}

/// FastAPI dependency resolution order for `core_routes.chat`:
/// 1. `_bearer_token_from_headers` + `_require_workspace_id` (401/400)
/// 2. Pydantic `ChatRequest` body validation (422 with `detail` array, raw `input`)
/// 3. `if not req.messages` -> HTTP 200 `status="error"` (before JWT verify!)
/// 4. `_me_from_access_token` + `_assert_workspace_access`.
pub async fn chat_handler(State(state): State<Arc<ChatHttpState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    if let Err(r) = validate_bearer_and_workspace_headers(&headers) {
        return r;
    }
    let ws_hdr = workspace_header_value(&headers);
    let body_bytes = match axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return unprocessable_detail(json!([perr_msg(
                "value_error",
                vec![json!("body")],
                &Value::Null,
                &format!("Invalid body: {e}"),
            )]));
        }
    };
    let chat_req = match parse_chat_request_bytes(&body_bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    if chat_req.messages.is_empty() {
        return Json(json!({
            "status": "error",
            "conversation_id": chat_req.conversation_id.clone().unwrap_or_default(),
            "trace_id": null,
            "answer": null,
            "messages": [],
            "error": "messages must not be empty",
        }))
        .into_response();
    }
    let (id, ctx) = match resolve_identity_and_workspace(&state, &headers, &ws_hdr).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    execute_chat_with_audits(&state, chat_req, id, ctx).await
}

fn validate_bearer_and_workspace_headers(headers: &HeaderMap) -> Result<(), Response> {
    amf_store::bearer_or_cookie_token(headers)
        .map_err(|e| error_json(StatusCode::UNAUTHORIZED, json!(e.message())))?;
    if workspace_header_value(headers).is_empty() {
        return Err(error_json(
            StatusCode::BAD_REQUEST,
            json!("Missing x-workspace-id"),
        ));
    }
    Ok(())
}

fn workspace_header_value(headers: &HeaderMap) -> String {
    headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("")
        .to_string()
}

async fn resolve_identity_and_workspace(
    state: &ChatHttpState,
    headers: &HeaderMap,
    ws_hdr: &str,
) -> Result<(PortalIdentity, ChatCallContext), Response> {
    let id = resolve_portal_identity(
        headers,
        &state.jwt_secret,
        &state.jwt_alg,
        &state.jwt_audience,
        state.runtime.deps.auth_store.as_ref(),
    )
    .await
    .map_err(|e| error_json(StatusCode::UNAUTHORIZED, json!(e.message())))?;
    assert_workspace_access_for(state, &id, ws_hdr, false).await?;
    let mut header_map = HashMap::new();
    for (k, v) in headers {
        if let Ok(s) = v.to_str() {
            header_map.insert(k.as_str().to_string(), s.to_string());
        }
    }
    let trace_id = headers
        .get("x-trace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let request_id = header_map.get("x-request-id").cloned();
    let role = id.role.clone();
    Ok((
        id.clone(),
        ChatCallContext {
            tenant_id: id.tenant_id,
            workspace_id: ws_hdr.to_string(),
            user_role: Some(role.clone()),
            actor_role: Some(role),
            trace_id,
            request_id,
            headers: header_map,
        },
    ))
}

async fn execute_chat_with_audits(
    state: &ChatHttpState,
    mut chat_req: ChatRequest,
    id: PortalIdentity,
    ctx: ChatCallContext,
) -> Response {
    chat_req.user_id = id.sub.clone();
    let agent_id = chat_req.agent.clone();
    let user_id = id.sub.clone();
    let tenant_id = id.tenant_id.clone();
    let ws_id = ctx.workspace_id.clone();
    let trace_id = ctx
        .trace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let conv_id_for_detail = chat_req
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("conv_{}", uuid::Uuid::new_v4().simple()));
    let store_conv_id = format!("{tenant_id}:{ws_id}:{user_id}:{conv_id_for_detail}");

    let mcp_enabled = env_flag("MCP_TOOLS_ENABLED", true);
    let mut mcp_namespaces: Vec<String> = Vec::new();
    if mcp_enabled {
        if let Some(snap) = state.applied_mcp.get(&tenant_id, &ws_id) {
            if let Some(m) = snap
                .get("tenant_workspace_mcp")
                .and_then(|v| v.get(&tenant_id))
                .and_then(|v| v.get(&ws_id))
                .and_then(Value::as_object)
            {
                if let Some(servers) = m
                    .get("mcp_servers_json")
                    .and_then(Value::as_str)
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.as_array().cloned())
                {
                    for s in servers {
                        let has_conn = s
                            .get("url")
                            .and_then(Value::as_str)
                            .map(|u| !u.trim().is_empty())
                            .unwrap_or(false)
                            || s.get("command")
                                .and_then(Value::as_str)
                                .map(|c| !c.trim().is_empty())
                                .unwrap_or(false);
                        if has_conn {
                            mcp_namespaces.push(
                                s.get("namespace")
                                    .and_then(Value::as_str)
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or("mcp")
                                    .to_string(),
                            );
                        }
                    }
                }
                if m.get("mcp_stdio_json")
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                {
                    mcp_namespaces.push("mcp".into());
                }
                if m.get("mcp_http_url")
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false)
                {
                    mcp_namespaces.push(
                        m.get("mcp_http_namespace")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("mcp")
                            .to_string(),
                    );
                }
                mcp_namespaces.sort();
                mcp_namespaces.dedup();
            }
        }
    }
    if mcp_enabled && !mcp_namespaces.is_empty() {
        let last_user = last_user_text(&chat_req);
        let selected: Vec<String> = mcp_namespaces
            .iter()
            .filter(|ns| should_discover_namespace(ns, &last_user))
            .cloned()
            .collect();
        let skipped: Vec<String> = mcp_namespaces
            .iter()
            .filter(|ns| !selected.contains(ns))
            .cloned()
            .collect();
        record_audit_best_effort(
            &state.obs,
            AuditEvent {
                ts_s: now_ts_s(),
                tenant_id: tenant_id.clone(),
                workspace_id: ws_id.clone(),
                actor: user_id.clone(),
                action: "mcp.intent".into(),
                resource: format!("agent:{agent_id}"),
                ok: true,
                detail: detail_map(json!({
                    "trace_id": trace_id,
                    "tenant_id": tenant_id,
                    "workspace_id": ws_id,
                    "user_id": user_id,
                    "conversation_id": store_conv_id,
                    "agent": agent_id,
                    "configured_namespaces": mcp_namespaces,
                    "selected_namespaces": selected,
                    "skipped_namespaces": skipped,
                })),
            },
        )
        .await;
    }

    // Shallow runtime clone with an `ObsStore` decorator that enriches `turn_loop`'s
    // existing single `tool.intent` audit (never writes a second `tool.intent`).
    let base = state.runtime.as_ref();
    let turn_runtime = AgentRuntime {
        deps: AgentRuntimeDeps {
            memory_backend: base.deps.memory_backend.clone(),
            conversation_store: base.deps.conversation_store.clone(),
            auth_store: base.deps.auth_store.clone(),
            usage_store: base.deps.usage_store.clone(),
            obs_store: Arc::new(ToolIntentEnrichingObsStore {
                inner: base.deps.obs_store.clone(),
                tenant_id: tenant_id.clone(),
                workspace_id: ws_id.clone(),
            }),
            config_store: base.deps.config_store.clone(),
        },
        agents: base.agents.clone(),
        tools: base.tools.clone(),
        context_hook: base.context_hook.clone(),
        llm: base.llm.clone(),
        http: base.http.clone(),
        workspace_mcp_cache: base.workspace_mcp_cache.clone(),
        run_owner_cache: base.run_owner_cache.clone(),
        conversation_store: base.conversation_store.clone(),
        applied_mcp: base.applied_mcp.clone(),
    };
    let exec = turn_runtime.chat_with_meta(chat_req, ctx).await;
    if exec.http_status != 200 {
        let detail = exec
            .error_detail
            .unwrap_or_else(|| json!(exec.response.error));
        return error_json(
            StatusCode::from_u16(exec.http_status).unwrap_or(StatusCode::BAD_REQUEST),
            detail,
        );
    }
    if exec.response.status == "success" {
        let answer = exec.response.answer.clone().unwrap_or_default();
        emit_distill_enqueue_audit(
            state.runtime.as_ref(),
            &state.obs,
            &tenant_id,
            &ws_id,
            &user_id,
            &conv_id_for_detail,
            &store_conv_id,
            &agent_id,
            &exec.response.messages,
            &answer,
            &trace_id,
        )
        .await;
    }
    Json(exec.response).into_response()
}

pub async fn chat_stream_handler(
    State(state): State<Arc<ChatHttpState>>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    if let Err(r) = validate_bearer_and_workspace_headers(&headers) {
        return r;
    }
    let ws_hdr = workspace_header_value(&headers);
    let body_bytes = match axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024).await {
        Ok(b) => b,
        Err(e) => {
            return unprocessable_detail(json!([perr_msg(
                "value_error",
                vec![json!("body")],
                &Value::Null,
                &format!("Invalid body: {e}"),
            )]));
        }
    };
    let mut chat_req = match parse_chat_request_bytes(&body_bytes) {
        Ok(r) => r,
        Err(r) => return r,
    };
    let (id, mut ctx) = match resolve_identity_and_workspace(&state, &headers, &ws_hdr).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    chat_req.user_id = id.sub.clone();
    // Python `chat_stream` validates quota BEFORE opening SSE stream (returns HTTP 429).
    let conv_id = match chat_req
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => match amf_store::validate_private_id(raw) {
            Ok(cid) => cid,
            Err(msg) => return error_json(StatusCode::UNPROCESSABLE_ENTITY, json!(msg)),
        },
        None => format!("conv_{}", uuid::Uuid::new_v4().simple()),
    };
    chat_req.conversation_id = Some(conv_id);
    let trace_id = ctx
        .trace_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    ctx.trace_id = Some(trace_id);

    if !chat_req.messages.is_empty() {
        let est = amf_store::estimate_tokens_value(
            &chat_req
                .messages
                .iter()
                .map(ChatMessage::to_value)
                .collect::<Vec<_>>(),
        );
        if let Ok(decision) = state
            .runtime
            .deps
            .usage_store
            .check_quota(&ctx.tenant_id, &ctx.workspace_id, &id.sub, est, None)
            .await
        {
            if !decision.allowed {
                return error_json(
                    StatusCode::TOO_MANY_REQUESTS,
                    json!({
                        "error": "quota_exceeded",
                        "message": "Monthly token quota exceeded",
                        "month": decision.month,
                        "used_tokens": decision.used_tokens,
                        "estimated_tokens": decision.estimated_tokens,
                        "monthly_token_quota": decision.monthly_token_quota,
                        "remaining_tokens": decision.remaining_tokens,
                    }),
                );
            }
        }
    }

    let upstream: Pin<Box<dyn Stream<Item = ChatStreamEvent> + Send>> =
        state.runtime.chat_stream(chat_req, ctx).await;
    let sse_stream = upstream.map(|ev| {
        Ok::<Event, Infallible>(
            Event::default()
                .event(ev.event_name())
                .data(ev.data_json().to_string()),
        )
    });
    let mut resp = Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response();
    let headers = resp.headers_mut();
    headers.insert("cache-control", HeaderValue::from_static("no-cache"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    resp
}

fn query_params_from_uri(req: &Request) -> HashMap<String, String> {
    let mut map = HashMap::new();
    if let Some(q) = req.uri().query() {
        for pair in q.split('&').filter(|p| !p.is_empty()) {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let decode = |s: &str| -> String {
                let bytes = s.as_bytes();
                let mut out = Vec::with_capacity(bytes.len());
                let mut i = 0;
                while i < bytes.len() {
                    match bytes[i] {
                        b'+' => out.push(b' '),
                        b'%' if i + 2 < bytes.len() => {
                            if let (Some(hi), Some(lo)) = (
                                (bytes[i + 1] as char).to_digit(16),
                                (bytes[i + 2] as char).to_digit(16),
                            ) {
                                out.push(((hi << 4) | lo) as u8);
                                i += 3;
                                continue;
                            }
                            out.push(bytes[i]);
                        }
                        other => out.push(other),
                    }
                    i += 1;
                }
                String::from_utf8_lossy(&out).into_owned()
            };
            map.entry(decode(k)).or_insert_with(|| decode(v));
        }
    }
    map
}

fn parse_int_query(raw: Option<&String>, field: &str, default: i64) -> Result<i64, Response> {
    let Some(raw) = raw else {
        return Ok(default);
    };
    let t = raw.trim();
    if let Ok(i) = t.parse::<i64>() {
        return Ok(i);
    }
    if let Ok(f) = t.parse::<f64>() {
        if f.fract() == 0.0 && f.is_finite() {
            return Ok(f as i64);
        }
        return Err(error_json(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!([{
                "type": "int_from_float",
                "loc": ["query", field],
                "msg": "Input should be a valid integer, got a number with a fractional part",
                "input": raw,
            }]),
        ));
    }
    Err(error_json(
        StatusCode::UNPROCESSABLE_ENTITY,
        json!([{
            "type": "int_parsing",
            "loc": ["query", field],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": raw,
        }]),
    ))
}

pub async fn list_runs_handler(State(state): State<Arc<ChatHttpState>>, req: Request) -> Response {
    let params = query_params_from_uri(&req);
    let headers = req.headers().clone();
    let (id, _ws, _) = match authenticate(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let page = match parse_int_query(params.get("page"), "page", 1) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let limit = match parse_int_query(params.get("limit"), "limit", 50) {
        Ok(v) => v,
        Err(r) => return r,
    };
    let agent_filter = params.get("agent").cloned();
    let status_filter = params.get("status").cloned();
    let conv_filter = params.get("conversation_id").cloned();

    let fetch_limit = limit.saturating_mul(page).clamp(1, 1_000_000) as usize;
    let events = state
        .obs
        .query_audit(&AuditQuery {
            tenant_id: id.tenant_id.clone(),
            workspace_id: None,
            limit: fetch_limit.max(1),
            action: None,
            actor: None,
        })
        .await
        .unwrap_or_default();

    let mut events_rev = events;
    // Python iterates newest-first (`query_audit` returns newest first) and groups by trace_id.
    events_rev.sort_by(|a, b| {
        b.ts_s
            .partial_cmp(&a.ts_s)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut runs_by_trace: BTreeMap<String, RunListItem> = BTreeMap::new();
    let mut started: HashMap<String, f64> = HashMap::new();
    let mut ended: HashMap<String, f64> = HashMap::new();
    let mut trace_conv: HashMap<String, String> = HashMap::new();

    for e in &events_rev {
        let Some(detail) = &e.detail else { continue };
        let Some(trace_id) = detail.get("trace_id").and_then(Value::as_str) else {
            continue;
        };
        let agent = detail
            .get("agent")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        if let Some(filter) = agent_filter
            .as_deref()
            .filter(|a| *a != "*" && !a.is_empty())
        {
            if detail.get("agent").and_then(Value::as_str).unwrap_or("") != filter {
                continue;
            }
        }
        if let Some(cid) = detail.get("conversation_id").and_then(Value::as_str) {
            trace_conv
                .entry(trace_id.to_string())
                .or_insert_with(|| cid.to_string());
        }
        let entry = runs_by_trace
            .entry(trace_id.to_string())
            .or_insert_with(|| RunListItem {
                id: trace_id.chars().take(8).collect(),
                trace_id: trace_id.to_string(),
                agent: agent.to_string(),
                status: "running".into(),
                created_at: iso_py(e.ts_s),
                duration_ms: None,
            });
        started
            .entry(trace_id.to_string())
            .and_modify(|s| *s = s.min(e.ts_s))
            .or_insert(e.ts_s);
        ended
            .entry(trace_id.to_string())
            .and_modify(|s| *s = s.max(e.ts_s))
            .or_insert(e.ts_s);
        if e.action == "chat.error" || e.action.ends_with(".error") {
            entry.status = "error".into();
        } else if (matches!(e.action.as_str(), "chat.done" | "chat.success")
            || e.action.ends_with(".complete")
            || e.action == "tool.end")
            && entry.status != "error"
        {
            entry.status = "success".into();
        }
        if let Some(d) = detail.get("duration_ms").and_then(Value::as_f64) {
            if d != 0.0 {
                entry.duration_ms = Some(d);
            }
        }
    }

    // Python `core_routes.list_runs`: tenant-level visibility (strict `tenant_id`
    // isolation above), not restricted to runs owned by the caller.
    let mut runs: Vec<RunListItem> = runs_by_trace
        .into_values()
        .filter(|r| {
            if let Some(filter) = conv_filter.as_deref() {
                let conv_matches = trace_conv
                    .get(&r.trace_id)
                    .map(|c| c == filter || c.ends_with(&format!(":{filter}")))
                    .unwrap_or(false);
                if !conv_matches {
                    return false;
                }
            }
            status_filter
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| s == "*" || r.status == s)
                .unwrap_or(true)
        })
        .map(|mut r| {
            if r.duration_ms.is_none() {
                if let (Some(s), Some(e)) = (started.get(&r.trace_id), ended.get(&r.trace_id)) {
                    if e >= s {
                        r.duration_ms = Some((e - s) * 1000.0);
                    }
                }
            }
            r
        })
        .collect();
    runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    let total = runs.len();
    let len = runs.len() as i64;
    let py_index = |idx: i64| -> i64 {
        if idx < 0 {
            (len + idx).max(0)
        } else {
            idx.min(len)
        }
    };
    let start = py_index(page.saturating_sub(1).saturating_mul(limit));
    let end = py_index(page.saturating_mul(limit));
    let sliced: Vec<RunListItem> = if start >= end {
        Vec::new()
    } else {
        runs[start as usize..end as usize].to_vec()
    };
    Json(RunListResponse {
        runs: sliced,
        total,
    })
    .into_response()
}

pub async fn get_run_trace_handler(
    State(state): State<Arc<ChatHttpState>>,
    Path(trace_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    let (id, _ws, _) = match authenticate(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let events = state
        .obs
        .query_audit(&AuditQuery {
            tenant_id: id.tenant_id.clone(),
            workspace_id: None,
            limit: 1000,
            action: None,
            actor: None,
        })
        .await
        .unwrap_or_default();
    let mut trace_events: Vec<_> = events
        .into_iter()
        .filter(|e| {
            e.detail
                .as_ref()
                .and_then(|d| d.get("trace_id").and_then(Value::as_str))
                == Some(trace_id.as_str())
        })
        .collect();
    if trace_events.is_empty() {
        return error_json(
            StatusCode::NOT_FOUND,
            json!(format!("Trace {trace_id} not found")),
        );
    }
    // Python `get_run_trace` filters by `tenant_id` only (same-tenant traces visible).
    trace_events.sort_by(|a, b| {
        a.ts_s
            .partial_cmp(&b.ts_s)
            .unwrap_or(std::cmp::Ordering::Equal)
    });

    let mut spans: Vec<TraceSpan> = Vec::new();
    let mut span_idx_by_key: HashMap<String, usize> = HashMap::new();
    let mut span_started: HashMap<usize, f64> = HashMap::new();
    for event in &trace_events {
        let detail = event.detail.clone().unwrap_or_default();
        let span_id = detail
            .get("span_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("event-{}", event.ts_s));
        let parent_id = detail
            .get("parent_span_id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let span_name = detail
            .get("span_name")
            .and_then(Value::as_str)
            .unwrap_or(&event.action)
            .to_string();
        if let Some(&idx) = span_idx_by_key.get(&span_id) {
            if event.action.ends_with(".end") || event.action == "tool.end" {
                let start_ts = span_started.get(&idx).copied().unwrap_or(event.ts_s);
                spans[idx].end_time = Some(iso_py(event.ts_s));
                spans[idx].duration_ms = Some((event.ts_s - start_ts) * 1000.0);
            }
        } else {
            let idx = spans.len();
            span_idx_by_key.insert(span_id.clone(), idx);
            span_started.insert(idx, event.ts_s);
            spans.push(TraceSpan {
                id: span_id,
                parent_id,
                name: span_name,
                start_time: iso_py(event.ts_s),
                end_time: None,
                duration_ms: None,
                attributes: detail,
            });
        }
    }
    let ev_list: Vec<TraceEvent> = trace_events
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let attrs = e
                .detail
                .clone()
                .map(|d| amf_store::redact_value(&Value::Object(d), 5000))
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            TraceEvent {
                id: format!("{}-{i}", e.ts_s as i64),
                ts_s: e.ts_s,
                name: e.action.clone(),
                attributes: attrs,
            }
        })
        .collect();
    let first = &trace_events[0];
    let mut metadata = Map::new();
    metadata.insert("tenant_id".into(), json!(id.tenant_id));
    metadata.insert("trace_id".into(), json!(trace_id));
    metadata.insert(
        "agent".into(),
        first
            .detail
            .as_ref()
            .and_then(|d| d.get("agent").cloned())
            .unwrap_or(Value::Null),
    );
    metadata.insert("workspace_id".into(), json!(first.workspace_id));
    metadata.insert("actor".into(), json!(first.actor));
    metadata.insert("started_at".into(), json!(first.ts_s));
    metadata.insert("events_count".into(), json!(trace_events.len()));
    metadata.insert("spans_count".into(), json!(spans.len()));
    Json(RunTraceResponse {
        trace: TraceResponse {
            id: trace_id.chars().take(8).collect(),
            trace_id,
            spans,
            events: ev_list,
            metadata,
        },
    })
    .into_response()
}

fn iso_py(ts_s: f64) -> String {
    if !ts_s.is_finite() {
        return String::new();
    }
    let micros = (ts_s * 1_000_000.0).round() as i64;
    let secs = micros.div_euclid(1_000_000);
    let sub = micros.rem_euclid(1_000_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    if sub == 0 {
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00",
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60
        )
    } else {
        format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{sub:06}+00:00",
            sod / 3600,
            (sod % 3600) / 60,
            sod % 60
        )
    }
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as i64, d as i64)
}

pub async fn list_agents_handler(
    headers: HeaderMap,
    State(state): State<Arc<ChatHttpState>>,
) -> Response {
    let expected = std::env::var("AGENT_GATEWAY_API_KEY")
        .ok()
        .filter(|s| !s.trim().is_empty());
    if let Some(expected) = expected {
        let got = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if got != expected {
            return error_json(StatusCode::UNAUTHORIZED, json!("Unauthorized"));
        }
    }
    let map = state.runtime.agents.builtin_map();
    let payload: Map<String, Value> = map
        .into_iter()
        .map(|(k, v)| (k, Value::String(v.spec)))
        .collect();
    Json(json!({
        "status": "success",
        "data": Value::Object(payload.clone()),
        "agents": Value::Object(payload),
    }))
    .into_response()
}

fn now_ts_s() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn env_flag(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
        .unwrap_or(default)
}

fn detail_map(v: Value) -> Option<Map<String, Value>> {
    amf_store::redact_value(&v, 5000).as_object().cloned()
}

fn last_user_text(req: &ChatRequest) -> String {
    req.messages
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.content.clone())
        .unwrap_or_default()
}

const MEMORY_TOOL_NAMES: [&str; 5] = [
    "retrieve_stm_summaries",
    "retrieve_ltm_preferences",
    "search_semantic_memories",
    "search_graph_memories",
    "manage_working_memory",
];

/// Wraps the runtime's `ObsStore` to enrich `turn_loop`'s single `tool.intent` audit
/// with `memory_tools_visible` / `external_tools_visible` (avoiding a second `tool.intent` row).
struct ToolIntentEnrichingObsStore {
    inner: Arc<dyn ObsStore>,
    tenant_id: String,
    workspace_id: String,
}

type BoxStoreFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

impl ObsStore for ToolIntentEnrichingObsStore {
    fn record_audit<'life0, 'async_trait>(
        &'life0 self,
        mut event: AuditEvent,
    ) -> BoxStoreFut<'async_trait, amf_store::StoreResult<()>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move {
            if event.action == "tool.intent" {
                let mut detail = event.detail.take().unwrap_or_default();
                if let Some(Value::Array(names)) = detail.get("visible_tools").cloned() {
                    let visible: Vec<String> = names
                        .into_iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                    let mem: Vec<String> = visible
                        .iter()
                        .filter(|n| MEMORY_TOOL_NAMES.contains(&n.as_str()))
                        .cloned()
                        .collect();
                    let ext: Vec<String> = visible
                        .iter()
                        .filter(|n| n.contains('.') && !MEMORY_TOOL_NAMES.contains(&n.as_str()))
                        .cloned()
                        .collect();
                    detail.insert("memory_tools_visible".into(), json!(mem));
                    detail.insert("external_tools_visible".into(), json!(ext));
                    detail
                        .entry("tenant_id")
                        .or_insert_with(|| json!(self.tenant_id));
                    detail
                        .entry("user_id")
                        .or_insert_with(|| json!(event.actor));
                    detail
                        .entry("workspace_id")
                        .or_insert_with(|| json!(self.workspace_id));
                }
                event.detail = Some(detail);
            }
            self.inner.record_audit(event).await
        })
    }

    fn record_metric<'life0, 'async_trait>(
        &'life0 self,
        point: MetricPoint,
    ) -> BoxStoreFut<'async_trait, amf_store::StoreResult<()>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.record_metric(point).await })
    }

    fn query_audit<'life0, 'life1, 'async_trait>(
        &'life0 self,
        query: &'life1 AuditQuery,
    ) -> BoxStoreFut<'async_trait, amf_store::StoreResult<Vec<AuditEvent>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.query_audit(query).await })
    }

    fn query_metrics<'life0, 'life1, 'async_trait>(
        &'life0 self,
        query: &'life1 MetricQuery,
    ) -> BoxStoreFut<'async_trait, amf_store::StoreResult<Vec<MetricPoint>>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.query_metrics(query).await })
    }
}

async fn record_audit_best_effort(obs: &Arc<dyn ObsStore>, event: AuditEvent) {
    let _ = obs.record_audit(event).await;
}

#[allow(clippy::too_many_arguments)]
async fn emit_distill_enqueue_audit(
    runtime: &AgentRuntime,
    obs: &Arc<dyn ObsStore>,
    tenant_id: &str,
    ws_id: &str,
    user_id: &str,
    conv_id: &str,
    store_conv_id: &str,
    agent_id: &str,
    full_history: &[ChatMessage],
    answer: &str,
    trace_id: &str,
) {
    let enabled = env_flag("MEMORY_DISTILL_ENABLED", false);
    let cadence = std::env::var("MEMORY_DISTILL_EVERY_N_ROUNDS")
        .ok()
        .or_else(|| std::env::var("MEMORY_DISTILL_STM_CHECKPOINT_ROUNDS").ok())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(1)
        .max(1);
    let assistant_count = full_history
        .iter()
        .filter(|m| m.role == "assistant")
        .count() as i64;
    let mut round_id = assistant_count.max(1);
    if let Ok(Some(rec)) = runtime.deps.conversation_store.get(store_conv_id).await {
        if let Some(ct) = rec.metadata.get("chat_turn_count").and_then(Value::as_i64) {
            if ct > 0 {
                round_id = ct;
            }
        }
    }
    let mut result = Map::new();
    if !enabled {
        result.insert("status".into(), json!("skipped"));
        result.insert("reason".into(), json!("disabled"));
    } else if round_id % cadence != 0 {
        result.insert("status".into(), json!("skipped"));
        result.insert("reason".into(), json!("cadence"));
        result.insert("round_id".into(), json!(round_id));
        result.insert("every_n".into(), json!(cadence));
    } else {
        let msgs: Vec<Map<String, Value>> = {
            let step = (cadence as usize).saturating_mul(2).max(2);
            let start = full_history.len().saturating_sub(step);
            let mut v: Vec<Map<String, Value>> = full_history[start..]
                .iter()
                .map(ChatMessage::to_value)
                .filter_map(|v| v.as_object().cloned())
                .collect();
            if v.len() % 2 != 0 {
                v.remove(0);
            }
            v
        };
        let last_user = last_user_from_history(full_history);
        let fp = content_fingerprint_hex(&msgs, &last_user, answer, Some(cadence));
        let job_id = stable_job_id_hex(tenant_id, ws_id, conv_id, round_id, &fp);
        result.insert("status".into(), json!("queued"));
        result.insert("job_id".into(), json!(job_id));
        result.insert("round_id".into(), json!(round_id));
        result.insert("every_n".into(), json!(cadence));
        result.insert("chunk_message_count".into(), json!(msgs.len()));
    }
    let detail = json!({
        "trace_id": trace_id,
        "tenant_id": tenant_id,
        "workspace_id": ws_id,
        "user_id": user_id,
        "conversation_id": store_conv_id,
        "agent": agent_id,
        "status": result.get("status").cloned().unwrap_or(json!("skipped")),
        "job_id": result.get("job_id").cloned().unwrap_or(Value::Null),
        "round_id": result.get("round_id").cloned().unwrap_or(Value::Null),
        "every_n": result.get("every_n").cloned().unwrap_or(Value::Null),
        "reason": result.get("reason").cloned(),
    });
    record_audit_best_effort(
        obs,
        AuditEvent {
            ts_s: now_ts_s(),
            tenant_id: tenant_id.to_string(),
            workspace_id: ws_id.to_string(),
            actor: user_id.to_string(),
            action: "distill.enqueue".into(),
            resource: "distill".into(),
            ok: true,
            detail: detail_map(detail),
        },
    )
    .await;
}

fn last_user_from_history(history: &[ChatMessage]) -> String {
    history
        .iter()
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.content.clone())
        .unwrap_or_default()
}

fn canonical_json_py(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(canonical_json_py).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json_py(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

fn hex_16(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(32);
    for b in &bytes[..16] {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn content_fingerprint_hex(
    messages: &[Map<String, Value>],
    last_user: &str,
    answer: &str,
    chunk_rounds: Option<i64>,
) -> String {
    let mut payload = Map::new();
    payload.insert("assistant_answer".into(), Value::String(answer.to_string()));
    if let Some(n) = chunk_rounds {
        payload.insert("chunk_rounds".into(), Value::from(n));
    }
    payload.insert("last_user".into(), Value::String(last_user.to_string()));
    payload.insert(
        "messages".into(),
        Value::Array(messages.iter().cloned().map(Value::Object).collect()),
    );
    hex_16(&sha256_raw(
        canonical_json_py(&Value::Object(payload)).as_bytes(),
    ))
}

fn stable_job_id_hex(
    tenant_id: &str,
    workspace_id: &str,
    conversation_id: &str,
    round_id: i64,
    content_hash: &str,
) -> String {
    let raw = format!("{tenant_id}|{workspace_id}|{conversation_id}|{round_id}|{content_hash}");
    hex_16(&sha256_raw(raw.as_bytes()))
}

/// Compact FIPS 180-4 SHA-256 so `chat-http` stays within its declared `Cargo.toml` deps.
fn sha256_raw(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let mut msg = data.to_vec();
    let bit_len = (msg.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for block in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.chunks_exact(4).enumerate() {
            w[i] = u32::from_be_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        for (slot, val) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *slot = slot.wrapping_add(val);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

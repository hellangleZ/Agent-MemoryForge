//! HTTP routes for chat, runs and agents (Worker B2).
//!
//! Owned route set (exactly 5):
//! - `POST /v1/chat`
//! - `POST /v1/chat/stream` (SSE: `event: meta|token|tool|error|done`)
//! - `GET /v1/runs`
//! - `GET /v1/runs/{trace_id}`
//! - `GET /v1/agents`
//!
//! Mounted by `amf-api::build_router` outside `amf-api`'s service-key `auth_middleware`;
//! authentication uses Bearer JWT or `portal_access_token` cookie (matching Python `core_routes.py`).

use amf_agent::{
    models::{RunTraceResponse, TraceEvent, TraceResponse},
    AgentRuntime, ChatCallContext, ChatRequest, ChatResponse, ChatStreamEvent, RunListItem,
    RunListResponse,
};
use amf_store::{
    assert_workspace_access_in_config, resolve_portal_identity, validate_private_id, AuditQuery,
    ObsStore, PortalIdentity,
};
use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, StatusCode},
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use futures::{Stream, StreamExt};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap},
    convert::Infallible,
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
    .map_err(|e| {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": e.to_string()})),
        )
            .into_response()
    })?;

    let ws_hdr = headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if require_workspace && ws_hdr.is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Missing x-workspace-id"})),
        )
            .into_response());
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
    let call_ctx = ChatCallContext {
        tenant_id: id.tenant_id.clone(),
        workspace_id: ws.clone(),
        user_role: Some(id.role.clone()),
        actor_role: Some(id.role.clone()),
        trace_id,
        request_id,
        headers: header_map,
    };
    Ok((id, ws, call_ctx))
}

pub async fn chat_handler(State(state): State<Arc<ChatHttpState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, _ws, ctx) = match authenticate(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(e) = assert_workspace_access_for(&state, &id, &ctx.workspace_id, false).await {
        return e;
    }
    let bytes = axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let mut chat_req: ChatRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": format!("{e}")})),
            )
                .into_response()
        }
    };
    chat_req.user_id = id.sub.clone();
    let exec = state.runtime.chat_with_meta(chat_req, ctx).await;
    if exec.http_status != 200 {
        let detail = exec
            .error_detail
            .unwrap_or_else(|| json!(exec.response.error));
        return (
            StatusCode::from_u16(exec.http_status).unwrap_or(StatusCode::BAD_REQUEST),
            Json(json!({"detail": detail})),
        )
            .into_response();
    }
    let resp: ChatResponse = exec.response;
    Json(resp).into_response()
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
        (
            StatusCode::from_u16(e.status_code()).unwrap_or(StatusCode::FORBIDDEN),
            Json(json!({"detail": e.to_string()})),
        )
            .into_response()
    })
}

pub async fn chat_stream_handler(
    State(state): State<Arc<ChatHttpState>>,
    req: Request,
) -> Response {
    let headers = req.headers().clone();
    let (id, _ws, mut ctx) = match authenticate(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = assert_workspace_access_for(&state, &id, &ctx.workspace_id, false).await {
        return r;
    }
    let bytes = axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap_or_default();
    let mut chat_req: ChatRequest = match serde_json::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": format!("{e}")})),
            )
                .into_response()
        }
    };
    chat_req.user_id = id.sub.clone();
    if let Some(ref cid) = chat_req.conversation_id {
        if let Err(msg) = validate_private_id(cid) {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({"detail": msg})),
            )
                .into_response();
        }
    }
    let est = amf_store::estimate_tokens_value(
        &chat_req
            .messages
            .iter()
            .map(|m| m.to_value())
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
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({"detail": {
                    "error": "quota_exceeded",
                    "message": "Monthly token quota exceeded",
                    "month": decision.month,
                    "used_tokens": decision.used_tokens,
                    "estimated_tokens": decision.estimated_tokens,
                    "monthly_token_quota": decision.monthly_token_quota,
                    "remaining_tokens": decision.remaining_tokens,
                }})),
            )
                .into_response();
        }
    }
    let conv_id = chat_req
        .conversation_id
        .clone()
        .unwrap_or_else(|| format!("conv_{}", uuid::Uuid::new_v4().simple()));
    if chat_req.conversation_id.is_none() {
        chat_req.conversation_id = Some(conv_id);
    }
    let trace_id = ctx
        .trace_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    ctx.trace_id = Some(trace_id);

    let upstream: Pin<Box<dyn Stream<Item = ChatStreamEvent> + Send>> =
        state.runtime.chat_stream(chat_req, ctx).await;
    let sse_stream = upstream.map(|ev| {
        Ok::<Event, Infallible>(
            Event::default()
                .event(ev.event_name())
                .data(ev.data_json().to_string()),
        )
    });
    Sse::new(sse_stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct RunListQuery {
    #[serde(default = "default_page")]
    pub page: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
    pub agent: Option<String>,
    pub status: Option<String>,
}

fn default_page() -> usize {
    1
}
fn default_limit() -> usize {
    50
}

pub async fn list_runs_handler(
    State(state): State<Arc<ChatHttpState>>,
    Query(q): Query<RunListQuery>,
    headers: HeaderMap,
) -> Response {
    let (id, _ws, _) = match authenticate(&state, &headers, false).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    let page = q.page.max(1);
    let limit = q.limit.clamp(1, 1000);
    let events = state
        .obs
        .query_audit(&AuditQuery {
            tenant_id: id.tenant_id,
            workspace_id: None,
            limit: (limit * page).max(1),
            action: None,
            actor: None,
        })
        .await
        .unwrap_or_default();

    let mut runs_by_trace: BTreeMap<String, RunListItem> = BTreeMap::new();
    let mut started: HashMap<String, f64> = HashMap::new();
    let mut ended: HashMap<String, f64> = HashMap::new();

    for e in &events {
        let Some(detail) = &e.detail else { continue };
        let Some(trace_id) = detail.get("trace_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let agent = detail
            .get("agent")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown");
        if let Some(filter) = q.agent.as_deref().filter(|a| *a != "*" && !a.is_empty()) {
            if agent != filter {
                continue;
            }
        }
        let entry = runs_by_trace
            .entry(trace_id.to_string())
            .or_insert_with(|| RunListItem {
                id: trace_id.chars().take(8).collect(),
                trace_id: trace_id.to_string(),
                agent: agent.to_string(),
                status: "running".into(),
                created_at: amf_store::iso_from_ts(e.ts_s),
                duration_ms: None,
            });
        started.insert(
            trace_id.to_string(),
            started.get(trace_id).copied().unwrap_or(e.ts_s).min(e.ts_s),
        );
        ended.insert(
            trace_id.to_string(),
            ended.get(trace_id).copied().unwrap_or(e.ts_s).max(e.ts_s),
        );
        if e.action == "chat.error" || e.action.ends_with(".error") {
            entry.status = "error".into();
        } else if (e.action == "chat.done"
            || e.action == "chat.success"
            || e.action.ends_with(".complete")
            || e.action == "tool.end")
            && entry.status != "error"
        {
            entry.status = "success".into();
        }
        if let Some(d) = detail.get("duration_ms").and_then(|v| v.as_f64()) {
            entry.duration_ms = Some(d);
        }
    }
    let mut runs: Vec<RunListItem> = runs_by_trace
        .into_values()
        .filter(|r| {
            q.status
                .as_deref()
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
    let start = (page - 1) * limit;
    let sliced: Vec<RunListItem> = if start >= runs.len() {
        Vec::new()
    } else {
        runs[start..(start + limit).min(runs.len())].to_vec()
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
    let trace_events: Vec<_> = events
        .into_iter()
        .filter(|e| {
            e.detail
                .as_ref()
                .and_then(|d| d.get("trace_id").and_then(|v| v.as_str()))
                == Some(trace_id.as_str())
        })
        .collect();
    if trace_events.is_empty() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"detail": format!("Trace {trace_id} not found")})),
        )
            .into_response();
    }
    let mut sorted = trace_events;
    sorted.sort_by(|a, b| {
        a.ts_s
            .partial_cmp(&b.ts_s)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let ev_list: Vec<TraceEvent> = sorted
        .iter()
        .enumerate()
        .map(|(i, e)| TraceEvent {
            id: format!("{}-{i}", e.ts_s as i64),
            ts_s: e.ts_s,
            name: e.action.clone(),
            attributes: e
                .detail
                .clone()
                .map(|d| amf_store::redact_value(&Value::Object(d), 5000))
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
        })
        .collect();
    let first = &sorted[0];
    let mut metadata = Map::new();
    metadata.insert("tenant_id".into(), json!(id.tenant_id));
    metadata.insert("trace_id".into(), json!(trace_id));
    metadata.insert("events_count".into(), json!(sorted.len()));
    metadata.insert("started_at".into(), json!(first.ts_s));
    let trace = TraceResponse {
        id: trace_id.chars().take(8).collect(),
        trace_id: trace_id.clone(),
        spans: Vec::new(),
        events: ev_list,
        metadata,
    };
    Json(RunTraceResponse { trace }).into_response()
}

pub async fn list_agents_handler(
    State(state): State<Arc<ChatHttpState>>,
    headers: HeaderMap,
) -> Response {
    if let Err(r) = authenticate(&state, &headers, false).await {
        return r;
    }
    let map = state.runtime.agents.builtin_map();
    let payload: Map<String, Value> = map
        .into_iter()
        .map(|(k, v)| (k, Value::String(v.spec)))
        .collect();
    Json(json!({"status": "success", "data": Value::Object(payload.clone()), "agents": Value::Object(payload)})).into_response()
}

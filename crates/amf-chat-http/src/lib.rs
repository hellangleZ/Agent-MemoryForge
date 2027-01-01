//! HTTP routes for `/v1/chat`, `/v1/chat/stream`, `/v1/runs`, `/v1/runs/{trace_id}`, and `/v1/agents`.
//!
//! Mirrors `agent_runtime.templates` (`core_routes.py`) contracts and error shapes.

use amf_agent::{
    AgentRuntime, ChatCallContext, ChatMessage, ChatRequest, ChatStreamEvent, RunListItem,
    RunListResponse,
};

use amf_agent::models::{RunTraceResponse, TraceEvent, TraceResponse, TraceSpan};
use amf_store::{
    assert_workspace_access_in_config, resolve_portal_identity, AuditQuery, ObsStore,
    PortalIdentity,
};
use axum::{
    extract::{Path, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode},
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

async fn parse_chat_request(
    req: Request,
    authenticated_user_id: &str,
) -> Result<ChatRequest, Response> {
    let bytes = axum::body::to_bytes(req.into_body(), 8 * 1024 * 1024)
        .await
        .map_err(|e| {
            error_json(
                StatusCode::UNPROCESSABLE_ENTITY,
                json!(format!("Invalid body: {e}")),
            )
        })?;
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|e| error_json(StatusCode::UNPROCESSABLE_ENTITY, json!(e.to_string())))?;
    if !value.is_object() {
        return Err(error_json(
            StatusCode::UNPROCESSABLE_ENTITY,
            json!("Expected JSON object"),
        ));
    }
    let mut chat_req: ChatRequest = serde_json::from_value(value)
        .map_err(|e| error_json(StatusCode::UNPROCESSABLE_ENTITY, json!(e.to_string())))?;
    chat_req.user_id = authenticated_user_id.to_string();
    if let Err(msg) = chat_req.validate() {
        return Err(error_json(StatusCode::UNPROCESSABLE_ENTITY, json!(msg)));
    }
    Ok(chat_req)
}

pub async fn chat_handler(State(state): State<Arc<ChatHttpState>>, req: Request) -> Response {
    let headers = req.headers().clone();
    let (id, _ws, ctx) = match authenticate(&state, &headers, true).await {
        Ok(v) => v,
        Err(r) => return r,
    };
    if let Err(r) = assert_workspace_access_for(&state, &id, &ctx.workspace_id, false).await {
        return r;
    }
    let chat_req = match parse_chat_request(req, &id.sub).await {
        Ok(r) => r,
        Err(r) => return r,
    };
    let exec = state.runtime.chat_with_meta(chat_req, ctx).await;
    if exec.http_status != 200 {
        let detail = exec
            .error_detail
            .unwrap_or_else(|| json!(exec.response.error));
        return error_json(
            StatusCode::from_u16(exec.http_status).unwrap_or(StatusCode::BAD_REQUEST),
            detail,
        );
    }
    Json(exec.response).into_response()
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
    let mut chat_req = match parse_chat_request(req, &id.sub).await {
        Ok(r) => r,
        Err(r) => return r,
    };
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

#[derive(Debug, Deserialize)]
pub struct RunListQuery {
    #[serde(default = "default_page")]
    pub page: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
    pub agent: Option<String>,
    pub status: Option<String>,
    pub conversation_id: Option<String>,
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
            tenant_id: id.tenant_id.clone(),
            workspace_id: None,
            limit: (limit * page).max(1000),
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
    let mut trace_owner: HashMap<String, (String, String)> = HashMap::new();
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
        if let Some(filter) = q.agent.as_deref().filter(|a| *a != "*" && !a.is_empty()) {
            if detail.get("agent").and_then(Value::as_str).unwrap_or("") != filter {
                continue;
            }
        }
        trace_owner.entry(trace_id.to_string()).or_insert_with(|| {
            let conv = detail
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            // store conversation_id is tenant:workspace:user:conv
            let uid = conv.split(':').nth(2).unwrap_or(&e.actor);
            (uid.to_string(), e.tenant_id.clone())
        });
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
                created_at: amf_store::iso_from_ts(e.ts_s),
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

    let is_admin = id.role == "admin";
    let mut runs: Vec<RunListItem> = runs_by_trace
        .into_values()
        .filter(|r| {
            if let Some(owner) = trace_owner.get(&r.trace_id) {
                if !is_admin && owner.0 != id.sub {
                    return false;
                }
            }
            if let Some(filter) = q.conversation_id.as_deref() {
                let conv_matches = trace_conv
                    .get(&r.trace_id)
                    .map(|c| c == filter || c.ends_with(&format!(":{filter}")))
                    .unwrap_or(false);
                if !conv_matches {
                    return false;
                }
            }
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
    if id.role != "admin" {
        let owned_by_other = trace_events.iter().any(|e| {
            if e.actor != id.sub {
                return true;
            }
            if let Some(d) = &e.detail {
                if let Some(conv) = d.get("conversation_id").and_then(Value::as_str) {
                    let parts: Vec<&str> = conv.split(':').collect();
                    if parts.len() == 4 {
                        return parts[2] != id.sub;
                    }
                }
            }
            false
        });
        if owned_by_other {
            return error_json(
                StatusCode::NOT_FOUND,
                json!(format!("Trace {trace_id} not found")),
            );
        }
    }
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
    chrono_iso_placeholder(ts_s)
}

fn chrono_iso_placeholder(ts_s: f64) -> String {
    let secs = ts_s as i64;
    chrono_lite_iso(secs)
}

fn chrono_lite_iso(secs: i64) -> String {
    // YYYY-MM-DDTHH:MM:SS+00:00
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}+00:00",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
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

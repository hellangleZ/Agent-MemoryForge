use axum::{
    extract::{Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive},
        IntoResponse, Response, Sse,
    },
    routing::{get, post},
    Json, Router,
};
use futures::stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, convert::Infallible, sync::Arc};

use crate::manager::{FullChainError, FullChainManager, ManagedService};

#[derive(Clone)]
pub struct FullChainState {
    pub manager: Arc<FullChainManager>,
    pub jwt_secret: String,
    pub jwt_alg: String,
    pub jwt_audience: String,
    pub auth: Option<Arc<dyn amf_store::AuthStore>>,
}

impl FullChainState {
    pub fn from_env() -> Self {
        Self {
            manager: FullChainManager::new(crate::manager::FullChainConfig::from_env(None)),
            jwt_secret: std::env::var("AUTH_JWT_SECRET").unwrap_or_else(|_| "dev-secret".into()),
            jwt_alg: std::env::var("AUTH_JWT_ALG").unwrap_or_else(|_| "HS256".into()),
            jwt_audience: std::env::var("AUTH_JWT_AUDIENCE").unwrap_or_else(|_| "portal".into()),
            auth: None,
        }
    }
}

/// Routes owned by Worker D: `/healthz` + 8 `/v1/full-chain/*` endpoints (9 total).
/// Note: these routes are merged OUTSIDE `amf-api`'s service/JWT `auth_middleware`;
/// authentication/RBAC matches Python `core_routes.py` (see `authorize_full_chain`).
pub fn router(state: Arc<FullChainState>) -> Router<Arc<FullChainState>> {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/full-chain/dependencies", get(full_chain_dependencies))
        .route("/v1/full-chain/status", get(full_chain_status))
        .route("/v1/full-chain/services", get(full_chain_services))
        .route("/v1/full-chain/stop", post(full_chain_stop))
        .route("/v1/full-chain/logs", get(full_chain_logs))
        .route("/v1/full-chain/logs/stream", get(full_chain_logs_stream))
        .route("/v1/full-chain/start", post(full_chain_start))
        .route("/v1/full-chain/restart", post(full_chain_restart))
        .with_state(state)
}

async fn healthz() -> Json<Value> {
    Json(json!({"ok": true}))
}

#[derive(Debug, Deserialize)]
pub struct FullChainStartRequest {
    #[serde(default = "default_memory_port")]
    pub memory_port: u16,
    #[serde(default = "default_gateway_port")]
    pub gateway_port: u16,
    #[serde(default = "default_memory_url")]
    pub memory_url: String,
    #[serde(default)]
    pub verbose: bool,
    #[serde(default)]
    pub start_distill_worker: bool,
    #[serde(default)]
    pub restart: bool,
    #[serde(default = "default_true")]
    pub require_dependencies_healthy: bool,
}

impl Default for FullChainStartRequest {
    fn default() -> Self {
        Self {
            memory_port: default_memory_port(),
            gateway_port: default_gateway_port(),
            memory_url: default_memory_url(),
            verbose: false,
            start_distill_worker: false,
            restart: false,
            require_dependencies_healthy: true,
        }
    }
}

fn default_memory_port() -> u16 {
    8001
}
fn default_gateway_port() -> u16 {
    8080
}
fn default_memory_url() -> String {
    "http://127.0.0.1:8001".into()
}
fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    service: String,
    #[serde(default = "default_tail")]
    tail: i64,
    #[serde(default = "default_interval")]
    interval_s: f64,
    #[serde(default = "default_max_events")]
    max_events: usize,
}

fn default_tail() -> i64 {
    200
}
fn default_interval() -> f64 {
    1.0
}
fn default_max_events() -> usize {
    200
}

fn error_response(err: FullChainError) -> Response {
    (
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"detail": err.to_string()})),
    )
        .into_response()
}

/// Scaffold stub authorization matching Python `_full_chain_action_dep`.
/// Worker D may tighten dependency probes and port validation inside `crates/amf-fullchain`.
async fn authorize_full_chain(
    state: &FullChainState,
    headers: &axum::http::HeaderMap,
    action: &str,
) -> Result<HashMap<String, String>, FullChainError> {
    if std::env::var("FULL_CHAIN_CONTROL_ENABLED").ok().as_deref() != Some("1") {
        return Err(FullChainError::Forbidden(
            "Full-chain control disabled".into(),
        ));
    }
    if let Ok(expected) = std::env::var("AGENT_GATEWAY_API_KEY") {
        if !expected.is_empty() {
            let supplied = headers
                .get("x-api-key")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if supplied != expected {
                return Err(FullChainError::Forbidden("Unauthorized".into()));
            }
        }
    }
    let ws = headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FullChainError::InvalidInput("Missing x-workspace-id".into()))?;
    let id = match &state.auth {
        Some(store) => amf_store::resolve_portal_identity(
            headers,
            &state.jwt_secret,
            &state.jwt_alg,
            &state.jwt_audience,
            store.as_ref(),
        )
        .await
        .map_err(|e| FullChainError::Forbidden(e.to_string()))?,
        None => {
            let token = amf_store::bearer_or_cookie_token(headers)
                .map_err(|e| FullChainError::Forbidden(e.to_string()))?;
            let claims = amf_store::decode_portal_access_token(
                &state.jwt_secret,
                &state.jwt_alg,
                &state.jwt_audience,
                &token,
            )
            .map_err(|e| FullChainError::Forbidden(e.to_string()))?;
            let sub = claims
                .get("sub")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let tenant = claims
                .get("tenant_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let role = if tenant == "admin"
                || tenant.starts_with("admin_")
                || tenant.starts_with("admin:")
            {
                "admin".to_string()
            } else {
                "user".to_string()
            };
            amf_store::PortalIdentity {
                sub,
                tenant_id: tenant,
                role,
            }
        }
    };
    let mut platform_tenants: Vec<String> = std::env::var("PLATFORM_ADMIN_TENANTS")
        .or_else(|_| std::env::var("PORTAL_PLATFORM_ADMIN_TENANTS"))
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    platform_tenants.push("admin".into());
    if id.role != "admin" || !platform_tenants.contains(&id.tenant_id) {
        return Err(FullChainError::Forbidden("platform admin required".into()));
    }
    if let Some(allowed) = std::env::var("FULL_CHAIN_CONTROL_ALLOWED_TENANTS")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let list: Vec<&str> = allowed.split(',').map(str::trim).collect();
        if !list.contains(&id.tenant_id.as_str()) {
            return Err(FullChainError::Forbidden("tenant not allowed".into()));
        }
    }
    if let Some(allowed) = std::env::var("FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let list: Vec<&str> = allowed.split(',').map(str::trim).collect();
        if !list.contains(&ws) {
            return Err(FullChainError::Forbidden("workspace not allowed".into()));
        }
    }
    if let Some(allowed) = std::env::var("FULL_CHAIN_CONTROL_ALLOWED_ACTIONS")
        .ok()
        .filter(|s| !s.trim().is_empty())
    {
        let list: Vec<&str> = allowed.split(',').map(str::trim).collect();
        if !list.contains(&action) {
            return Err(FullChainError::Forbidden("action not allowed".into()));
        }
    }
    Ok(HashMap::from([
        ("tenant_id".to_string(), id.tenant_id),
        ("workspace_id".to_string(), ws.to_string()),
        ("action".to_string(), action.to_string()),
    ]))
}

async fn full_chain_dependencies(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "services").await {
        return error_response(e);
    }
    let deps = probe_dependencies().await;
    let mut all_ok = true;
    for v in deps.values() {
        if v.get("ok").and_then(|b| b.as_bool()) != Some(true) {
            all_ok = false;
        }
    }
    if !all_ok {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "one or more dependencies not ready", "dependencies": deps})),
        )
            .into_response();
    }
    Json(json!({"status": "success", "data": deps})).into_response()
}

async fn probe_dependencies() -> HashMap<&'static str, Value> {
    let mut out = HashMap::new();
    let mem_url =
        std::env::var("MEMORY_SERVICE_URL").unwrap_or_else(|_| "http://127.0.0.1:8001".into());
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_millis(800))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let mem_ok = client
        .get(format!("{}/health", mem_url.trim_end_matches('/')))
        .send()
        .await
        .map(|r| r.status().is_success())
        .unwrap_or(false);
    out.insert("memory", json!({"ok": mem_ok}));
    out.insert(
        "redis",
        json!({"ok": false, "detail": "pending worker D redis health"}),
    );
    out.insert(
        "neo4j",
        json!({"ok": false, "detail": "pending worker D neo4j health"}),
    );
    out.insert(
        "embedding",
        json!({"ok": false, "detail": "pending worker D embedding health"}),
    );
    out
}

async fn full_chain_status(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "status").await {
        return error_response(e);
    }
    let running = state.manager.status().await;
    let map: serde_json::Map<String, Value> = running
        .into_iter()
        .map(|(k, v)| (k, v.to_python_status()))
        .collect();
    Json(json!({"status": "success", "data": Value::Object(map)})).into_response()
}

async fn full_chain_services(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "services").await {
        return error_response(e);
    }
    Json(json!({"status": "success", "data": {"services": state.manager.known_services()}}))
        .into_response()
}

async fn full_chain_stop(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "stop").await {
        return error_response(e);
    }
    state.manager.stop_all().await;
    Json(json!({"status": "success"})).into_response()
}

fn tail_lines(path: &std::path::Path, tail: usize) -> Option<Vec<String>> {
    let text = std::fs::read_to_string(path).ok()?;
    let lines: Vec<String> = text.lines().map(str::to_string).collect();
    let start = lines.len().saturating_sub(tail);
    Some(lines[start..].to_vec())
}

async fn full_chain_logs(
    State(state): State<Arc<FullChainState>>,
    Query(q): Query<LogsQuery>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "logs").await {
        return error_response(e);
    }
    let Some(path) = state.manager.logs_path(&q.service) else {
        return error_response(FullChainError::NotFound("log not found".into()));
    };
    let tail = q.tail.clamp(1, 2000) as usize;
    let lines = tail_lines(&path, tail).unwrap_or_default();
    Json(json!({"status": "success", "data": {"service": q.service, "logs": lines}}))
        .into_response()
}

async fn full_chain_logs_stream(
    State(state): State<Arc<FullChainState>>,
    Query(q): Query<LogsQuery>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "logs_stream").await {
        return error_response(e);
    }
    let Some(path) = state.manager.logs_path(&q.service) else {
        return error_response(FullChainError::NotFound("log not found".into()));
    };
    let tail = q.tail.max(0) as usize;
    let max_events = q.max_events.max(1);
    let interval_ms = (q.interval_s.max(0.0) * 1000.0) as u64;
    let lines = tail_lines(&path, tail).unwrap_or_default();
    let events: Vec<Result<Event, Infallible>> = lines
        .into_iter()
        .take(max_events)
        .map(|line| Ok(Event::default().data(line)))
        .collect();
    let stream: futures::stream::Iter<std::vec::IntoIter<Result<Event, Infallible>>> =
        stream::iter(events);
    let _ = interval_ms;
    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

fn build_services(req: &FullChainStartRequest) -> Vec<ManagedService> {
    let cwd = std::env::current_dir().unwrap_or_default();
    let mut list = vec![
        ManagedService {
            name: "memory_service".into(),
            cmd: vec![
                "amf".into(),
                "serve".into(),
                "--port".into(),
                req.memory_port.to_string(),
            ],
            cwd: cwd.clone(),
            env: serde_json::Map::new(),
        },
        ManagedService {
            name: "gateway".into(),
            cmd: vec![
                "amf".into(),
                "serve".into(),
                "--port".into(),
                req.gateway_port.to_string(),
            ],
            cwd,
            env: serde_json::Map::new(),
        },
    ];
    if req.start_distill_worker {
        list.push(ManagedService {
            name: "distill_worker".into(),
            cmd: vec!["amf-distill-worker".into()],
            cwd: std::env::current_dir().unwrap_or_default(),
            env: serde_json::Map::new(),
        });
    }
    list
}

async fn full_chain_start(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "start").await {
        return error_response(e);
    }
    let body_bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
        .await
        .unwrap_or_default();
    let req_body: FullChainStartRequest = if body_bytes.is_empty() {
        FullChainStartRequest::default()
    } else {
        match serde_json::from_slice(&body_bytes) {
            Ok(r) => r,
            Err(e) => {
                return (
                    StatusCode::UNPROCESSABLE_ENTITY,
                    Json(json!({"detail": e.to_string()})),
                )
                    .into_response()
            }
        }
    };
    for (name, port) in [
        ("memory", req_body.memory_port),
        ("gateway", req_body.gateway_port),
    ] {
        if port < 1024 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": format!("invalid {name} port")})),
            )
                .into_response();
        }
    }
    let services = build_services(&req_body);
    let mut health_urls = HashMap::new();
    if req_body.require_dependencies_healthy {
        health_urls.insert(
            "memory_service".into(),
            format!("{}/health", req_body.memory_url.trim_end_matches('/')),
        );
        health_urls.insert(
            "gateway".into(),
            format!("http://127.0.0.1:{}/health", req_body.gateway_port),
        );
    }
    let result = if req_body.restart {
        state
            .manager
            .restart_group(&services, !req_body.verbose, &health_urls, 10.0)
            .await
    } else {
        state
            .manager
            .start_group(&services, !req_body.verbose, &health_urls, 10.0, true)
            .await
    };
    match result {
        Ok(started) => {
            let data: serde_json::Map<String, Value> = started
                .into_iter()
                .map(|(k, v)| {
                    (
                        k,
                        json!({
                            "pid": v.pid,
                            "log_path": v.log_path.as_ref().map(|p| p.display().to_string()),
                        }),
                    )
                })
                .collect();
            Json(json!({"status": "success", "data": Value::Object(data)})).into_response()
        }
        Err(e) => error_response(e),
    }
}

async fn full_chain_restart(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    if let Err(e) = authorize_full_chain(&state, req.headers(), "restart").await {
        return error_response(e);
    }
    full_chain_start_inner_restart(&state).await
}

async fn full_chain_start_inner_restart(state: &FullChainState) -> Response {
    // Scaffold minimal restart handler; Worker D owns full request body parity.
    let services = build_services(&FullChainStartRequest::default());
    state.manager.stop_all().await;
    match state
        .manager
        .start_group(&services, true, &HashMap::new(), 10.0, true)
        .await
    {
        Ok(started) => {
            let data: serde_json::Map<String, Value> = started
                .into_iter()
                .map(|(k, v)| (k, json!({"pid": v.pid})))
                .collect();
            Json(json!({"status": "success", "data": Value::Object(data)})).into_response()
        }
        Err(e) => error_response(e),
    }
}

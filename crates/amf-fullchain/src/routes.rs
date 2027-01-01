//! `/healthz` and `/v1/full-chain/*` HTTP endpoints matching Python `core_routes.py`.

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
use parking_lot::Mutex as StdMutex;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use std::{collections::HashMap, convert::Infallible, path::Path, sync::Arc, time::Duration};

use crate::{
    dependencies,
    manager::{FullChainConfig, FullChainError, FullChainManager, ManagedService},
};

#[derive(Clone)]
pub struct FullChainState {
    pub manager: Arc<FullChainManager>,
    pub jwt_secret: String,
    pub jwt_alg: String,
    pub jwt_audience: String,
    pub auth: Option<Arc<dyn amf_store::AuthStore>>,
    pub obs: Option<Arc<dyn amf_store::ObsStore>>,
    scoped_managers: Arc<StdMutex<HashMap<String, Arc<FullChainManager>>>>,
}

impl FullChainState {
    pub fn from_env() -> Self {
        Self::new(FullChainManager::new(FullChainConfig::from_env(None)))
    }

    pub fn new(manager: Arc<FullChainManager>) -> Self {
        Self {
            manager,
            jwt_secret: std::env::var("AUTH_JWT_SECRET").unwrap_or_else(|_| "dev-secret".into()),
            jwt_alg: std::env::var("AUTH_JWT_ALG").unwrap_or_else(|_| "HS256".into()),
            jwt_audience: std::env::var("AUTH_JWT_AUDIENCE").unwrap_or_else(|_| "portal".into()),
            auth: None,
            obs: None,
            scoped_managers: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    fn scoped_manager(&self, tenant_id: &str, workspace_id: &str) -> Arc<FullChainManager> {
        let scope = crate::manager::scope_slug(tenant_id, workspace_id);
        {
            let g = self.scoped_managers.lock();
            if let Some(m) = g.get(&scope) {
                return m.clone();
            }
        }
        // `self.manager.for_scope` matches Python `_full_chain_manager_for_ctx`:
        // scope `t_{_slug(tenant)}__ws_{_slug(ws)}`,
        // logs_dir `{repo_root}/logs/full_chain/{scope}`,
        // pid_dir `{repo_root}/.runtime/full_chain/{scope}`.
        let m = self.manager.for_scope(tenant_id, workspace_id);
        self.scoped_managers.lock().insert(scope, m.clone());
        m
    }
}

/// Routes owned by Worker D: `/healthz` + 8 `/v1/full-chain/*` endpoints (9 total).
/// Authentication/RBAC matches Python `core_routes.py` + `portal_helpers.py` `_require_full_chain_rbac`.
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

#[derive(Debug, Clone, Deserialize)]
pub struct FullChainStartRequest {
    #[serde(default = "default_memory_port", deserialize_with = "de_lax_i64")]
    pub memory_port: i64,
    #[serde(default = "default_gateway_port", deserialize_with = "de_lax_i64")]
    pub gateway_port: i64,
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

fn default_memory_port() -> i64 {
    8001
}
fn default_gateway_port() -> i64 {
    8080
}
fn default_memory_url() -> String {
    "http://127.0.0.1:8001".into()
}
fn default_true() -> bool {
    true
}

fn de_lax_i64<'de, D>(d: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct LaxI64;
    impl<'de> serde::de::Visitor<'de> for LaxI64 {
        type Value = i64;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("an integer")
        }
        fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<i64, E> {
            Ok(v)
        }
        fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<i64, E> {
            i64::try_from(v).map_err(|_| E::custom("integer out of range"))
        }
        fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<i64, E> {
            if v.is_finite() && v.fract() == 0.0 && v >= i64::MIN as f64 && v <= i64::MAX as f64 {
                Ok(v as i64)
            } else {
                Err(E::custom("expected an integer without fractional part"))
            }
        }
        fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<i64, E> {
            v.trim()
                .parse::<i64>()
                .map_err(|_| E::custom("invalid integer"))
        }
    }
    d.deserialize_any(LaxI64)
}

#[derive(Debug, Deserialize)]
struct LogsQuery {
    service: String,
    #[serde(default = "default_tail")]
    tail: i64,
    #[serde(default = "default_interval")]
    interval_s: f64,
    #[serde(default = "default_max_events")]
    max_events: i64,
}

fn default_tail() -> i64 {
    200
}
fn default_interval() -> f64 {
    1.0
}
fn default_max_events() -> i64 {
    200
}

fn error_response(err: FullChainError) -> Response {
    (
        StatusCode::from_u16(err.status_code()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"detail": err.to_string()})),
    )
        .into_response()
}

fn http_error(status: u16, detail: impl Into<String>) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(json!({"detail": detail.into()})),
    )
        .into_response()
}

struct FullChainCtx {
    tenant_id: String,
    workspace_id: String,
    actor: String,
    action: String,
}

/// Python `_require_api_key` + `_bearer_token_from_headers` + `_require_workspace_id`
/// + `_me_from_access_token` + `_is_platform_admin` + `_require_full_chain_rbac` + action dep.
async fn authorize_full_chain(
    state: &FullChainState,
    headers: &axum::http::HeaderMap,
    action: &str,
) -> Result<FullChainCtx, FullChainError> {
    // 1) `Depends(_require_api_key)` — 401 when AGENT_GATEWAY_API_KEY is set and mismatched.
    let expected_key = std::env::var("AGENT_GATEWAY_API_KEY")
        .ok()
        .filter(|s| !s.is_empty());
    if let Some(expected) = &expected_key {
        let supplied = headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if supplied != expected.as_str() {
            return Err(FullChainError::Unauthorized("Unauthorized".into()));
        }
    }

    // 2) `Depends(_bearer_token_from_headers)` — 401 if missing/malformed.
    let token = amf_store::bearer_or_cookie_token(headers)
        .map_err(|e| FullChainError::Unauthorized(e.message().to_string()))?;

    // 3) `Depends(_require_workspace_id)` — 400 if missing/empty.
    let ws = headers
        .get("x-workspace-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| FullChainError::InvalidInput("Missing x-workspace-id".into()))?
        .to_string();

    // 4) `_me_from_access_token` — 401 on invalid token or missing sub/tenant_id.
    let claims = amf_store::decode_portal_access_token(
        &state.jwt_secret,
        &state.jwt_alg,
        &state.jwt_audience,
        &token,
    )
    .map_err(|_| FullChainError::Unauthorized("Invalid access token".into()))?;
    let sub = claims
        .get("sub")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let tenant_id = claims
        .get("tenant_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if sub.is_empty() || tenant_id.is_empty() {
        return Err(FullChainError::Unauthorized("Invalid access token".into()));
    }

    // 5) `_require_full_chain_rbac` -> `_is_platform_admin`.
    let role = resolve_role(state, &sub, &tenant_id).await;
    let platform_tenants = platform_admin_tenants();
    if role != "admin" || !platform_tenants.iter().any(|t| t == &tenant_id) {
        return Err(FullChainError::Forbidden("platform admin required".into()));
    }

    if let Some(allowed) = env_allowlist("FULL_CHAIN_CONTROL_ALLOWED_TENANTS") {
        if !allowed.iter().any(|t| t == &tenant_id) {
            return Err(FullChainError::Forbidden("tenant not allowed".into()));
        }
    }
    if let Some(allowed) = env_allowlist("FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES") {
        if !allowed.iter().any(|t| t == &ws) {
            return Err(FullChainError::Forbidden("workspace not allowed".into()));
        }
    }
    if let Some(allowed) = env_allowlist("FULL_CHAIN_CONTROL_ALLOWED_ACTIONS") {
        if !allowed.iter().any(|t| t == action) {
            return Err(FullChainError::Forbidden("action not allowed".into()));
        }
    }

    Ok(FullChainCtx {
        tenant_id,
        workspace_id: ws,
        actor: sub,
        action: action.to_string(),
    })
}

async fn resolve_role(state: &FullChainState, sub: &str, tenant_id: &str) -> String {
    if let Some(store) = &state.auth {
        if let Ok(Some(user)) = store.get_user(sub).await {
            let r = user.role.trim().to_ascii_lowercase();
            if !r.is_empty() {
                return if r == "admin" { "admin" } else { "user" }.to_string();
            }
        }
    }
    if is_admin_tenant(tenant_id) {
        "admin".to_string()
    } else {
        "user".to_string()
    }
}

fn is_admin_tenant(tenant_id: &str) -> bool {
    let t = tenant_id.trim();
    t == "admin" || t.starts_with("admin_") || t.starts_with("admin:")
}

fn platform_admin_tenants() -> Vec<String> {
    let raw = std::env::var("PLATFORM_ADMIN_TENANTS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("PORTAL_PLATFORM_ADMIN_TENANTS").ok());
    let mut out = vec!["admin".to_string()];
    if let Some(r) = raw {
        for item in r.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !out.iter().any(|x| x == item) {
                out.push(item.to_string());
            }
        }
    }
    out
}

fn env_allowlist(name: &str) -> Option<Vec<String>> {
    let raw = std::env::var(name).ok()?;
    let list: Vec<String> = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if list.is_empty() {
        None
    } else {
        Some(list)
    }
}

fn require_control_enabled() -> Result<(), FullChainError> {
    let enabled = std::env::var("FULL_CHAIN_CONTROL_ENABLED")
        .map(|v| v == "1")
        .unwrap_or(false);
    if !enabled {
        return Err(FullChainError::Forbidden(
            "Full-chain control disabled".into(),
        ));
    }
    Ok(())
}

async fn audit_full_chain(
    state: &FullChainState,
    ctx: &FullChainCtx,
    resource: &str,
    ok: bool,
    detail: Option<Map<String, Value>>,
) {
    if let Some(obs) = &state.obs {
        let now_s = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let detail_map = detail.map(|d| {
            amf_store::redact_value(&Value::Object(d), 5000)
                .as_object()
                .cloned()
        });
        let detail_map = detail_map.flatten();
        let ev = amf_store::AuditEvent {
            ts_s: now_s,
            tenant_id: ctx.tenant_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            actor: ctx.actor.clone(),
            action: format!("full_chain.{}", ctx.action),
            resource: resource.to_string(),
            ok,
            detail: detail_map,
        };
        if let Err(e) = obs.record_audit(ev).await {
            tracing::debug!(error = %e, "full_chain audit record failed");
        }
    }
}

async fn full_chain_dependencies(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "services").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    let (deps, failing) = dependencies::probe_all().await;
    if let Some(first) = failing.first() {
        audit_full_chain(&state, &ctx, "full_chain", false, None).await;
        return http_error(
            503,
            format!(
                "dependency {first} not ready: {}",
                dependencies::dependency_detail(&deps, first)
            ),
        );
    }
    audit_full_chain(&state, &ctx, "full_chain", true, None).await;
    Json(json!({"status": "success", "data": deps})).into_response()
}

async fn full_chain_status(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "status").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    let mgr = state.scoped_manager(&ctx.tenant_id, &ctx.workspace_id);
    let running = mgr.status().await;
    let services: Vec<String> = running.keys().cloned().collect();
    let map: Map<String, Value> = running
        .into_iter()
        .map(|(k, v)| (k, v.to_python_status()))
        .collect();
    audit_full_chain(
        &state,
        &ctx,
        "full_chain",
        true,
        Some(Map::from_iter([("services".into(), json!(services))])),
    )
    .await;
    Json(json!({"status": "success", "data": Value::Object(map)})).into_response()
}

async fn full_chain_services(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "services").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    audit_full_chain(&state, &ctx, "full_chain", true, None).await;
    Json(json!({"status": "success", "data": {"services": state.manager.known_services()}}))
        .into_response()
}

async fn full_chain_stop(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "stop").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    state
        .scoped_manager(&ctx.tenant_id, &ctx.workspace_id)
        .stop_all()
        .await;
    audit_full_chain(&state, &ctx, "full_chain", true, None).await;
    Json(json!({"status": "success"})).into_response()
}

fn split_python_lines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut cur));
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => {
                out.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn tail_lines(path: &Path, tail: i64) -> Result<Vec<String>, std::io::Error> {
    let text = std::fs::read_to_string(path)?;
    let lines = split_python_lines(&text);
    if tail > 0 {
        let n = (tail as usize).min(lines.len());
        Ok(lines[lines.len() - n..].to_vec())
    } else {
        Ok(lines)
    }
}

async fn full_chain_logs(
    State(state): State<Arc<FullChainState>>,
    Query(q): Query<LogsQuery>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "logs").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    let tail = q.tail.clamp(1, 2000);
    let mgr = state.scoped_manager(&ctx.tenant_id, &ctx.workspace_id);
    let Some(path) = mgr.logs_path(&q.service) else {
        return http_error(404, "log not found");
    };
    let lines = match tail_lines(&path, tail) {
        Ok(l) => l,
        Err(_) => return http_error(404, "log not found"),
    };
    audit_full_chain(
        &state,
        &ctx,
        &format!("full_chain:{}", q.service),
        true,
        Some(Map::from_iter([("tail".into(), json!(tail))])),
    )
    .await;
    Json(json!({"status": "success", "data": {"service": q.service, "logs": lines}}))
        .into_response()
}

async fn full_chain_logs_stream(
    State(state): State<Arc<FullChainState>>,
    Query(q): Query<LogsQuery>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "logs_stream").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    let mgr = state.scoped_manager(&ctx.tenant_id, &ctx.workspace_id);
    let Some(path) = mgr.logs_path(&q.service) else {
        return http_error(404, "log not found");
    };
    let tail = q.tail.max(0);
    let max_events = q.max_events.max(1);
    let interval_ms = if q.interval_s.is_finite() && q.interval_s > 0.0 {
        (q.interval_s.min(30.0) * 1000.0).round() as u64
    } else {
        0
    };
    let lines: Vec<String> = tail_lines(&path, tail)
        .unwrap_or_default()
        .into_iter()
        .take(max_events as usize)
        .collect();
    audit_full_chain(
        &state,
        &ctx,
        &format!("full_chain:{}", q.service),
        true,
        None,
    )
    .await;

    // Python yields `data: <line>\n\n` for each line and sleeps `interval_s` only BETWEEN
    // lines (returns immediately after `emitted >= max_events`).
    let s = async_stream_like(lines, interval_ms);
    Sse::new(s).keep_alive(KeepAlive::default()).into_response()
}

fn async_stream_like(
    lines: Vec<String>,
    interval_ms: u64,
) -> impl futures::Stream<Item = Result<Event, Infallible>> + Send + 'static {
    futures::stream::unfold(
        (0usize, lines, interval_ms),
        |(idx, lines, interval_ms)| async move {
            let line = lines.get(idx)?.clone();
            if idx > 0 && interval_ms > 0 {
                tokio::time::sleep(Duration::from_millis(interval_ms)).await;
            }
            Some((
                Ok::<Event, Infallible>(Event::default().data(line)),
                (idx + 1, lines, interval_ms),
            ))
        },
    )
}

fn validate_port(value: i64, name: &str) -> Result<(), FullChainError> {
    if !(1024..=65535).contains(&value) {
        return Err(FullChainError::InvalidInput(format!("invalid {name} port")));
    }
    Ok(())
}

fn find_sibling_binary(name: &str, override_env: &str) -> String {
    if let Ok(p) = std::env::var(override_env) {
        if !p.trim().is_empty() {
            return p;
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let sibling = dir.join(name);
            if sibling.is_file() {
                return sibling.display().to_string();
            }
        }
    }
    name.to_string()
}

fn build_services(req: &FullChainStartRequest, mgr: &FullChainManager) -> Vec<ManagedService> {
    let key = ["AGENT_MEMORY_SERVICE_API_KEY", "MEMORY_SERVICE_API_KEY"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty());
    build_services_with_key(req, mgr, key.as_deref())
}

fn build_services_with_key(
    req: &FullChainStartRequest,
    mgr: &FullChainManager,
    service_key: Option<&str>,
) -> Vec<ManagedService> {
    let cwd = mgr.repo_root();
    let amf_bin = find_sibling_binary("amf", "AMF_FULL_CHAIN_AMF_BIN");
    let worker_bin = find_sibling_binary("amf-distill-worker", "AMF_FULL_CHAIN_WORKER_BIN");
    let mem_url = format!("http://127.0.0.1:{}", req.memory_port);

    let mut memory_env = Map::new();
    memory_env.insert("AMF_HOST".into(), Value::String("0.0.0.0".into()));
    memory_env.insert(
        "AMF_PORT".into(),
        Value::String(req.memory_port.to_string()),
    );
    // Clear MEMORY_SERVICE_URL/AMF_GATEWAY_UPSTREAM inherited from a gateway parent so the
    // spawned memory service never proxies /v1/memory/* to itself. `crates/amf-server/src/main.rs`
    // binds `--upstream-url` only to `AMF_GATEWAY_UPSTREAM` and filters empty strings, so `""`
    // clears the inherited upstream without creating an `Some("")` upstream.
    memory_env.insert("MEMORY_SERVICE_URL".into(), Value::String(String::new()));
    memory_env.insert("AMF_GATEWAY_UPSTREAM".into(), Value::String(String::new()));

    // Guarantee both spawned services share a non-empty service key and never shadow
    // `AGENT_MEMORY_SERVICE_API_KEY` with an empty `MEMORY_SERVICE_API_KEY` (audit H10:
    // `lib.rs` checks `MEMORY_SERVICE_API_KEY` before `AGENT_MEMORY_SERVICE_API_KEY`).
    if let Some(key) = service_key {
        memory_env.insert(
            "MEMORY_SERVICE_API_KEY".into(),
            Value::String(key.to_string()),
        );
        memory_env.insert(
            "AGENT_MEMORY_SERVICE_API_KEY".into(),
            Value::String(key.to_string()),
        );
    } else {
        // Parent has neither key set: remove any empty shadowing key rather than set `""`.
        memory_env.insert("MEMORY_SERVICE_API_KEY".into(), Value::Null);
    }

    let mut gateway_env = Map::new();
    gateway_env.insert("AMF_HOST".into(), Value::String("0.0.0.0".into()));
    gateway_env.insert(
        "AMF_PORT".into(),
        Value::String(req.gateway_port.to_string()),
    );
    gateway_env.insert("MEMORY_SERVICE_URL".into(), Value::String(mem_url.clone()));
    gateway_env.insert(
        "AMF_GATEWAY_UPSTREAM".into(),
        Value::String(mem_url.clone()),
    );
    if let Some(key) = service_key {
        gateway_env.insert(
            "MEMORY_SERVICE_API_KEY".into(),
            Value::String(key.to_string()),
        );
        gateway_env.insert(
            "AGENT_MEMORY_SERVICE_API_KEY".into(),
            Value::String(key.to_string()),
        );
    } else {
        gateway_env.insert("MEMORY_SERVICE_API_KEY".into(), Value::Null);
    }

    let mut list = vec![
        ManagedService {
            name: "memory_service".into(),
            cmd: vec![
                amf_bin.clone(),
                "serve".into(),
                "--host".into(),
                "0.0.0.0".into(),
                "--port".into(),
                req.memory_port.to_string(),
            ],
            cwd: cwd.clone(),
            env: memory_env,
        },
        ManagedService {
            name: "gateway".into(),
            cmd: vec![
                amf_bin,
                "serve".into(),
                "--host".into(),
                "0.0.0.0".into(),
                "--port".into(),
                req.gateway_port.to_string(),
            ],
            cwd: cwd.clone(),
            env: gateway_env,
        },
    ];
    if req.start_distill_worker {
        let mut w_env = Map::new();
        w_env.insert("MEMORY_SERVICE_URL".into(), Value::String(mem_url));
        list.push(ManagedService {
            name: "distill_worker".into(),
            cmd: vec![worker_bin],
            cwd,
            env: w_env,
        });
    }
    list
}

async fn parse_start_body(req: axum::extract::Request) -> Result<FullChainStartRequest, Response> {
    let body_bytes = axum::body::to_bytes(req.into_body(), 64 * 1024)
        .await
        .map_err(|e| http_error(400, format!("invalid request body: {e}")))?;
    if body_bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(FullChainStartRequest::default());
    }
    let value: Value = serde_json::from_slice(&body_bytes)
        .map_err(|e| http_error(422, format!("Invalid JSON body: {e}")))?;
    if !value.is_object() {
        return Err(http_error(422, "JSON object body required"));
    }
    serde_json::from_value::<FullChainStartRequest>(value)
        .map_err(|e| http_error(422, format!("Invalid request payload: {e}")))
}

async fn wait_http_ok(url: &str, timeout_s: f64) -> bool {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(300))
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());
    let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_s.max(0.5));
    while std::time::Instant::now() < deadline {
        if let Ok(resp) = client.get(url).send().await {
            let code = resp.status().as_u16();
            if (200..300).contains(&code) || (400..500).contains(&code) {
                return true;
            }
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    false
}

async fn full_chain_start_inner(
    state: &FullChainState,
    ctx: &FullChainCtx,
    req_body: FullChainStartRequest,
) -> Response {
    if let Err(e) = validate_port(req_body.memory_port, "memory") {
        return error_response(e);
    }
    if let Err(e) = validate_port(req_body.gateway_port, "gateway") {
        return error_response(e);
    }
    if req_body.require_dependencies_healthy
        && !crate::manager::is_safe_health_check_url(&req_body.memory_url)
    {
        return error_response(FullChainError::InvalidInput(
            "invalid memory_url: only http/https URLs without userinfo are allowed".into(),
        ));
    }
    let mgr = state.scoped_manager(&ctx.tenant_id, &ctx.workspace_id);
    let services = build_services(&req_body, &mgr);

    if req_body.restart {
        // Python sets `restart=True` in payload (FullChainManager tracks restart intent);
        // perform an actual stop of the target services before starting them.
        for svc in &services {
            let _ = mgr.stop(&svc.name, 5.0).await;
        }
    }

    let started = match mgr
        .start_group(&services, !req_body.verbose, &HashMap::new(), 10.0, true)
        .await
    {
        Ok(s) => s,
        Err(e) => return error_response(e),
    };

    if req_body.require_dependencies_healthy {
        let mem_url = format!("{}/health", req_body.memory_url.trim_end_matches('/'));
        let gw_url = format!("http://127.0.0.1:{}/health", req_body.gateway_port);
        let mem_ok = wait_http_ok(&mem_url, 15.0).await;
        let gw_ok = if mem_ok {
            wait_http_ok(&gw_url, 15.0).await
        } else {
            false
        };
        if !mem_ok || !gw_ok {
            // Roll back spawned processes on failed readiness so requests never leak servers.
            mgr.stop_all().await;
            let failed = if !mem_ok {
                format!("service not ready: {mem_url}")
            } else {
                format!("service not ready: {gw_url}")
            };
            audit_full_chain(state, ctx, "full_chain", false, None).await;
            return error_response(FullChainError::Unavailable(failed));
        }
    }

    let mut detail_services = Vec::new();
    let mut data = Map::new();
    for (k, v) in &started {
        detail_services.push(k.clone());
        data.insert(
            k.clone(),
            json!({
                "pid": v.pid,
                "log_path": v.log_path.as_ref().map(|p| p.display().to_string()),
            }),
        );
    }
    audit_full_chain(
        state,
        ctx,
        "full_chain",
        true,
        Some(Map::from_iter([(
            "services".into(),
            json!(detail_services),
        )])),
    )
    .await;
    Json(json!({"status": "success", "data": Value::Object(data)})).into_response()
}

async fn full_chain_start(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "start").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    let req_body = match parse_start_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    full_chain_start_inner(&state, &ctx, req_body).await
}

async fn full_chain_restart(
    State(state): State<Arc<FullChainState>>,
    req: axum::extract::Request,
) -> Response {
    let ctx = match authorize_full_chain(&state, req.headers(), "restart").await {
        Ok(c) => c,
        Err(e) => return error_response(e),
    };
    if let Err(e) = require_control_enabled() {
        return error_response(e);
    }
    audit_full_chain(&state, &ctx, "full_chain", true, None).await;
    let mut req_body = match parse_start_body(req).await {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    req_body.restart = true;
    full_chain_start_inner(&state, &ctx, req_body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_python_lines_matches_splitlines() {
        assert_eq!(split_python_lines("a\nb\nc\n"), vec!["a", "b", "c"]);
        assert_eq!(split_python_lines("a\r\nb\r\nc"), vec!["a", "b", "c"]);
        assert!(split_python_lines("").is_empty());
    }

    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "amf-fc-unit-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn scoped_manager_matches_python_full_chain_dir_convention() {
        // Expected strings computed by running Python `portal_helpers._full_chain_manager_for_ctx`
        // on `/tmp/amf-src-d5519-0` (its `_REPO_ROOT` is the repository root).
        let tmp = TestDir::new();
        let root = tmp.0.as_path();
        let cfg = FullChainConfig::from_env(Some(root.to_path_buf()));
        assert_eq!(cfg.logs_dir, root.join("logs/full_chain"));
        assert_eq!(cfg.pid_dir, root.join(".runtime/full_chain"));
        assert_eq!(cfg.repo_root, root);
        let state = FullChainState::new(FullChainManager::new(cfg));

        let cases: [(&str, &str, &str); 5] = [
            ("t_acme", "ws_1", "t_t_acme__ws_ws_1"),
            ("default", "ws_default", "t_default__ws_ws_default"),
            ("团队 A/1", "ws-1.2_中文", "t_团队_A_1__ws_ws-1.2_中文"),
            ("", "", "t_unknown__ws_unknown"),
            (
                "a!@#b/c\\d:e?f*g",
                "ws (test)#1",
                "t_a___b_c_d_e_f_g__ws_ws__test__1",
            ),
        ];
        for (tenant, ws, expected_scope) in cases {
            let m = state.scoped_manager(tenant, ws);
            assert_eq!(
                m.config.logs_dir,
                root.join("logs/full_chain").join(expected_scope)
            );
            assert_eq!(
                m.config.pid_dir,
                root.join(".runtime/full_chain").join(expected_scope)
            );
            assert_eq!(m.repo_root(), root);
            assert!(m.config.logs_dir.is_dir());
            assert!(m.config.pid_dir.is_dir());
        }

        // Two scopes with distinct raw IDs that differ only after char 128 share the Python slug dir.
        let long_a = format!("{}a", "x".repeat(140));
        let long_b = format!("{}b", "x".repeat(140));
        let expected_scope = format!("t_{}__ws_{}", "x".repeat(128), "w".repeat(128));
        assert_eq!(
            crate::manager::scope_slug(&long_a, &"w".repeat(150)),
            expected_scope
        );
        assert_eq!(
            crate::manager::scope_slug(&long_b, &"w".repeat(150)),
            expected_scope
        );
        let cjk_long = format!("{}尾", "团".repeat(150));
        assert_eq!(
            crate::manager::scope_slug(&cjk_long, "ws"),
            format!("t_{}__ws_ws", "团".repeat(128))
        );
    }

    #[tokio::test]
    async fn scoped_manager_sees_python_style_pid_and_log_files() {
        let tmp = TestDir::new();
        let root = tmp.0.as_path();
        let cfg = FullChainConfig::from_env(Some(root.to_path_buf()));
        let state = FullChainState::new(FullChainManager::new(cfg));
        let m = state.scoped_manager("团队 A/1", "ws-1.2_中文");
        let expected = root
            .join("logs/full_chain")
            .join("t_团队_A_1__ws_ws-1.2_中文");
        assert_eq!(m.logs_dir(), expected);
        std::fs::write(expected.join("gateway.log"), "line1\nline2\n").unwrap();
        assert_eq!(
            m.logs_path("gateway"),
            Some(expected.join("gateway.log").canonicalize().unwrap())
        );
        assert!(m.status().await.is_empty());
    }

    #[tokio::test]
    async fn opt_in_cross_language_visibility_with_python_manager_files() {
        let Ok(root) = std::env::var("AMF_FULL_CHAIN_CROSS_TEST_ROOT") else {
            return;
        };
        let expected_pid: u32 = std::env::var("AMF_FULL_CHAIN_CROSS_TEST_PID")
            .unwrap()
            .parse()
            .unwrap();
        let root = std::path::PathBuf::from(root);
        let cfg = FullChainConfig::from_env(Some(root.clone()));
        let state = FullChainState::new(FullChainManager::new(cfg));
        let m = state.scoped_manager("团队 A/1", "ws-1.2_中文");
        let status = m.status().await;
        assert_eq!(
            status.get("gateway").map(|p| p.pid),
            Some(expected_pid),
            "Rust manager must read Python-written PID file at {:?}: {status:?}",
            m.config.pid_dir
        );
        let lp = m.logs_path("gateway").expect("log path shared with Python");
        assert_eq!(
            lp,
            root.join("logs/full_chain/t_团队_A_1__ws_ws-1.2_中文/gateway.log")
        );
    }

    #[test]
    fn spawned_memory_and_gateway_env_keys_are_coherent() {
        let tmp = TestDir::new();
        let mgr = FullChainManager::new(FullChainConfig::from_env(Some(tmp.0.clone())));
        let req = FullChainStartRequest {
            memory_port: 18081,
            gateway_port: 18080,
            ..Default::default()
        };

        let services = build_services_with_key(&req, &mgr, Some("agent-key-123"));
        let mem_env = &services[0].env;
        let gw_env = &services[1].env;
        assert_eq!(mem_env["MEMORY_SERVICE_URL"], json!(""));
        assert_eq!(mem_env["AMF_GATEWAY_UPSTREAM"], json!(""));
        assert_eq!(mem_env["MEMORY_SERVICE_API_KEY"], json!("agent-key-123"));
        assert_eq!(
            mem_env["AGENT_MEMORY_SERVICE_API_KEY"],
            json!("agent-key-123")
        );
        assert_eq!(
            gw_env["AMF_GATEWAY_UPSTREAM"],
            json!("http://127.0.0.1:18081")
        );
        assert_eq!(gw_env["MEMORY_SERVICE_API_KEY"], json!("agent-key-123"));
        assert_eq!(
            gw_env["AGENT_MEMORY_SERVICE_API_KEY"],
            json!("agent-key-123")
        );

        let services_unset = build_services_with_key(&req, &mgr, None);
        // Must never set MEMORY_SERVICE_API_KEY: "" which would shadow AGENT_MEMORY_SERVICE_API_KEY.
        assert_eq!(services_unset[0].env["MEMORY_SERVICE_API_KEY"], Value::Null);
        assert_eq!(services_unset[1].env["MEMORY_SERVICE_API_KEY"], Value::Null);
    }

    #[test]
    fn health_check_url_and_redirect_policy_are_hardened() {
        assert!(crate::manager::is_safe_health_check_url(
            "http://127.0.0.1:8001"
        ));
        assert!(crate::manager::is_safe_health_check_url(
            "https://localhost:8001/mem"
        ));
        assert!(!crate::manager::is_safe_health_check_url(
            "file:///etc/passwd"
        ));
        assert!(!crate::manager::is_safe_health_check_url(
            "ftp://127.0.0.1/x"
        ));
        assert!(!crate::manager::is_safe_health_check_url(
            "http://user:pass@127.0.0.1:8001"
        ));
        assert!(!crate::manager::is_safe_health_check_url(
            "http://user@127.0.0.1:8001"
        ));
        assert!(!crate::manager::is_safe_health_check_url("not a url"));
    }

    #[test]
    fn unknown_service_and_traversal_log_names_are_rejected() {
        let tmp = TestDir::new();
        let mut cfg = FullChainConfig::from_env(Some(tmp.0.clone()));
        cfg.logs_dir = tmp.0.join("logs");
        cfg.pid_dir = tmp.0.join("pids");
        let mgr = FullChainManager::new(cfg);
        std::fs::write(mgr.config.logs_dir.join("gateway.log"), "ok\n").unwrap();
        std::fs::write(mgr.config.logs_dir.join("evil_service.log"), "other\n").unwrap();
        assert!(mgr.logs_path("gateway").is_some());
        assert!(mgr.logs_path("memory_service").is_none());
        assert!(mgr.logs_path("evil_service").is_none());
        assert!(mgr.logs_path("nonexistent_service_xyz").is_none());
        assert!(mgr.logs_path("a..b").is_none());
        assert!(mgr.logs_path("../gateway").is_none());
        assert!(mgr.logs_path("..").is_none());
    }
}

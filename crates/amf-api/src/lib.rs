mod auth;
mod runtime_init;

use crate::auth::Claims;
pub use auth::{AuthMode, AuthPrincipal, JwtConfig};
pub use runtime_init::RuntimeStores;

use amf_contract::*;
use amf_memory_core::{dual_profile_configured, ContextPlanner, MemoryBackendHandle};
use axum::{
    extract::{Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Map, Value};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};
use subtle::ConstantTimeEq;

/// Feature switches for the three parity route groups merged into [`build_router`].
/// All default to `true` so `amf serve` serves memory + portal + chat/runs/agents + full-chain together.
#[derive(Debug, Clone)]
pub struct GatewayParityConfig {
    pub enable_portal: bool,
    pub enable_chat: bool,
    pub enable_full_chain: bool,
    pub enable_portal_shell: bool,
    pub runtime_dir: Option<PathBuf>,
}

impl Default for GatewayParityConfig {
    fn default() -> Self {
        Self {
            enable_portal: true,
            enable_chat: true,
            enable_full_chain: true,
            enable_portal_shell: true,
            runtime_dir: None,
        }
    }
}

#[derive(Clone)]
pub enum GatewayUpstream {
    Local(MemoryBackendHandle),
    Http {
        client: reqwest::Client,
        base_url: String,
        service_key: Option<String>,
        timeout: Duration,
    },
}

#[derive(Clone)]
pub struct ApiConfig {
    pub auth_mode: AuthMode,
    pub jwt: JwtConfig,
    pub service_api_key: Option<String>,
    pub allow_unauth_local_dev: bool,
    pub allow_privileged_service_actor: bool,
    pub is_production: bool,
    pub portal_config_path: Option<PathBuf>,
    pub strict_workspace_rbac: bool,
    pub default_memory_service_url: String,
    pub memory_url_allowlist: Vec<String>,
    pub request_timeout: Duration,
    pub max_body_bytes: usize,
    pub max_concurrency: usize,
    pub gateway_parity: GatewayParityConfig,
}

impl ApiConfig {
    pub fn from_env() -> Self {
        let env_name = std::env::var("APP_ENV")
            .or_else(|_| std::env::var("ENVIRONMENT"))
            .unwrap_or_default()
            .to_lowercase();
        let is_production = matches!(env_name.as_str(), "prod" | "production");
        let service_api_key = std::env::var("MEMORY_SERVICE_API_KEY")
            .or_else(|_| std::env::var("AGENT_MEMORY_SERVICE_API_KEY"))
            .ok()
            .filter(|s| !s.trim().is_empty());
        let allow_unauth_local_dev = env_bool(
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
            false,
        );
        let allow_privileged_service_actor =
            env_bool("AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR", false);
        let mode_str = std::env::var("AMF_AUTH_MODE").unwrap_or_else(|_| "unified".into());
        let auth_mode = match mode_str.trim().to_lowercase().as_str() {
            "service" | "service_key" => AuthMode::ServiceKeyOnly,
            "gateway" | "jwt" => AuthMode::JwtOnly,
            _ => AuthMode::Unified,
        };
        let jwt_secret = std::env::var("AUTH_JWT_SECRET").unwrap_or_else(|_| "dev-secret".into());
        let jwt_alg = std::env::var("AUTH_JWT_ALG").unwrap_or_else(|_| "HS256".into());
        let audience = std::env::var("AUTH_JWT_AUDIENCE").unwrap_or_else(|_| "portal".into());
        let memory_url =
            std::env::var("MEMORY_SERVICE_URL").unwrap_or_else(|_| "http://127.0.0.1:8001".into());
        let allowlist = std::env::var("AGENT_GATEWAY_MEMORY_URL_ALLOWLIST")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_base_url)
            .collect();
        let is_service_only = matches!(auth_mode, AuthMode::ServiceKeyOnly);
        let repo_root = std::env::current_dir().unwrap_or_default();
        let portal_cfg = std::env::var("PORTAL_CONFIG_PATH")
            .ok()
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_root.join(".runtime/portal_config.json"));
        Self {
            auth_mode,
            jwt: JwtConfig {
                secret: jwt_secret,
                algorithm: jwt_alg,
                audience,
            },
            service_api_key,
            allow_unauth_local_dev,
            allow_privileged_service_actor,
            is_production,
            portal_config_path: Some(portal_cfg),
            strict_workspace_rbac: env_bool("PORTAL_WORKSPACE_RBAC_STRICT", false),
            default_memory_service_url: normalize_base_url(&memory_url),
            memory_url_allowlist: allowlist,
            request_timeout: Duration::from_millis(
                std::env::var("AMF_REQUEST_TIMEOUT_MS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(15000),
            ),
            max_body_bytes: std::env::var("AMF_MAX_BODY_BYTES")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(4 * 1024 * 1024),
            max_concurrency: std::env::var("AGENT_MEMORY_MAX_CONCURRENCY")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(512),
            gateway_parity: GatewayParityConfig {
                // Pure ServiceKeyOnly role is the Memory Service data plane (Python
                // memory service); do not expose JWT-trusting portal/chat/full-chain
                // routers by default unless operator explicitly enables them.
                enable_portal: env_bool(
                    "AMF_ENABLE_PORTAL_ROUTES",
                    !is_service_only,
                ),
                enable_chat: env_bool(
                    "AMF_ENABLE_CHAT_ROUTES",
                    !is_service_only,
                ),
                enable_full_chain: env_bool(
                    "AMF_ENABLE_FULL_CHAIN_ROUTES",
                    !is_service_only,
                ),
                enable_portal_shell: env_bool("AMF_ENABLE_PORTAL_SHELL_ROUTE", true),
                runtime_dir: std::env::var("AMF_RUNTIME_DIR").ok().map(PathBuf::from),
            },
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.is_production && self.allow_privileged_service_actor {
            return Err(
                "AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR must not be enabled in production"
                    .into(),
            );
        }
        if self.is_production
            && self.jwt.secret == "dev-secret"
            && (!matches!(self.auth_mode, AuthMode::ServiceKeyOnly)
                || self.gateway_parity.enable_portal
                || self.gateway_parity.enable_chat
                || self.gateway_parity.enable_full_chain)
        {
            return Err("AUTH_JWT_SECRET must be set to a non-default value in production".into());
        }
        if self.is_production && self.service_api_key.is_none() {
            return Err("MEMORY_SERVICE_API_KEY must be configured in production".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct AppState {
    pub backend: MemoryBackendHandle,
    pub config: ApiConfig,
    pub upstream: Option<GatewayUpstream>,
    pub context_planner: Option<Arc<ContextPlanner>>,
    /// Lazily initialized shared store + router states for portal (B1), chat (B2) and full-chain (D).
    pub runtime_stores: Arc<OnceLock<Arc<RuntimeStores>>>,
}

impl AppState {
    pub fn new(backend: MemoryBackendHandle, config: ApiConfig) -> Self {
        Self {
            backend,
            config,
            upstream: None,
            context_planner: None,
            runtime_stores: Arc::new(OnceLock::new()),
        }
    }

    pub fn with_context_planner(mut self, planner: Arc<ContextPlanner>) -> Self {
        self.context_planner = Some(planner);
        self
    }

    /// Pre-seed shared store/runtime states (e.g. with custom `AuthStore`/`ObsStore` or custom
    /// `PortalState`/`ChatHttpState`/`FullChainState`). Must be called before `build_router`.
    pub fn with_runtime_stores(self, stores: Arc<RuntimeStores>) -> Self {
        let _ = self.runtime_stores.set(stores);
        self
    }

    pub fn runtime_stores(&self) -> Arc<RuntimeStores> {
        self.runtime_stores
            .get_or_init(|| {
                Arc::new(RuntimeStores::build(
                    &self.backend,
                    self.upstream.as_ref(),
                    &self.config,
                ))
            })
            .clone()
    }

    /// Async initialization (SQLite bootstrap admin user from `AMF_BOOTSTRAP_ADMIN_USERNAME` /
    /// `AMF_BOOTSTRAP_ADMIN_PASSWORD`). `amf serve` calls this before binding.
    pub async fn init_runtime_stores(&self) -> Arc<RuntimeStores> {
        let stores = self.runtime_stores();
        stores.bootstrap_admin_from_env().await;
        stores
    }

    /// Upstream HTTP memory backend when this server acts as a gateway proxy.
    /// Used by retrieve/context/status so they never fall back to gateway-local FS.
    pub fn upstream_backend(&self) -> Option<Arc<dyn amf_contract::MemoryBackend>> {
        if let Some(GatewayUpstream::Http {
            client,
            base_url,
            service_key,
            timeout,
        }) = &self.upstream
        {
            if base_url.trim().is_empty() {
                return None;
            }
            let backend = amf_memory_core::ByragHttpBackend::new(
                client.clone(),
                base_url.clone(),
                service_key.clone(),
                (*timeout).min(Duration::from_millis(900)),
                1,
                true,
                true,
            )
            .ok()?;
            return Some(Arc::new(backend));
        }
        None
    }
}

pub struct ApiError {
    status: StatusCode,
    detail: Value,
}

impl ApiError {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail: Value::String(detail.into()),
        }
    }
    pub fn json_error(status: u16, detail: Value) -> Self {
        Self {
            status: StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            detail,
        }
    }
    pub fn from_backend(e: &BackendError) -> Self {
        Self::new(e.status, e.detail.clone())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, Json(json!({"detail": self.detail}))).into_response()
    }
}

pub fn build_router(state: AppState) -> Router {
    let conc = state.config.max_concurrency;
    let stores = state.runtime_stores();
    let parity = state.config.gateway_parity.clone();

    // PR #2 protected memory plane: /health, /readyz, /v1/memory/*, /metrics(/metrics.json).
    // `auth_middleware` stays scoped here so service-key/JWT semantics and /metrics bypass
    // are byte-for-byte preserved for existing clients and tests.
    let protected_memory_router = Router::new()
        .route("/v1/memory/status", get(status_handler))
        .route("/v1/memory/write", post(write_handler))
        .route("/v1/memory/search", post(search_handler))
        .route("/v1/memory/read", post(read_handler))
        .route("/v1/memory/get", post(get_handler))
        .route("/v1/memory/stats", post(stats_handler))
        .route("/v1/memory/index/rebuild", post(rebuild_handler))
        .route("/v1/memory/retrieve", post(retrieve_handler))
        .route("/v1/memory/delete", post(delete_handler))
        .route("/v1/memory/context", post(context_handler))
        .route("/v1/memory/build_context", post(context_handler))
        .merge(amf_metrics::metrics_router())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ));

    let mut app = Router::new()
        .route("/health", get(health_handler))
        .route("/readyz", get(readyz_handler))
        .merge(protected_memory_router);

    // --- Worker B1 mount stub (portal routes: 39 `/portal/v1/*` endpoints) ---
    // Owned crate: `amf-portal` (crates/amf-portal/**) + `amf-store` (crates/amf-store/**).
    // Keep this single merge block fixed; B1 customizes inside `amf-portal::router` / `PortalState`.
    if parity.enable_portal {
        let portal_state = stores.portal_state.clone();
        let portal_r: Router<AppState> =
            amf_portal::router(portal_state.clone()).with_state(portal_state);
        app = app.merge(portal_r);
    }

    // --- Worker B2 mount stub (chat/runs/agents: POST /v1/chat, POST /v1/chat/stream,
    //     GET /v1/runs, GET /v1/runs/{trace_id}, GET /v1/agents) ---
    // Owned crate: `amf-chat-http` + `amf-agent` (crates/amf-agent/**, crates/amf-chat-http/**).
    // Keep this single merge block fixed; B2 customizes inside `amf-chat-http::router`.
    if parity.enable_chat {
        let chat_state = stores.chat_http_state.clone();
        let chat_r: Router<AppState> =
            amf_chat_http::router(chat_state.clone()).with_state(chat_state);
        app = app.merge(chat_r);
    }

    // --- Worker D mount stub (full-chain: GET /healthz + 8 `/v1/full-chain/*` + ops routes/middleware) ---
    // Owned crates: `amf-fullchain` and `amf-ops` (crates/amf-fullchain/**, crates/amf-ops/**).
    // Keep these single merge blocks fixed; D customizes inside `amf-fullchain::router` and `amf-ops::router`.
    if parity.enable_full_chain {
        let full_chain_state = stores.full_chain_state.clone();
        let fc_r: Router<AppState> =
            amf_fullchain::router(full_chain_state.clone()).with_state(full_chain_state);
        app = app.merge(fc_r);
    }
    let ops_extra: Router<AppState> = amf_ops::router().with_state(());
    app = app.merge(ops_extra);

    // Optional non-conflicting legacy portal shell at `/portal-shell` (never touches `/api` or `portal-ui`).
    if parity.enable_portal_shell {
        let shell_r: Router<AppState> = amf_portal::shell_router().with_state(());
        app = app.merge(shell_r);
    }

    let merged = app
        .route_layer(middleware::from_fn(metrics_mw))
        .with_state(state.clone())
        .layer(tower::limit::ConcurrencyLimitLayer::new(conc))
        .layer(tower_http::limit::RequestBodyLimitLayer::new(
            state.config.max_body_bytes.max(8 * 1024 * 1024),
        ));

    // Worker D outer middleware (CORS, security headers, login rate limit) owned by `amf-ops`.
    amf_ops::apply_middleware(
        merged,
        &amf_ops::OpsConfig::from_env(state.config.is_production),
    )
}

async fn metrics_mw(req: Request, next: Next) -> Response {
    let path_label: &'static str = match req.uri().path() {
        "/v1/memory/write" => "write",
        "/v1/memory/search" => "search",
        "/v1/memory/read" => "read",
        "/v1/memory/get" => "get",
        "/v1/memory/stats" => "stats",
        "/v1/memory/index/rebuild" => "rebuild",
        "/v1/memory/retrieve" => "retrieve",
        "/v1/memory/status" => "status",
        "/v1/memory/context" | "/v1/memory/build_context" => "build_context",
        _ => "other",
    };
    let start = Instant::now();
    let resp = next.run(req).await;
    amf_metrics::METRICS.observe(path_label, start.elapsed());
    resp
}

fn profile_of(state: &AppState) -> &'static str {
    match state.backend {
        MemoryBackendHandle::Local(_) => "simple",
        MemoryBackendHandle::Byrag(_) => "byrag",
    }
}

fn common_status_caps(state: &AppState) -> Value {
    let vector_enabled =
        matches!(&state.backend, MemoryBackendHandle::Local(b) if b.vector_enabled());
    let decision_enabled = state
        .context_planner
        .as_ref()
        .map(|p| p.enabled())
        .unwrap_or(false);
    json!({
        "fts": "ok",
        "vector": if vector_enabled { "enabled" } else { "disabled" },
        "decision": if decision_enabled { "configured" } else { "disabled" },
        "vector_enabled": vector_enabled,
        "decision_model": "nvidia/NVIDIA-Nemotron-3.5-Decision-8B-BF16",
    })
}

async fn health_handler(State(state): State<AppState>) -> Response {
    let caps = common_status_caps(&state);
    let profile = profile_of(&state);
    let (byrag_unreachable, byrag_retrieve_unsupported) = match &state.backend {
        MemoryBackendHandle::Byrag(b) => {
            let upstream_ok = b.upstream_healthy(Duration::from_millis(500)).await;
            let bulk_ok = b.retrieve_bulk_supported();
            (!upstream_ok, !bulk_ok)
        }
        MemoryBackendHandle::Local(_) => (false, false),
    };
    let byrag_degraded = byrag_unreachable || byrag_retrieve_unsupported;
    let backend_name = match &state.backend {
        MemoryBackendHandle::Local(_) => "file_first",
        MemoryBackendHandle::Byrag(_) => "byrag_http",
    };
    let mut body = json!({
        "status": if byrag_unreachable { "degraded" } else { "healthy" },
        "message": if byrag_unreachable { "BY_RAG upstream is degraded or unreachable" } else { "Memory service is running" },
        "mode": profile,
        "profile": profile,
        "backend": backend_name,
        "store": if profile == "simple" { "ok" } else if byrag_unreachable { "degraded" } else { "ok" },
        "retrieve": if byrag_degraded { "degraded" } else { "ok" },
        "degraded": byrag_degraded,
        "upstream_ok": if profile == "byrag" { json!(!byrag_unreachable) } else { Value::Null },
        "storage_profile_dual_configured": dual_profile_configured(),
        "checks": health_checks(&state, byrag_unreachable, byrag_degraded, &caps)
    });
    if let Some(obj) = body.as_object_mut() {
        for k in ["vector_enabled", "decision", "decision_model"] {
            obj.insert(k.to_string(), caps[k].clone());
        }
        if caps["vector_enabled"].as_bool().unwrap_or(false) {
            obj.insert(
                "embedding_model".into(),
                std::env::var("JINA_EMBEDDING_MODEL")
                    .or_else(|_| std::env::var("EMBEDDING_MODEL"))
                    .unwrap_or_else(|_| "jinaai/jina-embeddings-v5-omni-small".into())
                    .into(),
            );
        }
        if profile == "byrag" && byrag_degraded {
            obj.insert(
                "capabilities_note".into(),
                json!(
                    "byrag profile delegates Qdrant/Neo4j/rerank/vector to upstream BY_RAG status"
                ),
            );
        }
    }
    let status = if byrag_degraded {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    };
    (status, Json(body)).into_response()
}

fn health_checks(
    state: &AppState,
    byrag_unreachable: bool,
    byrag_degraded: bool,
    caps: &Value,
) -> Value {
    let mut checks = serde_json::Map::new();
    checks.insert("store".into(), json!(!byrag_unreachable));
    checks.insert("retrieve".into(), json!(!byrag_degraded));
    if matches!(state.backend, MemoryBackendHandle::Local(_)) {
        checks.insert("fts".into(), json!(caps["fts"] == "ok"));
        if caps["vector_enabled"].as_bool().unwrap_or(false) {
            checks.insert("vector".into(), json!(true));
        }
        if caps["decision"] == "configured" {
            checks.insert("decision".into(), json!(true));
        }
    }
    Value::Object(checks)
}

async fn readyz_handler(State(state): State<AppState>) -> Response {
    let backend_ok = match &state.backend {
        MemoryBackendHandle::Local(_) => state
            .backend
            .as_backend()
            .status()
            .await
            .get("file_root")
            .is_some(),
        MemoryBackendHandle::Byrag(b) => b.probe_startup().await.0,
    };
    if let Some(GatewayUpstream::Http {
        client,
        base_url,
        service_key,
        timeout,
    }) = &state.upstream
    {
        let mut req = client
            .get(format!("{}/health", base_url.trim_end_matches('/')))
            .timeout((*timeout).min(Duration::from_millis(1500)));
        if let Some(k) = service_key {
            req = req.header("x-agent-memory-service-key", k.as_str());
        }
        match req.send().await {
            Ok(resp) if resp.status().is_success() => {}
            _ => {
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({
                        "detail": {
                            "ok": false,
                            "dependencies": {
                                "memory": { "ok": false },
                            }
                        }
                    })),
                )
                    .into_response();
            }
        }
    }
    if backend_ok {
        (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "status": "ready",
                "dependencies": {
                    "memory": { "ok": true },
                }
            })),
        )
            .into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "status": "not_ready",
                "detail": {
                    "ok": false,
                    "dependencies": {
                        "memory": { "ok": false },
                    }
                }
            })),
        )
            .into_response()
    }
}

#[derive(Clone)]
struct Ctx {
    principal: AuthPrincipal,
    is_service_key: bool,
}

async fn auth_middleware(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if path == "/metrics" || path == "/metrics.json" {
        return next.run(req).await;
    }
    let headers = req.headers().clone();
    match authorize(&state, &headers).await {
        Ok(ctx) => {
            req.extensions_mut().insert(ctx);
            next.run(req).await
        }
        Err(e) => e.into_response(),
    }
}

async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<Ctx, ApiError> {
    let key_header = headers
        .get("x-agent-memory-service-key")
        .and_then(|v| v.to_str().ok());
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());

    let bearer_token = auth_header
        .and_then(|h| {
            let mut parts = h.splitn(2, ' ');
            let scheme = parts.next().unwrap_or("");
            let token = parts.next().unwrap_or("").trim();
            if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
                Some(token.to_string())
            } else {
                None
            }
        })
        .or_else(|| cookie_token(headers));

    if let Some(key) = key_header.filter(|k| !k.trim().is_empty()) {
        if let Some(expected) = &state.config.service_api_key {
            let ok =
                key.len() == expected.len() && key.as_bytes().ct_eq(expected.as_bytes()).into();
            if ok && !matches!(state.config.auth_mode, AuthMode::JwtOnly) {
                return Ok(Ctx {
                    principal: server_service_principal(state),
                    is_service_key: true,
                });
            }
            if !matches!(state.config.auth_mode, AuthMode::JwtOnly) {
                return Err(ApiError::new(401, "Unauthorized"));
            }
        } else if !state.config.allow_unauth_local_dev || state.config.is_production {
            return Err(ApiError::new(
                500,
                "AGENT_MEMORY_SERVICE_API_KEY must be configured",
            ));
        }
    } else if key_header.is_some() {
        return Err(ApiError::new(401, "Unauthorized"));
    }

    if matches!(state.config.auth_mode, AuthMode::ServiceKeyOnly) {
        return Err(ApiError::new(
            401,
            "Missing Authorization header or portal_access_token cookie",
        ));
    }

    let token = bearer_token.ok_or_else(|| {
        ApiError::new(
            401,
            "Missing Authorization header or portal_access_token cookie",
        )
    })?;
    let stores = state.runtime_stores();
    let mut principal = auth::authenticate_principal_with_headers(&state.config, &token, headers, stores.auth.as_ref()).await
        .map_err(|e| {
        if e.contains("x-workspace-id does not match") {
            ApiError::new(403, e)
        } else {
            ApiError::new(401, e)
        }
    })?;
    if principal.workspace_id.is_some() {
        auth::assert_workspace_access(&state.config, &mut principal, false)
            .map_err(|e| ApiError::new(403, e))?;
    }
    Ok(Ctx {
        principal,
        is_service_key: false,
    })
}

fn server_service_principal(state: &AppState) -> AuthPrincipal {
    let claims = Claims {
        sub: "service".into(),
        tenant_id: "service".into(),
        exp: i64::MAX,
        iat: None,
        aud: None,
        role: Some("service".into()),
        workspace_id: None,
        workspaces: None,
        jti: None,
    };
    AuthPrincipal {
        sub: claims.sub.clone(),
        tenant_id: claims.tenant_id.clone(),
        workspace_id: None,
        role: Some(if state.config.allow_privileged_service_actor {
            "admin".into()
        } else {
            "service".into()
        }),
        claims,
    }
}

fn cookie_token(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie.split(';') {
        let p = part.trim();
        if let Some(val) = p.strip_prefix("portal_access_token=") {
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

fn apply_gateway_scope(
    val: &mut Value,
    principal: &AuthPrincipal,
    state: &AppState,
    is_write: bool,
    is_proxy_shape: bool,
) -> Result<(), ApiError> {
    // Deny client actor elevation before deriving any trusted scope fields.
    sanitize_client_actor_fields(val.as_object(), principal, state, false)?;
    let obj = val
        .as_object_mut()
        .ok_or_else(|| ApiError::new(422, "object body required"))?;
    let ws = principal.workspace_id.clone().unwrap_or_default();
    let role = principal.role.as_deref().unwrap_or("user");
    if role != "admin" {
        let requested_user = obj
            .get("user_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if is_write
            && (is_proxy_shape
                || matches!(
                    obj.get("tier").and_then(|v| v.as_str()),
                    Some("preferences" | "stm" | "wm")
                ))
            && !requested_user.is_empty()
            && requested_user != principal.sub
        {
            return Err(ApiError::new(403, "memory user scope denied"));
        }
        if !is_write
            && matches!(
                obj.get("tier").and_then(|v| v.as_str()),
                Some("preferences" | "stm" | "wm")
            )
            && !requested_user.is_empty()
            && requested_user != principal.sub
        {
            return Err(ApiError::new(403, "preference user scope denied"));
        }
    }

    apply_derived_scope(obj, principal, &ws, role, true, true);
    let requested_user_top = obj
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    // Never let clients pass actor_user_id/actor_role overrides through.
    if is_write {
        let mut meta = obj
            .get("metadata")
            .and_then(|m| m.as_object())
            .cloned()
            .unwrap_or_default();
        let tier = obj
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_lowercase();
        if matches!(tier.as_str(), "preferences" | "stm" | "wm") {
            let requested = if !requested_user_top.is_empty() {
                requested_user_top
            } else {
                meta.get("user_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            };
            if !requested.is_empty() && requested != principal.sub && role != "admin" {
                return Err(ApiError::new(403, "memory user scope denied"));
            }
            let owner = if !requested.is_empty() {
                requested
            } else {
                principal.sub.clone()
            };
            meta.insert("user_id".into(), Value::String(owner));
        }
        let _ = is_proxy_shape;
        for field in [
            "key", "value", "subject", "relation", "obj", "state", "ttl_s",
        ] {
            if let Some(v) = obj.get(field).filter(|v| !v.is_null()).cloned() {
                meta.entry(field.to_string()).or_insert(v);
            }
        }
        for field in ["conversation_id", "task_id"] {
            if let Some(v) = obj
                .get(field)
                .filter(|v| !v.is_null() && !v.as_str().map(|s| s.is_empty()).unwrap_or(false))
                .cloned()
            {
                meta.entry(field.to_string()).or_insert(v);
            }
        }
        obj.insert("metadata".into(), Value::Object(meta));
    } else if matches!(
        obj.get("tier").and_then(|v| v.as_str()),
        Some("preferences" | "stm" | "wm")
    ) && obj
        .get("user_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .is_empty()
    {
        obj.insert("user_id".into(), Value::String(principal.sub.clone()));
    }
    // Validate memory_url override if supplied (SSRF protection)
    if let Some(murl) = obj
        .get("memory_url")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let norm = normalize_base_url(murl);
        if norm != state.config.default_memory_service_url
            && !state.config.memory_url_allowlist.contains(&norm)
        {
            return Err(ApiError::new(400, "memory_url override is not allowed. Configure MEMORY_SERVICE_URL on the gateway or add the exact URL to AGENT_GATEWAY_MEMORY_URL_ALLOWLIST."));
        }
    }
    obj.remove("memory_url");
    Ok(())
}

fn sanitize_client_actor_fields(
    obj: Option<&Map<String, Value>>,
    principal: &AuthPrincipal,
    state: &AppState,
    is_service_key: bool,
) -> Result<(), ApiError> {
    let Some(obj) = obj else {
        return Ok(());
    };
    if let Some(role) = obj
        .get("actor_role")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let lower = role.to_ascii_lowercase();
        let privileged = matches!(lower.as_str(), "service" | "admin" | "system");
        let explicitly_allowed = state.config.allow_privileged_service_actor
                && principal.role.as_deref() == Some("admin")
                && matches!(lower.as_str(), "service" | "admin");
        if privileged && !explicitly_allowed {
            return Err(ApiError::new(
                403,
                "client-supplied privileged actor_role is forbidden",
            ));
        }
    }
    if !is_service_key {
        if let Some(actor) = obj
            .get("actor_user_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if principal.role.as_deref() != Some("admin") && actor != principal.sub {
                return Err(ApiError::new(
                    403,
                    "client-supplied actor_user_id is forbidden",
                ));
            }
        }
    }
    Ok(())
}

fn resolve_jwt_workspace_id(
    val: &mut Value,
    p: &mut AuthPrincipal,
    state: &AppState,
    is_write: bool,
) -> Result<(), ApiError> {
    if p.workspace_id.as_deref().map(str::is_empty).unwrap_or(true) {
        if let Some(body_ws) = val
            .get("workspace_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut scoped = p.clone();
            scoped.workspace_id = Some(body_ws.to_string());
            auth::assert_workspace_access(&state.config, &mut scoped, true).map_err(|e| {
                ApiError::new(
                    if e == "Missing x-workspace-id" {
                        400
                    } else {
                        403
                    },
                    e,
                )
            })?;
            p.workspace_id = Some(body_ws.to_string());
            p.role = scoped.role;
        }
    }
    if p.workspace_id.is_none() {
        return Err(ApiError::new(400, "Missing x-workspace-id"));
    }
    if is_write {
        auth::assert_workspace_access(&state.config, p, true)
            .map_err(|e| ApiError::new(403, e))?;
    }
    Ok(())
}

fn apply_derived_scope(
    obj: &mut Map<String, Value>,
    principal: &AuthPrincipal,
    ws: &str,
    role: &str,
    overwrite_workspace: bool,
    overwrite_tenant: bool,
) {
    if overwrite_tenant || !obj.contains_key("tenant_id") {
        obj.insert(
            "tenant_id".into(),
            Value::String(principal.tenant_id.clone()),
        );
    }
    if overwrite_workspace || !ws.is_empty() || !obj.contains_key("workspace_id") {
        obj.insert("workspace_id".into(), Value::String(ws.to_string()));
    }
    obj.insert("actor_user_id".into(), Value::String(principal.sub.clone()));
    obj.insert("actor_role".into(), Value::String(role.to_string()));
}

fn meta_user_of(obj: &Map<String, Value>) -> Option<String> {
    obj.get("metadata")
        .and_then(|m| m.get("user_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn scope_service_body(
    val: &mut Value,
    _principal: &AuthPrincipal,
    _state: &AppState,
    is_write: bool,
    _is_proxy_shape: bool,
) -> Result<(), ApiError> {
    if !val.is_object() {
        return Ok(());
    }
    // Reject non-string actor_user_id, metadata-type spoofing, and actor_role="service"
    // on the non-privileged impersonation path unless explicit trusted service role.
    sanitize_client_actor_fields(val.as_object(), _principal, _state, true)?;
    if is_write {
        normalize_service_write_metadata(val);
    }
    let obj = val.as_object_mut().expect("validated object body");
    let has_explicit_role = obj
        .get("actor_role")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some();
    let role_lower = obj
        .get("actor_role")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| "user".to_string());
    if !matches!(role_lower.as_str(), "user" | "admin" | "service" | "system") {
        return Err(ApiError::new(403, "Invalid actor_role"));
    }

    let body_actor = obj
        .get("actor_user_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Privileged roles on service-key path were rejected above unless explicitly
    // operator-enabled; treat remaining role as least-privilege "user".

    // Ordinary user role (explicit "user" or omitted default).
    if let Some(actor) = body_actor {
        if !has_explicit_role {
            return Err(ApiError::new(403, "client-supplied actor_user_id is forbidden"));
        }
        if let Some(uid) = obj.get("user_id").and_then(|v| v.as_str()).map(str::to_string) {
            if !uid.trim().is_empty() && uid != actor {
                return Err(ApiError::new(403, "memory user scope denied"));
            }
        }
        if let Some(mu) = meta_user_of(obj) {
            if mu != actor {
                return Err(ApiError::new(403, "memory user scope denied"));
            }
        }
        obj.insert("actor_user_id".into(), Value::String(actor.clone()));
        obj.insert("actor_role".into(), Value::String("user".into()));
        if is_write {
            obj.insert("user_id".into(), Value::String(actor.clone()));
            if let Some(meta) = obj.get_mut("metadata").and_then(|m| m.as_object_mut()) {
                meta.insert("user_id".to_string(), Value::String(actor));
            }
        }
    } else {
        if let Some(owner) = explicit_user_of(obj).or_else(|| meta_user_of(obj)) {
            // Bind ordinary user identity to the explicitly requested user_id for
            // both writes and reads (can only access that owner's scope, never others).
            obj.insert("actor_user_id".into(), Value::String(owner));
            obj.insert("actor_role".into(), Value::String("user".into()));
        } else {
            obj.insert("actor_user_id".into(), Value::String(String::new()));
            obj.insert("actor_role".into(), Value::String("user".into()));
        }
    }
    let _ = _is_proxy_shape;
    Ok(())
}

fn explicit_user_of(obj: &Map<String, Value>) -> Option<String> {
    obj.get("user_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}


async fn dispatch<T: serde::Serialize>(
    state: &AppState,
    path: &str,
    payload: &T,
) -> Result<Value, BackendError> {
    let body = serde_json::to_value(payload)?;
    if let Some(GatewayUpstream::Http {
        client,
        base_url,
        service_key,
        timeout,
    }) = &state.upstream
    {
        let mut req = client
            .post(format!("{base_url}{path}"))
            .json(&body)
            .timeout(*timeout);
        if let Some(k) = service_key {
            req = req.header("x-agent-memory-service-key", k.as_str());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| BackendError::unavailable(format!("memory service unreachable: {e}")))?;
        let status = resp.status();
        let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
        if !status.is_success() {
            let detail = val
                .get("detail")
                .and_then(|d| d.as_str())
                .unwrap_or("memory service error")
                .to_string();
            return Err(BackendError::new(status.as_u16(), detail));
        }
        if val.get("status").and_then(|s| s.as_str()) == Some("success") {
            return Ok(val.get("data").cloned().unwrap_or(Value::Null));
        }
        return Ok(val);
    }
    let backend = state.backend.as_backend();
    match path {
        "/v1/memory/write" => backend.write(serde_json::from_value(body)?).await,
        "/v1/memory/search" => backend.search(serde_json::from_value(body)?).await,
        "/v1/memory/read" => backend.read(serde_json::from_value(body)?).await,
        "/v1/memory/retrieve" => {
            let r = serde_json::from_value::<RetrieveRequest>(body)?;
            let out = backend.retrieve(r).await?;
            Ok(serde_json::to_value(out)?)
        }
        "/v1/memory/get" => backend.get(serde_json::from_value(body)?).await,
        "/v1/memory/delete" => backend.delete(serde_json::from_value(body)?).await,
        "/v1/memory/stats" => {
            let s = serde_json::from_value::<StatsRequest>(body)?;
            backend.stats(&s.tenant_id, &s.workspace_id).await
        }
        "/v1/memory/index/rebuild" => {
            let r = serde_json::from_value::<RebuildRequest>(body)?;
            backend.rebuild_index(&r.tenant_id, &r.workspace_id).await
        }
        _ => Err(BackendError::internal("unknown dispatch path")),
    }
}

fn parse_with_scope<T: serde::de::DeserializeOwned>(mut val: Value) -> Result<T, ApiError> {
    if let Some(obj) = val.as_object_mut() {
        // Handle Pydantic-style missing required field reporting
        let missing: Vec<&str> = ["tenant_id", "workspace_id"]
            .into_iter()
            .filter(|f| {
                obj.get(*f)
                    .and_then(|v| v.as_str())
                    .map(str::is_empty)
                    .unwrap_or(true)
            })
            .collect();
        if !missing.is_empty() {
            return Err(ApiError::new(
                422,
                format!("Missing required field(s): {}", missing.join(", ")),
            ));
        }
    }
    serde_json::from_value::<T>(val)
        .map_err(|e| ApiError::new(422, format!("Invalid request payload: {e}")))
}

fn parse_body(raw: &[u8]) -> Result<Value, ApiError> {
    if raw.is_empty() {
        return Err(ApiError::new(422, "Request body required"));
    }
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| ApiError::new(422, format!("Invalid JSON body: {e}")))?;
    if !val.is_object() {
        return Err(ApiError::new(422, "JSON object body required"));
    }
    Ok(val)
}

async fn write_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        let is_proxy_shape = val.get("scope").map(|v| !v.is_null()).unwrap_or(false)
            || val.get("user_id").is_some()
            || val
                .get("metadata")
                .and_then(|m| m.get("memory_kind"))
                .is_none();
        apply_gateway_scope(&mut val, &p, &state, true, is_proxy_shape)?;
    } else {
        scope_service_body(&mut val, &p, &state, true, false)?;
    }
    // Original Memory Service WriteRequest requires tenant_id, workspace_id, tier,
    // scope, and content (scope has no default on FileFirstWriteRequest). Missing
    // fields on service-key calls return 422 like Pydantic instead of silently writing
    // to a default tenant/scope.
    if ctx.is_service_key {
        let mut missing = Vec::new();
        for field in ["tenant_id", "workspace_id", "tier"] {
            let absent = val.get(field).map(|v| v.is_null()).unwrap_or(true);
            if absent {
                missing.push(json!({
                    "type": "missing",
                    "loc": ["body", field],
                    "msg": "Field required",
                    "input": val,
                }));
            }
        }
        if !missing.is_empty() {
            return Err(ApiError::json_error(422, Value::Array(missing)));
        }
    }
    let req: WriteRequest =
        serde_json::from_value(val).map_err(|e| ApiError::new(422, format!("{e}")))?;
    let data = dispatch(&state, "/v1/memory/write", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

fn normalize_service_write_metadata(val: &mut Value) {
    if let Some(obj) = val.as_object_mut() {
        if !obj.contains_key("scope") || obj.get("scope").map(|v| v.is_null()).unwrap_or(false) {
            obj.insert("scope".into(), Value::String("project".into()));
        }
        let mut meta = obj
            .get("metadata")
            .and_then(|m| m.as_object())
            .cloned()
            .unwrap_or_default();
        for f in [
            "key", "value", "user_id", "state", "subject", "relation", "obj", "ttl_s",
        ] {
            if let Some(v) = obj.get(f).filter(|v| !v.is_null()).cloned() {
                if f == "ttl_s" {
                    // Fold integer top-level ttl_s like Pydantic int coercion (bool is
                    // coerced by Gateway to 1; non-int strings ignored here).
                    let pos_int = v.as_i64().is_some();
                    if pos_int {
                        meta.entry(f.to_string()).or_insert(v);
                    }
                } else {
                    meta.entry(f.to_string()).or_insert(v);
                }
            }
        }
        obj.insert("metadata".into(), Value::Object(meta));
    }
}

async fn search_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, true)?;
    }
    if let Some(tk_val) = val.get("top_k") {
        if !tk_val.is_null() {
            let Some(n) = tk_val.as_i64() else {
                return Err(ApiError::new(422, "top_k must be between 1 and 100"));
            };
            if !(1..=100).contains(&n) {
                return Err(ApiError::new(422, "top_k must be between 1 and 100"));
            }
        }
    } else {
        val["top_k"] = json!(5);
    }
    if !ctx.is_service_key {
        apply_gateway_scope(&mut val, &p, &state, false, true)?;
    }
    let req: SearchRequest = parse_with_scope(val)?;
    let data = dispatch(&state, "/v1/memory/search", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

async fn read_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    let req: ReadRequest = parse_with_scope(val)?;
    let data = dispatch(&state, "/v1/memory/read", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

async fn get_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    let req: GetRequest = parse_with_scope(val)?;
    let data = dispatch(&state, "/v1/memory/get", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

async fn delete_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    let req: DeleteRequest = parse_with_scope(val)?;
    req.validate_selector()
        .map_err(|e| ApiError::new(e.status, e.detail))?;
    let data = dispatch(&state, "/v1/memory/delete", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

async fn stats_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    let req: StatsRequest = parse_with_scope(val)?;
    let data = dispatch(&state, "/v1/memory/stats", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

async fn rebuild_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, true)?;
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    let req: RebuildRequest = parse_with_scope(val)?;
    let data = dispatch(&state, "/v1/memory/index/rebuild", &req)
        .await
        .map_err(|e| ApiError::from_backend(&e))?;
    Ok(Json(success_json(data)))
}

async fn retrieve_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        // Restrict per-query user_id to caller for non-admin roles.
        let is_admin = p.role.as_deref() == Some("admin");
        if let Some(arr) = val.get_mut("queries").and_then(|q| q.as_array_mut()) {
            for q in arr.iter_mut() {
                if let Some(obj) = q.as_object_mut() {
                    if !is_admin {
                        let tier = obj.get("tier").and_then(|v| v.as_str()).unwrap_or("");
                        if matches!(tier, "preferences" | "stm" | "wm") {
                            obj.insert("user_id".into(), Value::String(p.sub.clone()));
                        }
                    }
                }
            }
        }
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    if let Some(q) = val.get("queries").and_then(Value::as_array) {
        if q.is_empty() || q.len() > 16 {
            return Err(ApiError::new(422, "queries must contain between 1 and 16 items"));
        }
    }
    if let Some(tm) = val.get("timeout_ms").and_then(Value::as_u64) {
        if tm == 0 || tm > 5000 {
            return Err(ApiError::new(422, "timeout_ms must be between 1 and 5000"));
        }
    }
    let req: RetrieveRequest = parse_with_scope(val)?;
    let backend_ref: Arc<dyn amf_contract::MemoryBackend> = match state.upstream_backend() {
        Some(b) => b,
        None => state.backend.as_backend(),
    };
    let data = match backend_ref.retrieve(req).await {
        Ok(d) => d,
        Err(e) => return Err(ApiError::from_backend(&e)),
    };
    let payload = serde_json::to_value(data)
        .map_err(|e| ApiError::new(500, format!("serialize retrieve result: {e}")))?;
    Ok(Json(success_json(payload)))
}

async fn status_handler(
    State(state): State<AppState>,
    axum::extract::Extension(_ctx): axum::extract::Extension<Ctx>,
) -> Result<Json<Value>, ApiError> {
    let profile = profile_of(&state);
    let caps = common_status_caps(&state);
    let mut data = if let Some(up_b) = state.upstream_backend() {
        up_b.status().await
    } else {
        match &state.backend {
            MemoryBackendHandle::Local(b) => b.status().await,
            MemoryBackendHandle::Byrag(b) => b.status().await,
        }
    };
    if let Some(obj) = data.as_object_mut() {
        let retrieve_label = obj
            .get("retrieve")
            .and_then(|v| v.as_str())
            .unwrap_or("batch_or_fanout")
            .to_string();
        obj.insert("mode".into(), json!(profile));
        obj.insert("profile".into(), json!(profile));
        obj.insert(
            "store".into(),
            json!(if profile == "simple" { "ok" } else { "byrag" }),
        );
        let degraded = obj
            .get("degraded")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        obj.insert("degraded".into(), json!(degraded));
        for k in [
            "retrieve",
            "bulk_retrieve",
            "fts",
            "vector",
            "decision",
            "vector_enabled",
            "decision_model",
        ] {
            if k == "retrieve" || k == "bulk_retrieve" {
                continue;
            }
            obj.entry(k.to_string()).or_insert_with(|| caps[k].clone());
        }
        if profile == "byrag" {
            obj.insert(
                "delegated_capabilities".into(),
                json!(
                    "Qdrant/Neo4j/rerank/vector are reported by upstream BY_RAG status, not by AMF"
                ),
            );
        }
        obj.insert(
            "retrieve".to_string(),
            if retrieve_label.is_empty() {
                if profile == "simple" {
                    json!("ok")
                } else {
                    json!("batch_or_fanout")
                }
            } else {
                json!(retrieve_label)
            },
        );
        obj.entry("bulk_retrieve".to_string())
            .or_insert(json!(profile == "simple"));
        obj.entry("index_rebuild_required".to_string())
            .or_insert(json!(false));
        if !obj.contains_key("file_root") {
            obj.insert(
                "file_root".into(),
                std::env::var("AGENT_MEMORY_FILE_ROOT")
                    .ok()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
        }
        obj.insert(
            "checks".into(),
            health_checks(
                &state,
                degraded,
                obj.get("retrieve").and_then(|v| v.as_str()) == Some("unavailable"),
                &caps,
            ),
        );
    }
    Ok(Json(success_json(data)))
}

async fn context_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Result<Json<Value>, ApiError> {
    let mut val = parse_body(&raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
        apply_gateway_scope(&mut val, &p, &state, false, false)?;
        let requested_uid = val.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
        if !requested_uid.is_empty() && requested_uid != p.sub && p.role.as_deref() != Some("admin")
        {
            return Err(ApiError::new(403, "memory user scope denied"));
        }
        if requested_uid.is_empty() {
            val["user_id"] = Value::String(p.sub.clone());
        }
    } else {
        scope_service_body(&mut val, &p, &state, false, false)?;
    }
    let req: ContextRequest = parse_with_scope(val)?;
    let result = if let Some(up_b) = state.upstream_backend() {
        amf_memory_core::build_context_for(up_b.as_ref(), req).await
            .map_err(|e| ApiError::from_backend(&e))?
    } else {
        match &state.context_planner {
            Some(planner) => {
                state
                    .backend
                    .build_context_with_planner(req, planner.as_ref())
                    .await
                    .map_err(|e| ApiError::from_backend(&e))?
            }
            None => state.backend.build_context(req).await
                .map_err(|e| ApiError::from_backend(&e))?,
        }
    };
    amf_metrics::METRICS.inc_counter("build_context_calls");
    Ok(Json(success_json(json!({
        "messages": result.messages,
        "content": result.content,
        "backend_calls": result.backend_calls,
        "prefix_stable": result.prefix_stable,
        "prompt_chars": result.prompt_chars,
        "degraded": result.degraded,
        "state": result.state,
    }))))
}

pub fn normalize_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_lowercase()
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name).ok().map(|s| s.trim().to_lowercase()) {
        Some(v) if ["1", "true", "yes", "on"].contains(&v.as_str()) => true,
        Some(v) if ["0", "false", "no", "off"].contains(&v.as_str()) => false,
        _ => default,
    }
}

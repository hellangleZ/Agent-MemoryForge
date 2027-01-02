mod auth;
mod runtime_init;

use crate::auth::Claims;
pub use auth::{AuthMode, AuthPrincipal, JwtConfig};
pub use runtime_init::RuntimeStores;

use amf_contract::*;
use amf_memory_core::byrag_docs::{ByragDocsClient, DocsCallerIdentity};
use amf_memory_core::{dual_profile_configured, ContextPlanner, MemoryBackendHandle};
use axum::{
    extract::{OriginalUri, Request, State},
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
            .trim()
            .to_ascii_lowercase();
        let is_production = matches!(env_name.as_str(), "prod" | "production");
        let service_api_key = amf_contract::first_non_empty_env(&[
            "MEMORY_SERVICE_API_KEY",
            "AGENT_MEMORY_SERVICE_API_KEY",
        ]);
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
                    .unwrap_or(45000),
            ),
            max_body_bytes: std::env::var("AMF_MAX_BODY_BYTES")
                .ok()
                .and_then(|s| s.parse().ok())
                .filter(|n| *n > 0)
                .unwrap_or(4 * 1024 * 1024),
            max_concurrency: std::env::var("AGENT_MEMORY_MAX_CONCURRENCY")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(512),
            gateway_parity: GatewayParityConfig {
                // Pure ServiceKeyOnly role is the Memory Service data plane (Python
                // memory service); do not expose JWT-trusting portal/chat/full-chain
                // routers by default unless operator explicitly enables them.
                enable_portal: env_bool("AMF_ENABLE_PORTAL_ROUTES", !is_service_only),
                enable_chat: env_bool("AMF_ENABLE_CHAT_ROUTES", !is_service_only),
                enable_full_chain: env_bool("AMF_ENABLE_FULL_CHAIN_ROUTES", !is_service_only),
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
        if self.is_production && self.jwt.secret.trim().is_empty() {
            return Err("AUTH_JWT_SECRET must be set in production".into());
        }
        if self.is_production && self.jwt.secret == "dev-secret" {
            return Err("AUTH_JWT_SECRET must be set to a non-default value in production".into());
        }
        if self.is_production && self.service_api_key.is_none() {
            return Err("MEMORY_SERVICE_API_KEY must be configured in production".into());
        }
        if self.is_production {
            let refresh_secret =
                std::env::var("AUTH_REFRESH_TOKEN_HASH_SECRET").unwrap_or_default();
            let refresh_secret = refresh_secret.trim();
            if refresh_secret.is_empty() || refresh_secret == "dev-secret" {
                return Err(
                    "AUTH_REFRESH_TOKEN_HASH_SECRET must be set to a non-default value in production (APP_ENV/ENVIRONMENT=production)."
                        .into(),
                );
            }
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
                (*timeout)
                    .max(Duration::from_millis(300))
                    .min(Duration::from_secs(15)),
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
            state.config.max_body_bytes.max(1),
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
    let (byrag_unreachable, byrag_retrieve_unsupported, bulk_config_enabled) = match &state.backend
    {
        MemoryBackendHandle::Byrag(b) => {
            let upstream_ok = b.upstream_healthy(Duration::from_millis(1500)).await;
            let bulk_ok = b.retrieve_bulk_supported();
            let bulk_cfg = b.retrieve_bulk_config_enabled();
            // Intentional operator opt-out of bulk retrieve (fan-out mode) is healthy,
            // not upstream degradation.
            let retrieve_unhealthy = if !bulk_cfg { !upstream_ok } else { !bulk_ok };
            (!upstream_ok, retrieve_unhealthy, bulk_cfg)
        }
        MemoryBackendHandle::Local(_) => (false, false, false),
    };
    let byrag_degraded = byrag_unreachable || byrag_retrieve_unsupported;
    let retrieve_label = if byrag_retrieve_unsupported || (profile == "byrag" && byrag_unreachable)
    {
        "degraded"
    } else if profile == "byrag" && !bulk_config_enabled {
        "fanout"
    } else {
        "ok"
    };
    let backend_name = match &state.backend {
        MemoryBackendHandle::Local(_) => "file_first",
        MemoryBackendHandle::Byrag(_) => "byrag_http",
    };
    let mut body = json!({
        "ok": !byrag_degraded,
        "status": if byrag_degraded { "degraded" } else { "healthy" },
        "message": if byrag_unreachable { "BY_RAG upstream is degraded or unreachable" } else { "Memory service is running" },
        "mode": profile,
        "profile": profile,
        "backend": backend_name,
        "store": if profile == "simple" { "ok" } else if byrag_unreachable { "degraded" } else { "ok" },
        "retrieve": retrieve_label,
        "degraded": byrag_degraded,
        "upstream_ok": if profile == "byrag" { json!(!byrag_unreachable) } else { Value::Null },
        "storage_profile_dual_configured": dual_profile_configured(),
        "checks": health_checks(&state, byrag_unreachable, byrag_degraded, &caps)
    });
    if profile == "byrag" {
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "bulk_retrieve".into(),
                json!(profile == "byrag" && bulk_config_enabled && !byrag_retrieve_unsupported),
            );
            obj.insert(
                "retrieve_mode".into(),
                json!(if !bulk_config_enabled {
                    "fanout"
                } else {
                    "batch_or_fanout"
                }),
            );
        }
    }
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
    use amf_fullchain::dependencies;
    let budget = Duration::from_millis(1500);
    let timeout_probe = |f: std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>>| async move {
        tokio::time::timeout(budget, f)
            .await
            .unwrap_or_else(|_| json!({"ok": false, "detail": "dependency probe timed out"}))
    };
    let probe_client = reqwest::Client::builder()
        .timeout(budget)
        .connect_timeout(Duration::from_millis(600))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default();
    let memory_probe: std::pin::Pin<Box<dyn std::future::Future<Output = Value> + Send>> =
        if let Some(GatewayUpstream::Http {
            base_url,
            service_key,
            timeout,
            ..
        }) = &state.upstream
        {
            let url = format!("{}/health", base_url.trim().trim_end_matches('/'));
            let key = service_key
                .clone()
                .or_else(|| state.config.service_api_key.clone());
            let client = reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default();
            let req_timeout = (*timeout).min(budget);
            Box::pin(async move {
                let mut req = client.get(url).timeout(req_timeout);
                if let Some(k) = key {
                    req = req.header("x-agent-memory-service-key", k);
                }
                match req.send().await {
                    Ok(resp) if resp.status().is_success() => json!({"ok": true}),
                    Ok(resp) => {
                        json!({"ok": false, "detail": format!("memory service HTTP {}", resp.status().as_u16())})
                    }
                    Err(e) => json!({"ok": false, "detail": e.to_string()}),
                }
            })
        } else {
            Box::pin({
                let client = probe_client.clone();
                async move { dependencies::memory_health(&client, budget).await }
            })
        };

    let (redis_v, neo4j_v, embedding_v, memory_v) = tokio::join!(
        timeout_probe(Box::pin(dependencies::redis_health(budget))),
        timeout_probe(Box::pin(dependencies::neo4j_health(&probe_client, budget))),
        timeout_probe(Box::pin(dependencies::embedding_health(
            &probe_client,
            budget
        ))),
        timeout_probe(memory_probe),
    );
    let deps = serde_json::Map::from_iter([
        ("redis".to_string(), redis_v),
        ("neo4j".to_string(), neo4j_v),
        ("embedding".to_string(), embedding_v),
        ("memory".to_string(), memory_v),
    ]);
    let deps_val = Value::Object(deps);
    let all_ok = ["redis", "neo4j", "embedding", "memory"].iter().all(|k| {
        deps_val
            .get(*k)
            .and_then(|v| v.get("ok"))
            .and_then(Value::as_bool)
            == Some(true)
    });
    if all_ok {
        (
            StatusCode::OK,
            Json(json!({"ok": true, "dependencies": deps_val})),
        )
            .into_response()
    } else {
        ApiError::json_error(503, json!({"ok": false, "dependencies": deps_val})).into_response()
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
    match authorize(&state, &headers, &path).await {
        Ok(ctx) => {
            req.extensions_mut().insert(ctx);
            next.run(req).await
        }
        Err(e) => e.into_response(),
    }
}

async fn authorize(state: &AppState, headers: &HeaderMap, path: &str) -> Result<Ctx, ApiError> {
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

    // Anonymous local dev is only honored when explicitly enabled via env, non-prod,
    // and no service key is configured (independent of main.rs overrides).
    let unauth_local_dev_effective = !state.config.is_production
        && state.config.service_api_key.is_none()
        && env_bool(
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
            false,
        );

    if let Some(expected) = &state.config.service_api_key {
        if let Some(key) = key_header.filter(|k| !k.trim().is_empty()) {
            let ok =
                key.len() == expected.len() && key.as_bytes().ct_eq(expected.as_bytes()).into();
            if ok && !matches!(state.config.auth_mode, AuthMode::JwtOnly) {
                return Ok(Ctx {
                    principal: server_service_principal(),
                    is_service_key: true,
                });
            }
            if !matches!(state.config.auth_mode, AuthMode::JwtOnly) || bearer_token.is_none() {
                return Err(ApiError::new(401, "Unauthorized"));
            }
        } else if key_header.is_some() && bearer_token.is_none() {
            return Err(ApiError::new(401, "Unauthorized"));
        }
    } else {
        if matches!(state.config.auth_mode, AuthMode::ServiceKeyOnly) {
            // Pure memory-service mode follows Python app.py `_require_internal_api_key`.
            if unauth_local_dev_effective && key_header.is_none() {
                return Ok(Ctx {
                    principal: anonymous_local_principal(),
                    is_service_key: true,
                });
            }
            return Err(ApiError::new(
                500,
                "AGENT_MEMORY_SERVICE_API_KEY must be configured",
            ));
        }
        if unauth_local_dev_effective && bearer_token.is_none() && key_header.is_none() {
            return Ok(Ctx {
                principal: anonymous_local_principal(),
                is_service_key: true,
            });
        }
    }

    if matches!(state.config.auth_mode, AuthMode::ServiceKeyOnly) {
        return Err(ApiError::new(401, "Unauthorized"));
    }

    let token = bearer_token.ok_or_else(|| {
        ApiError::new(
            401,
            "Missing Authorization header or portal_access_token cookie",
        )
    })?;
    let stores = state.runtime_stores();
    let mut principal = auth::authenticate_principal_with_headers(
        &state.config,
        &token,
        headers,
        stores.auth.as_ref(),
    )
    .await
    .map_err(|e| {
        if e.contains("x-workspace-id does not match") {
            ApiError::new(403, e)
        } else {
            ApiError::new(401, e)
        }
    })?;
    if principal.workspace_id.is_some() {
        let ws_write = matches!(path, "/v1/memory/index/rebuild" | "/v1/memory/delete");
        auth::assert_workspace_access(&state.config, &mut principal, ws_write).map_err(|e| {
            ApiError::new(
                if e == "Missing x-workspace-id" {
                    400
                } else {
                    403
                },
                e,
            )
        })?;
    }
    Ok(Ctx {
        principal,
        is_service_key: false,
    })
}

fn server_service_principal() -> AuthPrincipal {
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
        role: Some("service".into()),
        claims,
    }
}

fn anonymous_local_principal() -> AuthPrincipal {
    let claims = Claims {
        sub: String::new(),
        tenant_id: String::new(),
        exp: i64::MAX,
        iat: None,
        aud: None,
        role: None,
        workspace_id: None,
        workspaces: None,
        jti: None,
    };
    AuthPrincipal {
        sub: String::new(),
        tenant_id: String::new(),
        workspace_id: None,
        role: None,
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
) -> Result<(), ApiError> {
    // Deny client actor elevation before deriving any trusted scope fields.
    sanitize_client_actor_fields(val.as_object(), principal)?;
    let obj = val
        .as_object_mut()
        .ok_or_else(|| ApiError::new(422, "object body required"))?;
    // Python Gateway (`_require_workspace_id` Header + `me.tenant_id`) always uses
    // the validated principal's workspace_id/tenant_id and ignores any body values.
    let ws = principal.workspace_id.clone().unwrap_or_default();
    let role = principal.role.as_deref().unwrap_or("user");
    if role != "admin" {
        let requested_user = obj
            .get("user_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if is_private_tier(obj.get("tier"))
            && !requested_user.is_empty()
            && requested_user != principal.sub
        {
            let detail = if is_write {
                "memory user scope denied"
            } else {
                "preference user scope denied"
            };
            return Err(ApiError::new(403, detail));
        }
    }

    apply_derived_scope(obj, principal, &ws, role, true, true);
    if is_write {
        if !obj.contains_key("scope") || obj.get("scope").is_some_and(Value::is_null) {
            obj.insert("scope".into(), Value::String("project".into()));
        }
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
            .to_ascii_lowercase();
        if is_private_tier_name(&tier) {
            let requested_top = obj
                .get("user_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let requested_meta = meta
                .get("user_id")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .unwrap_or("");
            let requested = if !requested_top.is_empty() {
                requested_top
            } else {
                requested_meta
            };
            if !requested.is_empty() && requested != principal.sub && role != "admin" {
                return Err(ApiError::new(403, "memory user scope denied"));
            }
            let owner = if !requested.is_empty() {
                requested
            } else {
                principal.sub.as_str()
            };
            meta.insert("user_id".into(), Value::String(owner.to_string()));
        }
        // Python `core_routes.py::_write_metadata_for_gateway`: non-null top-level fields
        // OVERRIDE metadata keys.
        for field in ["key", "value", "subject", "relation", "obj", "state"] {
            if let Some(v) = obj.get(field).filter(|v| !v.is_null()).cloned() {
                meta.insert(field.to_string(), v);
            }
        }
        if let Some(ttl) = obj.get("ttl_s").filter(|v| !v.is_null()) {
            let n = coerce_i64_like_pydantic(ttl)
                .ok_or_else(|| ApiError::new(422, "ttl_s must be an integer"))?;
            meta.insert("ttl_s".into(), json!(n));
        }
        for field in ["conversation_id", "task_id"] {
            if let Some(v) = obj
                .get(field)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let key = field.to_string();
                if !meta.contains_key(&key) {
                    meta.insert(key, Value::String(v.to_string()));
                }
            }
        }
        obj.insert("metadata".into(), Value::Object(meta));
    } else if is_private_tier(obj.get("tier"))
        && obj
            .get("user_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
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
        if norm != normalize_base_url(&state.config.default_memory_service_url)
            && !state.config.memory_url_allowlist.contains(&norm)
        {
            return Err(ApiError::new(400, "memory_url override is not allowed. Configure MEMORY_SERVICE_URL on the gateway or add the exact URL to AGENT_GATEWAY_MEMORY_URL_ALLOWLIST."));
        }
    }
    obj.remove("memory_url");
    Ok(())
}

/// JWT gateway `FileFirstWriteProxyRequest` semantics (`models.py:124-152`,
/// `core_routes.py::_write_metadata_for_gateway`). Produces only the memory-service
/// write payload fields so Pydantic-ignored extra keys never reach `local.rs`.
fn build_gateway_write_payload(
    original: &Value,
    principal: &AuthPrincipal,
    ws: &str,
    state: &AppState,
) -> Result<Value, ApiError> {
    let mut val = original.clone();
    validate_pydantic_fields(
        &val,
        &["tier"],
        &[
            ("tier", false),
            ("scope", false),
            ("content", false),
            ("target", true),
            ("conversation_id", true),
            ("task_id", true),
            ("user_id", true),
            ("subject", true),
            ("relation", true),
            ("obj", true),
            ("memory_url", true),
        ],
        &["metadata"],
    )?;
    if let Some(obj) = val.as_object_mut() {
        obj.entry("scope".to_string())
            .or_insert_with(|| Value::String("project".into()));
        obj.entry("content".to_string())
            .or_insert_with(|| Value::String(String::new()));
        obj.entry("metadata".to_string())
            .or_insert_with(|| json!({}));
        if let Some(ttl) = obj.get("ttl_s").filter(|v| !v.is_null()) {
            let n = coerce_i64_like_pydantic(ttl).ok_or_else(|| int_422_error("ttl_s", ttl))?;
            obj.insert("ttl_s".into(), json!(n));
        }
    }
    apply_gateway_scope(&mut val, principal, state, true)?;
    let obj = val.as_object().expect("object body");
    let mut payload = Map::new();
    for k in [
        "tenant_id",
        "workspace_id",
        "tier",
        "scope",
        "content",
        "metadata",
        "actor_user_id",
        "actor_role",
    ] {
        payload.insert(k.to_string(), obj.get(k).cloned().unwrap_or(Value::Null));
    }
    payload.insert("workspace_id".into(), Value::String(ws.to_string()));
    for opt in ["target", "conversation_id", "task_id"] {
        payload.insert(
            opt.to_string(),
            obj.get(opt).cloned().unwrap_or(Value::Null),
        );
    }
    // 3-tier canonical write fields: forward verbatim when supplied. `actor_user_id`/`actor_role`
    // above were re-derived server-side from the JWT principal by `apply_gateway_scope`
    // (client-supplied privileged values are rejected earlier by `sanitize_client_actor_fields`).
    // The remaining top-level keys (key/value/supersedes/...) are serialized by
    // `WriteRequest`'s `#[serde(flatten)] extra` map, so they must not be dropped here.
    for k in [
        "key",
        "value",
        "occurred_at",
        "occurred_from",
        "occurred_to",
        "valid_from",
        "valid_until",
        "expires_at",
        "supersedes",
        "auto_supersede",
        "relationship",
    ] {
        if let Some(v) = obj.get(k).filter(|v| !v.is_null()) {
            payload.insert(k.to_string(), v.clone());
        }
    }
    if let Some(data) = obj.get("data").filter(|v| !v.is_null()) {
        payload.insert("data".into(), data.clone());
    }
    for (k, v) in obj {
        if !k.starts_with('_') && !payload.contains_key(k) && !is_reserved_gateway_key(k) {
            payload.insert(k.clone(), v.clone());
        }
    }
    if let Some(uid) = obj
        .get("user_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload.insert("user_id".into(), Value::String(uid.to_string()));
        if let Some(meta) = payload.get_mut("metadata").and_then(Value::as_object_mut) {
            meta.entry("user_id".to_string())
                .or_insert_with(|| Value::String(uid.to_string()));
        }
    }
    Ok(Value::Object(payload))
}

/// Keys that gateway-only request envelopes use and that must never be forwarded to the
/// memory service from the JWT write path.
fn is_reserved_gateway_key(k: &str) -> bool {
    matches!(k, "user_id" | "memory_url")
}

fn sanitize_client_actor_fields(
    obj: Option<&Map<String, Value>>,
    principal: &AuthPrincipal,
) -> Result<(), ApiError> {
    let Some(obj) = obj else {
        return Ok(());
    };
    // JWT anti-spoofing: clients (including admins) may never claim privileged
    // actor roles. `actor_role` is always server-derived from DB role ("admin"|"user").
    if let Some(role) = obj
        .get("actor_role")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let lower = role.to_ascii_lowercase();
        if matches!(lower.as_str(), "service" | "admin" | "system") {
            return Err(ApiError::new(
                403,
                "client-supplied privileged actor_role is forbidden",
            ));
        }
    }
    if let Some(actor) = obj
        .get("actor_user_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if actor != principal.sub {
            return Err(ApiError::new(
                403,
                "client-supplied actor_user_id is forbidden",
            ));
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
    // Python Gateway `_require_workspace_id` reads ONLY the `x-workspace-id` header
    // (or workspace claim from token), never `body["workspace_id"]`. A differing body
    // `workspace_id` is ignored, never merged over the header/claim workspace.
    let has_header_or_claim_ws = p
        .workspace_id
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());
    if !has_header_or_claim_ws {
        let body_ws = val
            .get("workspace_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(body_ws) = body_ws {
            let mut scoped = p.clone();
            scoped.workspace_id = Some(body_ws.to_string());
            auth::assert_workspace_access(&state.config, &mut scoped, is_write).map_err(|e| {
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
    if p.workspace_id.as_deref().map(str::is_empty).unwrap_or(true) {
        return Err(ApiError::new(400, "Missing x-workspace-id"));
    }
    if is_write {
        auth::assert_workspace_access(&state.config, p, true).map_err(|e| ApiError::new(403, e))?;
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

fn is_private_tier(tier: Option<&Value>) -> bool {
    tier.and_then(Value::as_str)
        .is_some_and(is_private_tier_name)
}

fn is_private_tier_name(tier: &str) -> bool {
    matches!(
        tier.trim().to_ascii_lowercase().as_str(),
        "preferences" | "stm"
    )
}

/// Tiers that were removed in the 3-tier canonical model. Both are rejected with HTTP 422
/// `"Unsupported tier: <tier>"` at the `amf-api` boundary (before any proxy/dispatch) so gateway-proxy
/// deployments return the same error as local backends.
const REMOVED_TIERS: [&str; 2] = ["wm", "graph"];

/// Returns `Some(tier_lowercased)` when `tier` is a removed (`wm`/`graph`) memory tier.
fn removed_tier_from_value(v: Option<&Value>) -> Option<String> {
    let raw = v?.as_str()?;
    let t = raw.trim().to_ascii_lowercase();
    if REMOVED_TIERS.contains(&t.as_str()) {
        Some(t)
    } else {
        None
    }
}

/// Early 422 gate for removed memory tiers on write/read/search request bodies.
/// `shape`: `"tier"` (write/read), `"target"` (write `target`), `"tiers"` (search `tiers` array)
/// or `"retrieve"` (each `queries[]` item's `tier`/`tiers`/`target`).
fn reject_removed_tiers(body: &Value, path: &str) -> Result<(), ApiError> {
    let Some(obj) = body.as_object() else {
        return Ok(());
    };
    match path {
        "/v1/memory/write" => {
            if let Some(t) = removed_tier_from_value(obj.get("tier")) {
                return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
            }
            if let Some(t) = removed_tier_from_value(obj.get("target")) {
                return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
            }
        }
        "/v1/memory/read" => {
            if let Some(t) = removed_tier_from_value(obj.get("tier")) {
                return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
            }
        }
        "/v1/memory/search" => {
            if let Some(arr) = obj.get("tiers").and_then(Value::as_array) {
                for item in arr {
                    if let Some(t) = removed_tier_from_value(Some(item)) {
                        return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
                    }
                }
            }
        }
        "/v1/memory/retrieve" => {
            if let Some(arr) = obj.get("queries").and_then(Value::as_array) {
                for q in arr {
                    let Some(qo) = q.as_object() else { continue };
                    if let Some(t) = removed_tier_from_value(qo.get("tier")) {
                        return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
                    }
                    if let Some(t) = removed_tier_from_value(qo.get("target")) {
                        return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
                    }
                    if let Some(tiers) = qo.get("tiers").and_then(Value::as_array) {
                        for item in tiers {
                            if let Some(t) = removed_tier_from_value(Some(item)) {
                                return Err(ApiError::new(422, format!("Unsupported tier: {t}")));
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn scope_service_body(
    val: &mut Value,
    _principal: &AuthPrincipal,
    _state: &AppState,
) -> Result<(), ApiError> {
    if !val.is_object() {
        return Err(ApiError::new(422, "JSON object body required"));
    }
    // Authenticated service-key callers are trusted internal callers (Python app.py
    // passes body actor_user_id/actor_role straight to FileFirstBackend). Never
    // sanitize or overwrite their explicit roles, and never inject "service" defaults.
    let obj = val.as_object_mut().expect("checked object");
    let role_trimmed = obj
        .get("actor_role")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if role_trimmed.is_empty() {
        // Python `_actor_role` defaults to "user" when omitted/null/empty.
        obj.insert("actor_role".into(), Value::String("user".into()));
    } else {
        // Preserve explicit role case-insensitively (`local.rs::is_privileged` lowercases;
        // unknown roles stay non-privileged just like Python `_is_privileged`).
        obj.insert(
            "actor_role".into(),
            Value::String(role_trimmed.to_ascii_lowercase()),
        );
    }
    let actor_present = obj
        .get("actor_user_id")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .is_some();
    if !actor_present {
        // Fail closed: omitted/null/empty actor_user_id stays absent/None so local.rs
        // `resolve_private_owner` and `viewer_for` enforce least-privilege user scope.
        obj.remove("actor_user_id");
    }
    Ok(())
}

/// Pydantic-style 422 detail array against the ORIGINAL request body.
/// `string_fields`: `(field, nullable)`; `dict_fields`: non-null object-required fields.
fn validate_pydantic_fields(
    original: &Value,
    required: &[&str],
    string_fields: &[(&str, bool)],
    dict_fields: &[&str],
) -> Result<(), ApiError> {
    let obj = original
        .as_object()
        .ok_or_else(|| ApiError::new(422, "JSON object body required"))?;
    let mut errors: Vec<Value> = Vec::new();
    for field in required {
        if !obj.contains_key(*field) {
            errors.push(json!({
                "type": "missing",
                "loc": ["body", field],
                "msg": "Field required",
                "input": original,
            }));
        }
    }
    for (field, nullable) in string_fields {
        let Some(v) = obj.get(*field) else {
            continue;
        };
        if v.is_null() {
            if !*nullable {
                errors.push(json!({
                    "type": "string_type",
                    "loc": ["body", field],
                    "msg": "Input should be a valid string",
                    "input": v,
                }));
            }
            continue;
        }
        if !v.is_string() {
            errors.push(json!({
                "type": "string_type",
                "loc": ["body", field],
                "msg": "Input should be a valid string",
                "input": v,
            }));
        }
    }
    for field in dict_fields {
        if let Some(v) = obj.get(*field) {
            if !v.is_object() {
                errors.push(json!({
                    "type": "dict_type",
                    "loc": ["body", field],
                    "msg": "Input should be a valid dictionary",
                    "input": v,
                }));
            }
        }
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(ApiError::json_error(422, Value::Array(errors)))
    }
}

fn int_422_error(field: &str, input: &Value) -> ApiError {
    let item = if input.is_f64() {
        json!({
            "type": "int_from_float",
            "loc": ["body", field],
            "msg": "Input should be a valid integer, got a number with a fractional part",
            "input": input,
        })
    } else if input.is_string() {
        json!({
            "type": "int_parsing",
            "loc": ["body", field],
            "msg": "Input should be a valid integer, unable to parse string as an integer",
            "input": input,
        })
    } else {
        json!({
            "type": "int_type",
            "loc": ["body", field],
            "msg": "Input should be a valid integer",
            "input": input,
        })
    };
    ApiError::json_error(422, json!([item]))
}

fn coerce_i64_like_pydantic(v: &Value) -> Option<i64> {
    if let Some(b) = v.as_bool() {
        return Some(if b { 1 } else { 0 });
    }
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
            return Some(f as i64);
        }
        return None;
    }
    if let Some(s) = v.as_str() {
        let t = s.trim();
        if let Ok(n) = t.parse::<i64>() {
            return Some(n);
        }
        if let Ok(f) = t.parse::<f64>() {
            if f.fract() == 0.0 && f >= i64::MIN as f64 && f <= i64::MAX as f64 {
                return Some(f as i64);
            }
        }
    }
    None
}

fn no_redirect_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("no-redirect HTTP client")
    })
}

fn hex_sha256(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(data);
    let mut s = String::with_capacity(digest.len() * 2);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

async fn forward_upstream_http(
    state: &AppState,
    base_url: &str,
    service_key: Option<&String>,
    timeout: Duration,
    method: axum::http::Method,
    path: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value), ApiError> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(ApiError::new(
            503,
            "memory service upstream URL is not configured",
        ));
    }
    let url = format!("{base}{path}");
    let ws_header = body
        .as_ref()
        .and_then(|b| b.get("workspace_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let key = service_key
        .and_then(|k| {
            let t = k.trim();
            if t.is_empty() {
                None
            } else {
                Some(k.as_str())
            }
        })
        .or(state.config.service_api_key.as_deref());

    let mut req = no_redirect_client().request(method, url).timeout(timeout);
    if let Some(k) = key {
        req = req.header("x-agent-memory-service-key", k);
    }
    if let Some(ws) = ws_header {
        req = req.header("x-workspace-id", ws);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            ApiError::new(503, format!("memory service timeout: {e}"))
        } else {
            ApiError::new(503, format!("memory service unreachable: {e}"))
        }
    })?;
    let status = resp.status();
    if status.is_redirection() {
        return Err(ApiError::new(
            503,
            format!(
                "memory service returned unexpected redirect status {}",
                status.as_u16()
            ),
        ));
    }
    let code = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ApiError::new(503, format!("memory service response read failed: {e}")))?;
    let val: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).to_string()));
    Ok((code, val))
}

fn upstream_pair_into_response((status, val): (StatusCode, Value)) -> Response {
    (status, Json(val)).into_response()
}

/// Forwards to HTTP upstream when configured (preserving upstream status + JSON body),
/// otherwise dispatches locally and wraps the backend result in `success_json`.
async fn dispatch_value(state: &AppState, path: &str, body: Value) -> Result<Response, ApiError> {
    if let Some(GatewayUpstream::Http {
        base_url,
        service_key,
        timeout,
        ..
    }) = &state.upstream
    {
        return forward_upstream_http(
            state,
            base_url,
            service_key.as_ref(),
            *timeout,
            axum::http::Method::POST,
            path,
            Some(body),
        )
        .await
        .map(upstream_pair_into_response);
    }
    let data = local_dispatch(state, path, body).await?;
    Ok(Json(success_json(data)).into_response())
}

async fn local_dispatch(state: &AppState, path: &str, body: Value) -> Result<Value, ApiError> {
    let backend = state.backend.as_backend();
    let res: Result<Value, BackendError> = match path {
        "/v1/memory/write" => {
            let req: WriteRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.write(req).await
        }
        "/v1/memory/search" => {
            let req: SearchRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.search(req).await
        }
        "/v1/memory/read" => {
            let req: ReadRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.read(req).await
        }
        "/v1/memory/retrieve" => {
            let r: RetrieveRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            return backend
                .retrieve(r)
                .await
                .map_err(|e| ApiError::from_backend(&e))
                .and_then(|out| {
                    serde_json::to_value(out).map_err(|e| ApiError::new(500, e.to_string()))
                });
        }
        "/v1/memory/get" => {
            let req: GetRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.get(req).await
        }
        "/v1/memory/delete" => {
            let req: DeleteRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.delete(req).await
        }
        "/v1/memory/stats" => {
            let s: StatsRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.stats(&s.tenant_id, &s.workspace_id).await
        }
        "/v1/memory/index/rebuild" => {
            let r: RebuildRequest =
                serde_json::from_value(body).map_err(|e| ApiError::new(422, e.to_string()))?;
            backend.rebuild_index(&r.tenant_id, &r.workspace_id).await
        }
        _ => return Err(ApiError::new(404, "Not found")),
    };
    res.map_err(|e| {
        if e.status == 422 && !e.detail.is_empty() {
            ApiError::new(422, e.detail)
        } else {
            ApiError::from_backend(&e)
        }
    })
}

fn parse_body(raw: impl AsRef<[u8]>) -> Result<Value, ApiError> {
    let raw = raw.as_ref();
    if raw.iter().all(|b| b.is_ascii_whitespace()) {
        return Err(ApiError::json_error(
            422,
            json!([{
                "type": "missing",
                "loc": ["body"],
                "msg": "Field required",
                "input": Value::Null,
            }]),
        ));
    }
    let val: Value = serde_json::from_slice(raw)
        .map_err(|e| ApiError::new(422, format!("Invalid JSON body: {e}")))?;
    if !val.is_object() {
        return Err(ApiError::json_error(
            422,
            json!([{
                "type": "dict_type",
                "loc": ["body"],
                "msg": "Input should be a valid dictionary",
                "input": val,
            }]),
        ));
    }
    Ok(val)
}

fn validate_string_list_fields(original: &Value, fields: &[&str]) -> Result<(), ApiError> {
    let obj = original.as_object().expect("validated object");
    for field in fields {
        if let Some(v) = obj.get(*field).filter(|v| !v.is_null()) {
            if !v.is_array() {
                return Err(ApiError::json_error(
                    422,
                    json!([{
                        "type": "list_type",
                        "loc": ["body", field],
                        "msg": "Input should be a valid list",
                        "input": v,
                    }]),
                ));
            }
        }
    }
    Ok(())
}

fn validate_top_k(original: &mut Value, default_top_k: i64) -> Result<(), ApiError> {
    if let Some(v) = original.get("top_k").filter(|v| !v.is_null()).cloned() {
        let Some(n) = coerce_i64_like_pydantic(&v) else {
            return Err(int_422_error("top_k", &v));
        };
        if !(1..=100).contains(&n) {
            return Err(ApiError::new(422, "top_k must be between 1 and 100"));
        }
        original["top_k"] = json!(n);
    } else {
        original["top_k"] = json!(default_top_k);
    }
    Ok(())
}

/// Project a direct service-key request body onto the payload shape the backend expects, then
/// apply service-key actor scoping.
///
/// 3-tier canonical fields (`data` / `json` alias, `key`, `value`, `occurred_*`, `valid_*`,
/// `expires_at`, `supersedes`, `auto_supersede`, `relationship`, ...) are preserved verbatim: the
/// projection starts from a clone of `scoped`, so unknown/salvageable fields from `WriteRequest`'s
/// flattened `extra` map are never whitelist-dropped. The only mutations are metadata normalization
/// (conversation_id/task_id folding, service-key `user_id` → `metadata.user_id` mirror and
/// stripping of the top-level `user_id` on write) and dropping gateway-only envelope keys.
fn project_service_payload(path: &str, mut scoped: Value) -> Value {
    let Some(obj) = scoped.as_object_mut() else {
        return scoped;
    };
    match path {
        "/v1/memory/write" => {
            let mut meta = obj
                .get("metadata")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let conv = obj
                .get("conversation_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let task = obj
                .get("task_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(c) = &conv {
                meta.insert("conversation_id".into(), Value::String(c.clone()));
            }
            if let Some(t) = &task {
                meta.insert("task_id".into(), Value::String(t.clone()));
            }
            // `app.py` passes payload["user_id"] only via metadata; `payload.get("user_id")`
            // in file_first.py is absent on direct writes, so strip top-level user_id while
            // mirroring it into `metadata.user_id` for private owner resolution.
            let top_user = obj
                .get("user_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            if let Some(uid) = &top_user {
                meta.entry("user_id".to_string())
                    .or_insert_with(|| Value::String(uid.clone()));
            }
            if let Some(ttl) = obj.get("ttl_s").filter(|v| !v.is_null()) {
                if let Some(n) = coerce_i64_like_pydantic(ttl) {
                    meta.insert("ttl_s".into(), json!(n));
                }
            }
            let mut out = obj.clone();
            out.remove("user_id");
            out.insert("metadata".into(), Value::Object(meta));
            if let Some(c) = conv {
                out.insert("conversation_id".into(), Value::String(c));
            }
            if let Some(t) = task {
                out.insert("task_id".into(), Value::String(t));
            }
            Value::Object(out)
        }
        "/v1/memory/search" | "/v1/memory/read" => {
            let mut out = obj.clone();
            out.remove("memory_url");
            Value::Object(out)
        }
        "/v1/memory/get" => {
            let mut out = Map::new();
            for k in [
                "tenant_id",
                "workspace_id",
                "path",
                "start_line",
                "max_lines",
                "actor_user_id",
                "actor_role",
            ] {
                if let Some(v) = obj.get(k).cloned() {
                    out.insert(k.to_string(), v);
                }
            }
            Value::Object(out)
        }
        "/v1/memory/stats" | "/v1/memory/index/rebuild" => {
            let mut out = Map::new();
            for k in ["tenant_id", "workspace_id"] {
                if let Some(v) = obj.get(k).cloned() {
                    out.insert(k.to_string(), v);
                }
            }
            Value::Object(out)
        }
        _ => scoped,
    }
}

async fn write_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Response {
    match write_impl(&state, &ctx, &raw).await {
        Ok(resp) => resp,
        Err(e) => e.into_response(),
    }
}

async fn write_impl(state: &AppState, ctx: &Ctx, raw: &[u8]) -> Result<Response, ApiError> {
    let mut val = parse_body(raw)?;
    // Removed memory tiers (`wm`, `graph`) -> 422 before any gateway/auth-derived rewriting, for
    // both service-key and JWT callers and both local and proxy upstream modes.
    reject_removed_tiers(&val, "/v1/memory/write")?;
    let mut p = ctx.principal.clone();
    let payload = if ctx.is_service_key {
        // Validate ORIGINAL body BEFORE any actor/metadata mutation.
        // 3-tier canonical callers may omit `content` when `data`/`json` supplies the memory text
        // (e.g. semantic `data: {text: ...}`); legacy pydantic required-field detail still applies
        // otherwise.
        let has_canonical_data = val
            .get("data")
            .filter(|v| !v.is_null())
            .or_else(|| val.get("json").filter(|v| !v.is_null()))
            .is_some();
        let required: &[&str] = if has_canonical_data {
            &["tenant_id", "workspace_id", "tier", "scope"]
        } else {
            &["tenant_id", "workspace_id", "tier", "scope", "content"]
        };
        validate_pydantic_fields(
            &val,
            required,
            &[
                ("tenant_id", false),
                ("workspace_id", false),
                ("tier", false),
                ("scope", false),
                ("content", false),
                ("target", true),
                ("conversation_id", true),
                ("task_id", true),
                ("actor_user_id", true),
                ("actor_role", true),
            ],
            &["metadata"],
        )?;
        if has_canonical_data && val.get("content").map(Value::is_null).unwrap_or(true) {
            // `content` is non-Optional str when provided; omitted + `data` present -> default "".
            if let Some(o) = val.as_object_mut() {
                o.insert("content".into(), Value::String(String::new()));
            }
        }
        scope_service_body(&mut val, &p, state)?;
        project_service_payload("/v1/memory/write", val)
    } else {
        resolve_jwt_workspace_id(&mut val, &mut p, state, false)?;
        let ws = p.workspace_id.clone().unwrap_or_default();
        build_gateway_write_payload(&val, &p, &ws, state)?
    };

    let tier = payload
        .get("tier")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let scope_str = payload
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let content = payload
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let metadata = payload
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let started = Instant::now();
    if let Some(GatewayUpstream::Http {
        base_url,
        service_key,
        timeout,
        ..
    }) = &state.upstream
    {
        let (status, body_val) = forward_upstream_http(
            state,
            base_url,
            service_key.as_ref(),
            *timeout,
            axum::http::Method::POST,
            "/v1/memory/write",
            Some(payload),
        )
        .await?;
        let written_path = body_val
            .get("data")
            .and_then(|d| d.get("path"))
            .cloned()
            .unwrap_or(Value::Null);
        if !ctx.is_service_key && status.is_success() {
            record_gateway_write_observability(
                state,
                &p,
                WriteObsInput {
                    tier: &tier,
                    scope: &scope_str,
                    content: &content,
                    metadata: &metadata,
                    written_path: &written_path,
                    elapsed: started.elapsed(),
                },
            )
            .await;
        }
        return Ok(upstream_pair_into_response((status, body_val)));
    }

    let data = local_dispatch(state, "/v1/memory/write", payload).await?;
    if !ctx.is_service_key {
        let written_path = data.get("path").cloned().unwrap_or(Value::Null);
        record_gateway_write_observability(
            state,
            &p,
            WriteObsInput {
                tier: &tier,
                scope: &scope_str,
                content: &content,
                metadata: &metadata,
                written_path: &written_path,
                elapsed: started.elapsed(),
            },
        )
        .await;
    }
    Ok(Json(success_json(data)).into_response())
}

struct WriteObsInput<'a> {
    tier: &'a str,
    scope: &'a str,
    content: &'a str,
    metadata: &'a Map<String, Value>,
    written_path: &'a Value,
    elapsed: Duration,
}

async fn record_gateway_write_observability(
    state: &AppState,
    p: &AuthPrincipal,
    input: WriteObsInput<'_>,
) {
    use std::time::{SystemTime, UNIX_EPOCH};

    let WriteObsInput {
        tier,
        scope,
        content,
        metadata,
        written_path,
        elapsed,
    } = input;
    let duration_ms = elapsed.as_secs_f64() * 1000.0;
    let content_sha256 = if content.is_empty() {
        String::new()
    } else {
        hex_sha256(content.as_bytes())
    };
    let mut metadata_keys: Vec<String> = metadata.keys().cloned().collect();
    metadata_keys.sort();
    let ws = p.workspace_id.as_deref().unwrap_or("");
    let detail = json!({
        "tier": tier,
        "scope": scope,
        "content_len": content.len(),
        "content_sha256": content_sha256,
        "metadata_keys": metadata_keys,
        "path": written_path.clone(),
        "duration_ms": (duration_ms * 1000.0).round() / 1000.0,
    });
    tracing::info!(
        tenant_id = %p.tenant_id,
        workspace_id = %ws,
        actor = %p.sub,
        detail = %detail,
        "memory.write"
    );
    amf_metrics::METRICS.inc_counter("memory_write");
    let ts_s = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    let obs = state.runtime_stores().obs.clone();
    let _ = obs
        .record_metric(amf_store::MetricPoint {
            ts_s,
            tenant_id: p.tenant_id.clone(),
            workspace_id: ws.to_string(),
            name: "memory.write.duration_ms".into(),
            value: duration_ms,
            tags: serde_json::Map::from_iter([("tier".into(), json!(tier))]),
        })
        .await;
    let mut detail_obj = detail.as_object().cloned().unwrap_or_default();
    detail_obj.insert("path".into(), written_path.clone());
    let _ = obs
        .record_audit(amf_store::AuditEvent {
            ts_s,
            tenant_id: p.tenant_id.clone(),
            workspace_id: ws.to_string(),
            actor: p.sub.clone(),
            action: "memory.write".into(),
            resource: format!("memory:{tier}"),
            ok: true,
            detail: Some(detail_obj),
        })
        .await;
}

async fn search_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Response {
    let res: Result<Response, ApiError> = async {
        let mut val = parse_body(raw)?;
        reject_removed_tiers(&val, "/v1/memory/search")?;
        if ctx.is_service_key {
            validate_pydantic_fields(
                &val,
                &["tenant_id", "workspace_id", "query"],
                &[
                    ("tenant_id", false),
                    ("workspace_id", false),
                    ("query", false),
                    ("actor_user_id", true),
                    ("actor_role", true),
                ],
                &[],
            )?;
            validate_string_list_fields(
                &val,
                &["tiers", "scopes", "memory_kinds", "path_prefixes"],
            )?;
            validate_top_k(&mut val, 5)?;
            scope_service_body(&mut val, &ctx.principal, &state)?;
            let payload = project_service_payload("/v1/memory/search", val);
            dispatch_value(&state, "/v1/memory/search", payload).await
        } else {
            validate_pydantic_fields(&val, &["query"], &[("query", false)], &[])?;
            validate_string_list_fields(
                &val,
                &["tiers", "scopes", "memory_kinds", "path_prefixes"],
            )?;
            validate_top_k(&mut val, 20)?;
            let mut p = ctx.principal.clone();
            resolve_jwt_workspace_id(&mut val, &mut p, &state, false)?;
            apply_gateway_scope(&mut val, &p, &state, false)?;
            dispatch_value(&state, "/v1/memory/search", val).await
        }
    }
    .await;
    res.unwrap_or_else(IntoResponse::into_response)
}

async fn handle_simple_post(state: &AppState, ctx: &Ctx, raw: &[u8], path: &str) -> Response {
    match handle_simple_post_inner(state, ctx, raw, path).await {
        Ok(r) => r,
        Err(e) => e.into_response(),
    }
}

async fn handle_simple_post_inner(
    state: &AppState,
    ctx: &Ctx,
    raw: &[u8],
    path: &str,
) -> Result<Response, ApiError> {
    let mut val = parse_body(raw)?;
    if matches!(
        path,
        "/v1/memory/read" | "/v1/memory/delete" | "/v1/memory/index/rebuild"
    ) {
        reject_removed_tiers(&val, path)?;
    }
    if ctx.is_service_key {
        match path {
            "/v1/memory/read" => {
                validate_pydantic_fields(
                    &val,
                    &["tenant_id", "workspace_id", "tier"],
                    &[
                        ("tenant_id", false),
                        ("workspace_id", false),
                        ("tier", false),
                        ("conversation_id", true),
                        ("task_id", true),
                        ("user_id", true),
                        ("key", true),
                        ("query", true),
                        ("actor_user_id", true),
                        ("actor_role", true),
                    ],
                    &[],
                )?;
                validate_string_list_fields(&val, &["scopes"])?;
            }
            "/v1/memory/get" => {
                validate_pydantic_fields(
                    &val,
                    &["tenant_id", "workspace_id", "path"],
                    &[
                        ("tenant_id", false),
                        ("workspace_id", false),
                        ("path", false),
                        ("actor_user_id", true),
                        ("actor_role", true),
                    ],
                    &[],
                )?;
            }
            _ => {
                validate_pydantic_fields(
                    &val,
                    &["tenant_id", "workspace_id"],
                    &[
                        ("tenant_id", false),
                        ("workspace_id", false),
                        ("actor_user_id", true),
                        ("actor_role", true),
                    ],
                    &[],
                )?;
            }
        }
        scope_service_body(&mut val, &ctx.principal, state)?;
        let payload = project_service_payload(path, val);
        if path == "/v1/memory/delete" {
            let req: DeleteRequest = serde_json::from_value(payload.clone())
                .map_err(|e| ApiError::new(422, e.to_string()))?;
            req.validate_selector()
                .map_err(|e| ApiError::new(e.status, e.detail))?;
        }
        return dispatch_value(state, path, payload).await;
    }

    // JWT gateway proxy requests: tenant/workspace/actor derived server-side.
    let required_jwt: &[&str] = match path {
        "/v1/memory/read" => &["tier"],
        "/v1/memory/get" => &["path"],
        _ => &[],
    };
    validate_pydantic_fields(
        &val,
        required_jwt,
        &[
            ("tier", false),
            ("path", false),
            ("conversation_id", true),
            ("task_id", true),
            ("user_id", true),
            ("key", true),
            ("query", true),
        ],
        &[],
    )?;
    validate_string_list_fields(&val, &["scopes"])?;
    let mut p = ctx.principal.clone();
    let ws_write = matches!(path, "/v1/memory/index/rebuild" | "/v1/memory/delete");
    resolve_jwt_workspace_id(&mut val, &mut p, state, ws_write)?;
    apply_gateway_scope(&mut val, &p, state, false)?;
    if path == "/v1/memory/delete" {
        let req: DeleteRequest =
            serde_json::from_value(val.clone()).map_err(|e| ApiError::new(422, e.to_string()))?;
        req.validate_selector()
            .map_err(|e| ApiError::new(e.status, e.detail))?;
    }
    dispatch_value(state, path, val).await
}

macro_rules! simple_post_handler {
    ($name:ident, $path:literal) => {
        async fn $name(
            State(state): State<AppState>,
            axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
            raw: axum::body::Bytes,
        ) -> Response {
            handle_simple_post(&state, &ctx, &raw, $path).await
        }
    };
}

simple_post_handler!(read_handler, "/v1/memory/read");
simple_post_handler!(get_handler, "/v1/memory/get");
simple_post_handler!(delete_handler, "/v1/memory/delete");
simple_post_handler!(stats_handler, "/v1/memory/stats");
simple_post_handler!(rebuild_handler, "/v1/memory/index/rebuild");

async fn retrieve_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    raw: axum::body::Bytes,
) -> Response {
    match retrieve_impl(&state, &ctx, &raw).await {
        Ok((r, identity, query)) => attach_documents_if_enabled(r, &identity, &query).await,
        Err(e) => e.into_response(),
    }
}

async fn retrieve_impl(
    state: &AppState,
    ctx: &Ctx,
    raw: &[u8],
) -> Result<(Response, DocsCallerIdentity, String), ApiError> {
    let mut val = parse_body(raw)?;
    reject_removed_tiers(&val, "/v1/memory/retrieve")?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, state, false)?;
        let is_admin = p.role.as_deref() == Some("admin");
        if let Some(arr) = val.get_mut("queries").and_then(|q| q.as_array_mut()) {
            for q in arr.iter_mut() {
                if let Some(obj) = q.as_object_mut() {
                    if !is_admin && is_private_tier(obj.get("tier")) {
                        obj.insert("user_id".into(), Value::String(p.sub.clone()));
                    }
                }
            }
        }
        apply_gateway_scope(&mut val, &p, state, false)?;
    } else {
        scope_service_body(&mut val, &p, state)?;
    }
    if let Some(q) = val.get("queries").and_then(Value::as_array) {
        if q.is_empty() || q.len() > 16 {
            return Err(ApiError::new(
                422,
                "queries must contain between 1 and 16 items",
            ));
        }
    }
    if let Some(tm) = val.get("timeout_ms").and_then(Value::as_u64) {
        if tm == 0 || tm > 15000 {
            return Err(ApiError::new(422, "timeout_ms must be between 1 and 15000"));
        }
    }
    let docs_identity = docs_caller_identity(ctx, &p, &val);
    let docs_query = val
        .get("queries")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(|q| q.get("query").and_then(Value::as_str))
                .map(str::trim)
                .find(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    let resp = dispatch_value(state, "/v1/memory/retrieve", val).await?;
    Ok((resp, docs_identity, docs_query))
}

async fn status_handler(
    State(state): State<AppState>,
    axum::extract::Extension(_ctx): axum::extract::Extension<Ctx>,
) -> Response {
    if let Some(GatewayUpstream::Http {
        base_url,
        service_key,
        timeout,
        ..
    }) = &state.upstream
    {
        return forward_upstream_http(
            &state,
            base_url,
            service_key.as_ref(),
            *timeout,
            axum::http::Method::GET,
            "/v1/memory/status",
            None,
        )
        .await
        .map(upstream_pair_into_response)
        .unwrap_or_else(IntoResponse::into_response);
    }
    let profile = profile_of(&state);
    let caps = common_status_caps(&state);
    let mut data = match &state.backend {
        MemoryBackendHandle::Local(b) => b.status().await,
        MemoryBackendHandle::Byrag(b) => b.status().await,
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
        obj.entry("graph_enabled".to_string()).or_insert_with(|| {
            Value::String(std::env::var("AGENT_MEMORY_GRAPH_ENABLED").unwrap_or_default())
        });
    }
    Json(success_json(data)).into_response()
}

fn docs_caller_identity(ctx: &Ctx, p: &AuthPrincipal, val: &Value) -> DocsCallerIdentity {
    if ctx.is_service_key {
        // Authenticated internal service-key caller: tenant/workspace/actor already
        // scoped and validated by scope_service_body (never from a privileged role).
        let tenant_id = val
            .get("tenant_id")
            .and_then(Value::as_str)
            .unwrap_or(&p.tenant_id)
            .trim()
            .to_string();
        let workspace_id = val
            .get("workspace_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let actor = val
            .get("actor_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                val.get("user_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        DocsCallerIdentity {
            tenant_id,
            workspace_id,
            actor_user_id: actor,
        }
    } else {
        // JWT caller: ALWAYS use the authenticated principal's identity — never body fields.
        DocsCallerIdentity {
            tenant_id: p.tenant_id.clone(),
            workspace_id: p.workspace_id.clone().unwrap_or_default(),
            actor_user_id: Some(p.sub.clone()),
        }
    }
}

async fn attach_documents_if_enabled(
    resp: Response,
    identity: &DocsCallerIdentity,
    question: &str,
) -> Response {
    let Some(client) = ByragDocsClient::from_env() else {
        return resp;
    };
    if !resp.status().is_success() {
        return resp;
    }
    let (parts, body) = resp.into_parts();
    let bytes = match axum::body::to_bytes(body, 16 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => {
            return Response::from_parts(parts, axum::body::Body::empty());
        }
    };
    let mut val: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return Response::from_parts(parts, axum::body::Body::from(bytes)),
    };
    let docs = client.fetch_documents(identity, question).await;
    if let Some(obj) = val.get_mut("data").and_then(Value::as_object_mut) {
        obj.entry("documents".to_string()).or_insert(docs);
    } else if let Some(obj) = val.as_object_mut() {
        obj.entry("documents".to_string()).or_insert(docs);
    }
    let encoded = serde_json::to_vec(&val).unwrap_or_else(|_| bytes.to_vec());
    let mut out = Response::from_parts(parts, axum::body::Body::from(encoded));
    out.headers_mut().remove(axum::http::header::CONTENT_LENGTH);
    out
}

async fn context_handler(
    State(state): State<AppState>,
    axum::extract::Extension(ctx): axum::extract::Extension<Ctx>,
    OriginalUri(uri): OriginalUri,
    raw: axum::body::Bytes,
) -> Response {
    match context_impl(&state, &ctx, &raw, uri.path()).await {
        Ok((r, identity, query)) => attach_documents_if_enabled(r, &identity, &query).await,
        Err(e) => e.into_response(),
    }
}

async fn context_impl(
    state: &AppState,
    ctx: &Ctx,
    raw: &[u8],
    incoming_path: &str,
) -> Result<(Response, DocsCallerIdentity, String), ApiError> {
    let mut val = parse_body(raw)?;
    let mut p = ctx.principal.clone();
    if !ctx.is_service_key {
        resolve_jwt_workspace_id(&mut val, &mut p, state, false)?;
        apply_gateway_scope(&mut val, &p, state, false)?;
        let requested_uid = val
            .get("user_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .unwrap_or("");
        if !requested_uid.is_empty() && requested_uid != p.sub && p.role.as_deref() != Some("admin")
        {
            return Err(ApiError::new(403, "memory user scope denied"));
        }
        if requested_uid.is_empty() {
            val["user_id"] = Value::String(p.sub.clone());
        }
    } else {
        validate_pydantic_fields(
            &val,
            &["tenant_id", "workspace_id", "query"],
            &[
                ("query", false),
                ("user_id", true),
                ("conversation_id", true),
                ("task_id", true),
            ],
            &[],
        )?;
        scope_service_body(&mut val, &p, state)?;
        // C-05: context.rs STM lane hardcodes `user_id: None` and relies on
        // `actor_user_id` to resolve the private owner. When a trusted service-key
        // caller supplies `user_id` without explicit `actor_user_id`, bind the fan-out
        // actor to `user_id` (preserving any explicit privileged role, else "user")
        // so that user's preferences and STM are actually retrieved. When neither
        // actor_user_id nor user_id is given on a non-privileged role, skip private
        // lanes instead of failing the whole context call with 403.
        let role_lower = val
            .get("actor_role")
            .and_then(Value::as_str)
            .unwrap_or("user")
            .trim()
            .to_ascii_lowercase();
        let is_privileged_role = matches!(
            role_lower.as_str(),
            "admin" | "owner" | "service" | "system"
        );
        let actor_present = val
            .get("actor_user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .is_some();
        let requested_uid = val
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        if !actor_present {
            if let Some(uid) = requested_uid {
                val["actor_user_id"] = Value::String(uid);
                if !is_privileged_role {
                    val["actor_role"] = Value::String("user".into());
                }
            } else if !is_privileged_role {
                val["include_stm"] = Value::Bool(false);
                val["include_preferences"] = Value::Bool(false);
            }
        }
    }

    let docs_identity = docs_caller_identity(ctx, &p, &val);
    let docs_query = val
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if let Some(GatewayUpstream::Http {
        base_url,
        service_key,
        timeout,
        ..
    }) = &state.upstream
    {
        // Preserve incoming path (`/v1/memory/context` vs `/v1/memory/build_context`).
        let mut forward_body = val.clone();
        if forward_body.get("query").is_none() {
            forward_body["query"] = Value::String(String::new());
        }
        return forward_upstream_http(
            state,
            base_url,
            service_key.as_ref(),
            *timeout,
            axum::http::Method::POST,
            incoming_path,
            Some(forward_body),
        )
        .await
        .map(upstream_pair_into_response)
        .map(|r| (r, docs_identity.clone(), docs_query.clone()));
    }

    let req: ContextRequest =
        serde_json::from_value(val.clone()).map_err(|e| ApiError::new(422, e.to_string()))?;
    let result = match &state.context_planner {
        Some(planner) => state
            .backend
            .build_context_with_planner(req, planner.as_ref())
            .await
            .map_err(|e| ApiError::from_backend(&e))?,
        None => state
            .backend
            .build_context(req)
            .await
            .map_err(|e| ApiError::from_backend(&e))?,
    };
    amf_metrics::METRICS.inc_counter("build_context_calls");
    Ok((
        Json(success_json(json!({
            "messages": result.messages,
            "content": result.content,
            "backend_calls": result.backend_calls,
            "prefix_stable": result.prefix_stable,
            "prompt_chars": result.prompt_chars,
            "degraded": result.degraded,
            "state": result.state,
            "stable_prefix": result.stable_prefix,
            "dynamic_context": result.dynamic_context,
        })))
        .into_response(),
        docs_identity,
        docs_query,
    ))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn project_service_payload_write_preserves_canonical_fields_and_strips_top_level_user_id() {
        let body = json!({
            "tenant_id": "t",
            "workspace_id": "w",
            "tier": "preferences",
            "scope": "user",
            "content": "theme: dark",
            "user_id": "alice",
            "key": "theme",
            "value": {"mode": "dark"},
            "ttl_s": 60,
            "conversation_id": "conv-1",
            "task_id": "task-1",
            "actor_user_id": "svc",
            "actor_role": "service",
            "data": {"key": "theme", "value": {"mode": "dark"}, "valid_from": "2027-01-01T00:00:00Z"},
            "occurred_at": "2027-01-01T00:00:00Z",
            "occurred_from": 1700000000,
            "occurred_to": 1700000100,
            "valid_from": "2027-01-01T00:00:00Z",
            "valid_until": "2028-01-01T00:00:00Z",
            "expires_at": 1893456000,
            "supersedes": ["entry-1"],
            "auto_supersede": true,
            "custom_extra": {"keep": true},
            "metadata": {"source": "api"}
        });
        let out = project_service_payload("/v1/memory/write", body);
        // Top-level user_id is stripped (app.py parity) and mirrored into metadata.user_id.
        assert!(out.get("user_id").is_none(), "{out}");
        assert_eq!(out["metadata"]["user_id"], json!("alice"));
        assert_eq!(out["metadata"]["source"], json!("api"));
        assert_eq!(out["metadata"]["conversation_id"], json!("conv-1"));
        assert_eq!(out["metadata"]["task_id"], json!("task-1"));
        // Existing canonical fields survive verbatim.
        for k in [
            "tenant_id",
            "workspace_id",
            "tier",
            "scope",
            "content",
            "actor_user_id",
            "actor_role",
        ] {
            assert!(out.get(k).is_some(), "missing {k}: {out}");
        }
        // 3-tier canonical fields are preserved (including extras from the flattened map).
        assert_eq!(
            out["data"],
            json!({"key": "theme", "value": {"mode": "dark"}, "valid_from": "2027-01-01T00:00:00Z"})
        );
        assert_eq!(out["key"], json!("theme"));
        assert_eq!(out["value"], json!({"mode": "dark"}));
        assert_eq!(out["ttl_s"], json!(60));
        assert_eq!(out["occurred_at"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(out["occurred_from"], json!(1700000000));
        assert_eq!(out["occurred_to"], json!(1700000100));
        assert_eq!(out["valid_from"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(out["valid_until"], json!("2028-01-01T00:00:00Z"));
        assert_eq!(out["expires_at"], json!(1893456000));
        assert_eq!(out["supersedes"], json!(["entry-1"]));
        assert_eq!(out["auto_supersede"], json!(true));
        assert_eq!(out["custom_extra"], json!({"keep": true}));
        assert_eq!(out["conversation_id"], json!("conv-1"));
        assert_eq!(out["task_id"], json!("task-1"));
    }

    #[test]
    fn project_service_payload_write_keeps_existing_metadata_user_id() {
        let body = json!({
            "tenant_id": "t", "workspace_id": "w", "tier": "preferences", "scope": "user",
            "content": "k: v", "user_id": "bob", "metadata": {"user_id": "alice", "key": "k", "value": "v"}
        });
        let out = project_service_payload("/v1/memory/write", body);
        assert!(out.get("user_id").is_none());
        assert_eq!(out["metadata"]["user_id"], json!("alice"));
    }

    #[test]
    fn project_service_payload_search_and_read_preserve_bitemporal_and_filter_fields() {
        let search = json!({
            "tenant_id": "t", "workspace_id": "w", "query": "q", "top_k": 5,
            "tiers": ["semantic"], "as_of": "2027-01-01T00:00:00Z",
            "valid_at": 1700000000, "include_superseded": true,
            "entity": "svc_a", "relation": "hosted_in", "memory_url": "http://evil"
        });
        let out = project_service_payload("/v1/memory/search", search);
        assert_eq!(out["as_of"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(out["valid_at"], json!(1700000000));
        assert_eq!(out["include_superseded"], json!(true));
        assert_eq!(out["entity"], json!("svc_a"));
        assert_eq!(out["relation"], json!("hosted_in"));
        assert!(out.get("memory_url").is_none());

        let read = json!({
            "tenant_id": "t", "workspace_id": "w", "tier": "stm",
            "exclude_recent_turns": 3, "as_of": 1700000000, "valid_at": "2027-01-01T00:00:00Z",
            "include_superseded": true, "extra_param": 1
        });
        let out = project_service_payload("/v1/memory/read", read);
        assert_eq!(out["exclude_recent_turns"], json!(3));
        assert_eq!(out["as_of"], json!(1700000000));
        assert_eq!(out["valid_at"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(out["include_superseded"], json!(true));
        assert_eq!(out["extra_param"], json!(1));
    }

    #[test]
    fn reject_removed_tiers_covers_write_read_search_retrieve() {
        for tier in ["wm", "WM", " wm ", "graph", "Graph"] {
            let expected = format!("Unsupported tier: {}", tier.trim().to_lowercase());
            for path in ["/v1/memory/write", "/v1/memory/read"] {
                let err = reject_removed_tiers(&json!({"tier": tier}), path).unwrap_err();
                assert_eq!(err.status, StatusCode::UNPROCESSABLE_ENTITY);
                assert_eq!(err.detail, json!(expected));
            }
            let err = reject_removed_tiers(
                &json!({"tier": "semantic", "target": tier}),
                "/v1/memory/write",
            )
            .unwrap_err();
            assert_eq!(err.detail, json!(expected));
            let err = reject_removed_tiers(
                &json!({"query": "q", "tiers": ["semantic", tier]}),
                "/v1/memory/search",
            )
            .unwrap_err();
            assert_eq!(err.detail, json!(expected));
            let err = reject_removed_tiers(
                &json!({"queries": [{"name": "q1", "kind": "read", "tier": tier}]}),
                "/v1/memory/retrieve",
            )
            .unwrap_err();
            assert_eq!(err.detail, json!(expected));
        }
        for path in [
            "/v1/memory/write",
            "/v1/memory/read",
            "/v1/memory/search",
            "/v1/memory/retrieve",
        ] {
            assert!(reject_removed_tiers(&json!({"tier": "semantic"}), path).is_ok());
            assert!(reject_removed_tiers(&json!({}), path).is_ok());
            assert!(reject_removed_tiers(&json!({"tier": null}), path).is_ok());
        }
    }
}

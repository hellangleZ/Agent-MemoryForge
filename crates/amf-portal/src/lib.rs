//! Portal `/portal/v1/*` routes (39 endpoints), auth/session handling and portal shell helpers.
//!
//! Owner: **Worker B1** (`crates/amf-portal/**` and `crates/amf-store/**`).
//!
//! Route ownership contract:
//! - [`router`] / [`routes`] / [`portal_router`] register ONLY the 39 `/portal/v1/*` endpoints
//!   (30 distinct paths, 39 method+path pairs) from `agent_runtime/product/gateway/portal_routes.py`.
//! - Portal HTML shell is exposed via [`portal_shell_html`] and [`shell_router`] (mounted at `/portal-shell`,
//!   never colliding with `/api`, `/v1/*` or Next.js `portal-ui`).

pub(crate) mod handlers;
pub mod mcp;
mod monitoring;
pub mod user_admin_sync;

pub use handlers::PortalMeResponse;

use amf_store::{AuthStore, ConfigStore, ConversationStore, ObsStore, UsageStore};
use axum::{
    response::Html,
    routing::{delete, get, patch, post},
    Router,
};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, sync::Arc};

pub const DEFAULT_PORTAL_V1_ENDPOINT_COUNT: usize = 39;

/// Exact 39 method+path pairs from `portal_routes.py` at `9496a68` (unchanged on `origin/main` `1075bf5`).
pub const PORTAL_V1_ENDPOINTS: [&str; 39] = [
    "POST /portal/v1/signup",
    "POST /portal/v1/login",
    "POST /portal/v1/token/refresh",
    "POST /portal/v1/logout",
    "POST /portal/v1/password/change",
    "GET /portal/v1/me",
    "GET /portal/v1/tools",
    "GET /portal/v1/agents",
    "POST /portal/v1/agents",
    "DELETE /portal/v1/agents/{agent_id}",
    "GET /portal/v1/tools/status",
    "GET /portal/v1/tools/policy",
    "POST /portal/v1/tools/policy",
    "GET /portal/v1/workspace/config",
    "GET /portal/v1/workspace/secrets",
    "POST /portal/v1/workspace/secrets",
    "POST /portal/v1/workspace/config",
    "POST /portal/v1/workspace/apply",
    "POST /portal/v1/memory/read",
    "POST /portal/v1/memory/stats",
    "POST /portal/v1/memory/index/rebuild",
    "GET /portal/v1/monitoring/metrics",
    "GET /portal/v1/monitoring/audit",
    "GET /portal/v1/monitoring/metrics/export",
    "GET /portal/v1/monitoring/audit/export",
    "GET /portal/v1/admin/usage",
    "GET /portal/v1/admin/quotas",
    "POST /portal/v1/admin/quotas",
    "GET /portal/v1/workspaces",
    "GET /portal/v1/workspaces/{workspace_id}",
    "DELETE /portal/v1/workspaces/{workspace_id}",
    "GET /portal/v1/workspaces/{workspace_id}/members",
    "POST /portal/v1/workspaces/{workspace_id}/members",
    "DELETE /portal/v1/workspaces/{workspace_id}/members/{user_id}",
    "GET /portal/v1/admin/users",
    "POST /portal/v1/admin/users",
    "PATCH /portal/v1/admin/users/{username}",
    "POST /portal/v1/admin/users/{username}/password",
    "DELETE /portal/v1/admin/users/{username}",
];

#[derive(Clone)]
pub struct PortalState {
    pub auth: Arc<dyn AuthStore>,
    pub usage: Arc<dyn UsageStore>,
    pub obs: Arc<dyn ObsStore>,
    pub config: Arc<dyn ConfigStore>,
    pub conversations: Arc<dyn ConversationStore>,
    pub jwt_secret: String,
    pub jwt_alg: String,
    pub jwt_audience: String,
    pub jwt_expires_in_s: i64,
    pub is_production: bool,
    pub default_memory_service_url: String,
    pub memory_url_allowlist: Vec<String>,
    pub service_api_key: Option<String>,
    pub portal_config_path: Option<PathBuf>,
    pub applied_mcp: Arc<amf_contract::AppliedMcpRegistry>,
}

impl PortalState {
    pub fn jwt_config(&self) -> (&str, &str, &str) {
        (&self.jwt_secret, &self.jwt_alg, &self.jwt_audience)
    }

    pub fn from_env(
        auth: Arc<dyn AuthStore>,
        usage: Arc<dyn UsageStore>,
        obs: Arc<dyn ObsStore>,
        config: Arc<dyn ConfigStore>,
        conversations: Arc<dyn ConversationStore>,
    ) -> Self {
        let env_name = std::env::var("APP_ENV")
            .or_else(|_| std::env::var("ENVIRONMENT"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let is_production = matches!(env_name.as_str(), "prod" | "production");
        let allowlist = std::env::var("AGENT_GATEWAY_MEMORY_URL_ALLOWLIST")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('/').to_ascii_lowercase())
            .collect();
        Self {
            auth,
            usage,
            obs,
            config,
            conversations,
            jwt_secret: std::env::var("AUTH_JWT_SECRET").unwrap_or_else(|_| "dev-secret".into()),
            jwt_alg: std::env::var("AUTH_JWT_ALG").unwrap_or_else(|_| "HS256".into()),
            jwt_audience: std::env::var("AUTH_JWT_AUDIENCE").unwrap_or_else(|_| "portal".into()),
            jwt_expires_in_s: std::env::var("AUTH_ACCESS_TOKEN_EXPIRES_IN_S")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(3600),
            is_production,
            default_memory_service_url: std::env::var("MEMORY_SERVICE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8001".into())
                .trim_end_matches('/')
                .to_ascii_lowercase(),
            memory_url_allowlist: allowlist,
            service_api_key: amf_contract::first_non_empty_env(&[
                "MEMORY_SERVICE_API_KEY",
                "AGENT_MEMORY_SERVICE_API_KEY",
            ]),
            portal_config_path: std::env::var("PORTAL_CONFIG_PATH").ok().map(PathBuf::from),
            applied_mcp: Arc::new(amf_contract::AppliedMcpRegistry::new()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: i64,
}

/// Un-stated router (`axum::Router<Arc<PortalState>>`).
pub fn portal_router() -> Router<Arc<PortalState>> {
    Router::new()
        .route("/portal/v1/signup", post(handlers::signup))
        .route("/portal/v1/login", post(handlers::login))
        .route("/portal/v1/token/refresh", post(handlers::token_refresh))
        .route("/portal/v1/logout", post(handlers::logout))
        .route(
            "/portal/v1/password/change",
            post(handlers::password_change),
        )
        .route("/portal/v1/me", get(handlers::me))
        .route("/portal/v1/tools", get(handlers::list_tools))
        .route(
            "/portal/v1/agents",
            get(handlers::list_agents).post(handlers::upsert_agent),
        )
        .route(
            "/portal/v1/agents/{agent_id}",
            delete(handlers::delete_agent),
        )
        .route("/portal/v1/tools/status", get(handlers::tools_status))
        .route(
            "/portal/v1/tools/policy",
            get(handlers::get_tool_policy).post(handlers::set_tool_policy),
        )
        .route(
            "/portal/v1/workspace/config",
            get(handlers::get_workspace_config).post(handlers::set_workspace_config),
        )
        .route(
            "/portal/v1/workspace/secrets",
            get(handlers::get_workspace_secrets).post(handlers::set_workspace_secrets),
        )
        .route(
            "/portal/v1/workspace/apply",
            post(handlers::apply_workspace_config),
        )
        .route("/portal/v1/memory/read", post(handlers::memory_read))
        .route("/portal/v1/memory/stats", post(handlers::memory_stats))
        .route(
            "/portal/v1/memory/index/rebuild",
            post(handlers::memory_index_rebuild),
        )
        .route(
            "/portal/v1/monitoring/metrics",
            get(handlers::monitoring_metrics_req),
        )
        .route(
            "/portal/v1/monitoring/audit",
            get(handlers::monitoring_audit_req),
        )
        .route(
            "/portal/v1/monitoring/metrics/export",
            get(handlers::monitoring_metrics_export_req),
        )
        .route(
            "/portal/v1/monitoring/audit/export",
            get(handlers::monitoring_audit_export_req),
        )
        .route("/portal/v1/admin/usage", get(handlers::admin_usage_req))
        .route(
            "/portal/v1/admin/quotas",
            get(handlers::list_admin_quotas_req).post(handlers::set_admin_quota_req),
        )
        .route("/portal/v1/workspaces", get(handlers::list_workspaces))
        .route(
            "/portal/v1/workspaces/{workspace_id}",
            get(handlers::get_workspace).delete(handlers::delete_workspace),
        )
        .route(
            "/portal/v1/workspaces/{workspace_id}/members",
            get(handlers::list_workspace_members).post(handlers::add_workspace_member),
        )
        .route(
            "/portal/v1/workspaces/{workspace_id}/members/{user_id}",
            delete(handlers::delete_workspace_member),
        )
        .route(
            "/portal/v1/admin/users",
            get(handlers::list_admin_users).post(handlers::create_admin_user),
        )
        .route(
            "/portal/v1/admin/users/{username}",
            patch(handlers::update_admin_user).delete(handlers::delete_admin_user),
        )
        .route(
            "/portal/v1/admin/users/{username}/password",
            post(handlers::reset_admin_user_password),
        )
        .route(
            "/portal/v1/admin/users/disable",
            post(user_admin_sync::disable_user),
        )
        .route(
            "/portal/v1/admin/users/enable",
            post(user_admin_sync::enable_user),
        )
        .route(
            "/portal/v1/admin/users/status",
            get(user_admin_sync::list_user_status),
        )
        .route(
            "/portal/v1/admin/byrag/sync-users",
            post(user_admin_sync::bulk_sync_users),
        )
}

pub fn router(state: Arc<PortalState>) -> Router<Arc<PortalState>> {
    let _ = state;
    portal_router()
}

pub fn routes(state: Arc<PortalState>) -> Router<Arc<PortalState>> {
    router(state)
}

/// Python `_portal_shell_html()` legacy compatibility string.
pub fn portal_shell_html() -> String {
    let route_hints = [
        "/portal/signup",
        "/portal/login",
        "/portal/workspaces",
        "/portal/agents",
        "/portal/chat/",
        "/portal/runs",
        "/portal/monitoring",
        "/portal/v1/signup",
        "/portal/v1/login",
        "/portal/v1/me",
        "/v1/agents",
        "/v1/chat",
    ]
    .join(" ");
    format!(
        "<html><head><title>Agent Portal</title></head><body><h1>Agent Portal</h1></body></html>\n<!-- portal-routes: {route_hints} -->"
    )
}

async fn portal_shell_handler() -> Html<String> {
    Html(portal_shell_html())
}

/// Optional portal shell hook mounted at `/portal-shell` (non-conflicting with `/api` and `portal-ui`).
pub fn shell_router() -> Router {
    Router::new().route("/portal-shell", get(portal_shell_handler))
}

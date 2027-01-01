//! Cross-cutting ops surface: rate limiting, CORS, security headers, quotas/metrics hooks.
//!
//! Owner: **Worker D** (`crates/amf-ops/**`).
//! Mounted outermost by `amf-api::build_router` via [`apply_middleware`].

pub mod rate_limit;
pub mod security;

use axum::Router;
use serde::{Deserialize, Serialize};

pub use rate_limit::{RateLimitDecision, RateLimiter};
pub use security::{cors_layer, security_headers, security_headers_middleware};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpsConfig {
    pub login_rate_limit_max: usize,
    pub login_rate_limit_window_s: f64,
    pub login_rate_limit_disabled: bool,
    pub login_rate_limit_trusted_proxies: Vec<String>,
    pub cors_allow_origins: Vec<String>,
    pub cors_allow_credentials: bool,
    pub security_headers_enabled: bool,
    pub is_production: bool,
}

impl Default for OpsConfig {
    fn default() -> Self {
        Self {
            login_rate_limit_max: 20,
            login_rate_limit_window_s: 60.0,
            login_rate_limit_disabled: false,
            login_rate_limit_trusted_proxies: Vec::new(),
            cors_allow_origins: vec!["*".into()],
            cors_allow_credentials: false,
            security_headers_enabled: true,
            is_production: false,
        }
    }
}

impl OpsConfig {
    pub fn from_env(is_production: bool) -> Self {
        let def = Self::default();
        let cors = std::env::var("PORTAL_CORS_ORIGINS")
            .ok()
            .or_else(|| std::env::var("CORS_ALLOW_ORIGINS").ok())
            .or_else(|| std::env::var("AGENT_GATEWAY_CORS_ORIGINS").ok())
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or(def.cors_allow_origins);
        let cors_is_wildcard = cors_is_any(&cors);
        let proxies_raw = std::env::var("LOGIN_RATE_LIMIT_TRUSTED_PROXIES")
            .or_else(|_| std::env::var("TRUSTED_PROXIES"))
            .unwrap_or_default();
        Self {
            login_rate_limit_max: std::env::var("LOGIN_RATE_LIMIT_MAX")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(def.login_rate_limit_max)
                .max(1),
            login_rate_limit_window_s: std::env::var("LOGIN_RATE_LIMIT_WINDOW_S")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(def.login_rate_limit_window_s)
                .max(1.0),
            login_rate_limit_disabled: env_bool("LOGIN_RATE_LIMIT_DISABLED", false),
            login_rate_limit_trusted_proxies: proxies_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            cors_allow_origins: cors,
            cors_allow_credentials: env_bool("PORTAL_CORS_ALLOW_CREDENTIALS", true)
                && !cors_is_wildcard,
            security_headers_enabled: env_bool("PORTAL_SECURITY_HEADERS_ENABLED", true),
            is_production,
        }
    }
}

fn cors_is_any(origins: &[String]) -> bool {
    origins.iter().any(|o| o == "*")
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
    {
        Some(v) if ["1", "true", "yes", "on"].contains(&v.as_str()) => true,
        Some(v) if ["0", "false", "no", "off"].contains(&v.as_str()) => false,
        _ => default,
    }
}

/// Extra non-conflicting ops routes (Worker D may add `/ops/*` or `/admin/metrics/*` here only).
/// Do NOT register `/metrics`, `/metrics.json`, `/health`, `/readyz`, `/healthz`, `/v1/memory/*`,
/// `/v1/chat*`, `/v1/agents`, `/v1/runs*`, `/v1/full-chain/*`, or `/portal/v1/*` here.
pub fn router() -> Router {
    Router::new()
}

/// Apply CORS, security headers, and login rate limiting to the merged gateway router.
pub fn apply_middleware(router: Router, cfg: &OpsConfig) -> Router {
    let mut app = router;
    if !cfg.login_rate_limit_disabled {
        let limiter = std::sync::Arc::new(RateLimiter::new(
            cfg.login_rate_limit_max,
            cfg.login_rate_limit_window_s,
            cfg.login_rate_limit_trusted_proxies.clone(),
        ));
        app = app.layer(axum::middleware::from_fn_with_state(
            limiter,
            rate_limit::rate_limit_middleware,
        ));
    }
    if cfg.security_headers_enabled {
        app = app.layer(axum::middleware::from_fn_with_state(
            cfg.is_production,
            security::security_headers_middleware,
        ));
    }
    app.layer(cors_layer(cfg))
}

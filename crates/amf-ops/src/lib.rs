//! Cross-cutting ops surface: login rate limiting, CORS, and security headers.
//!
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
        Self::from_env_with_env(is_production, |name| std::env::var(name).ok())
    }

    pub fn from_env_with_env<F>(is_production: bool, get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let def = Self::default();
        // Python app.py at 9496a68 installs no CORSMiddleware (same-origin Next.js rewrites).
        // Explicit origins env opts into CORS; unset origins default to `*` with credentials=false.
        let explicit_origins = [
            "PORTAL_CORS_ORIGINS",
            "CORS_ALLOW_ORIGINS",
            "AGENT_GATEWAY_CORS_ORIGINS",
            "ALLOWED_ORIGINS",
        ]
        .iter()
        .filter_map(|k| get(k))
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect::<Vec<_>>()
        })
        .find(|v| !v.is_empty());
        let cors = explicit_origins.unwrap_or_else(|| def.cors_allow_origins.clone());
        let cors_is_wildcard = cors.iter().any(|o| o == "*");

        let proxies_raw = get("LOGIN_RATE_LIMIT_TRUSTED_PROXIES")
            .filter(|s| !s.is_empty())
            .or_else(|| get("TRUSTED_PROXIES"))
            .unwrap_or_default();

        let window_raw = get("LOGIN_RATE_LIMIT_WINDOW_S")
            .and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    t.parse::<i64>().ok()
                }
            })
            .unwrap_or(60)
            .max(1) as f64;
        let max_raw = get("LOGIN_RATE_LIMIT_MAX")
            .and_then(|s| {
                let t = s.trim().to_string();
                if t.is_empty() {
                    None
                } else {
                    t.parse::<i64>().ok()
                }
            })
            .unwrap_or(20)
            .max(1) as usize;

        let disabled = get("LOGIN_RATE_LIMIT_DISABLED")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "on"
                )
            })
            .unwrap_or(false);

        Self {
            login_rate_limit_max: max_raw,
            login_rate_limit_window_s: window_raw,
            login_rate_limit_disabled: disabled,
            login_rate_limit_trusted_proxies: proxies_raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            cors_allow_origins: cors,
            cors_allow_credentials: env_bool_with(
                &get,
                "PORTAL_CORS_ALLOW_CREDENTIALS",
                !cors_is_wildcard,
            ) && !cors_is_wildcard,
            security_headers_enabled: env_bool_with(&get, "PORTAL_SECURITY_HEADERS_ENABLED", true),
            is_production,
        }
    }
}

fn env_bool_with<F: Fn(&str) -> Option<String>>(get: &F, name: &str, default: bool) -> bool {
    match get(name).map(|s| s.trim().to_ascii_lowercase()) {
        Some(v) if ["1", "true", "yes", "on"].contains(&v.as_str()) => true,
        Some(v) if ["0", "false", "no", "off"].contains(&v.as_str()) => false,
        _ => default,
    }
}

/// Non-conflicting ops routes; `/metrics`, `/health`, `/readyz`, `/healthz` are owned by `amf-api`/`amf-fullchain`.
pub fn router() -> Router {
    Router::new()
}

/// Apply login rate limiting, security headers, and CORS to the merged gateway router.
/// Layers added last run first (outermost): CORS -> security headers -> rate limit -> router.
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::post, Router};
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn cfg_from(pairs: &[(&str, &str)], prod: bool) -> OpsConfig {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        OpsConfig::from_env_with_env(prod, |k| map.get(k).cloned())
    }

    #[test]
    fn env_parsing_matches_python_defaults_and_disable_values() {
        let d = cfg_from(&[], false);
        assert_eq!(d.login_rate_limit_max, 20);
        assert_eq!(d.login_rate_limit_window_s, 60.0);
        assert!(!d.login_rate_limit_disabled);
        assert!(!d.is_production);

        let c = cfg_from(
            &[
                ("LOGIN_RATE_LIMIT_MAX", "0"),
                ("LOGIN_RATE_LIMIT_WINDOW_S", "0"),
                ("LOGIN_RATE_LIMIT_DISABLED", "TRUE"),
                ("TRUSTED_PROXIES", "10.0.0.0/8"),
                ("PORTAL_CORS_ORIGINS", ""),
                ("CORS_ALLOW_ORIGINS", "https://a.example, https://b.example"),
            ],
            true,
        );
        assert_eq!(c.login_rate_limit_max, 1);
        assert_eq!(c.login_rate_limit_window_s, 1.0);
        assert!(c.login_rate_limit_disabled);
        assert_eq!(c.login_rate_limit_trusted_proxies, vec!["10.0.0.0/8"]);
        assert_eq!(
            c.cors_allow_origins,
            vec!["https://a.example", "https://b.example"]
        );
        assert!(c.cors_allow_credentials);
        assert!(c.is_production);
    }

    #[tokio::test]
    async fn middleware_enforces_429_retry_after_and_prod_hsts() {
        let cfg = cfg_from(
            &[
                ("LOGIN_RATE_LIMIT_MAX", "2"),
                ("LOGIN_RATE_LIMIT_WINDOW_S", "60"),
            ],
            true,
        );
        let app = apply_middleware(
            Router::new()
                .route("/portal/v1/login", post(|| async { "reached" }))
                .route("/portal/v1/me", axum::routing::get(|| async { "me" })),
            &cfg,
        );
        for expected in [200, 200, 429] {
            let req = axum::http::Request::builder()
                .method("POST")
                .uri("/portal/v1/login")
                .header("x-forwarded-for", "203.0.113.55")
                .body(Body::empty())
                .unwrap();
            let resp = app.clone().oneshot(req).await.unwrap();
            assert_eq!(resp.status().as_u16(), expected);
            assert_eq!(
                resp.headers().get("x-content-type-options").unwrap(),
                "nosniff"
            );
            assert!(resp.headers().contains_key("strict-transport-security"));
            if expected == 429 {
                let retry: u64 = resp
                    .headers()
                    .get("retry-after")
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!((1..=60).contains(&retry));
            }
        }
        let req = axum::http::Request::builder()
            .uri("/portal/v1/me")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), 200);
    }
}

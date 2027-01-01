//! Security headers and CORS configuration matching Python gateway deployment contracts.

use axum::{
    extract::Request,
    http::{header, HeaderName, HeaderValue, Method},
    middleware::Next,
    response::Response,
};
use tower_http::cors::{AllowHeaders, AllowMethods, AllowOrigin, CorsLayer, ExposeHeaders};

use crate::OpsConfig;

pub fn security_headers(is_production: bool) -> Vec<(&'static str, &'static str)> {
    let mut headers = vec![
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
        (
            "permissions-policy",
            "camera=(), microphone=(), geolocation=()",
        ),
    ];
    if is_production {
        headers.push((
            "strict-transport-security",
            "max-age=31536000; includeSubDomains",
        ));
    }
    headers
}

pub async fn security_headers_middleware(
    axum::extract::State(is_production): axum::extract::State<bool>,
    req: Request,
    next: Next,
) -> Response {
    let mut resp = next.run(req).await;
    // Mirror Python `response.headers.setdefault(...)` so handler-supplied headers win.
    for (k, v) in security_headers(is_production) {
        if let Ok(hv) = HeaderValue::from_str(v) {
            if let Ok(name) = HeaderName::from_bytes(k.as_bytes()) {
                if !resp.headers().contains_key(&name) {
                    resp.headers_mut().insert(name, hv);
                }
            }
        }
    }
    resp
}

pub fn cors_layer(cfg: &OpsConfig) -> CorsLayer {
    let any_origin = cfg.cors_allow_origins.iter().any(|o| o == "*");
    // Never emit `Access-Control-Allow-Origin: *` together with credentials=true.
    let use_credentials = cfg.cors_allow_credentials && !any_origin;
    let methods = AllowMethods::list([
        Method::GET,
        Method::POST,
        Method::PUT,
        Method::PATCH,
        Method::DELETE,
        Method::OPTIONS,
        Method::HEAD,
    ]);
    let headers = AllowHeaders::list([
        header::AUTHORIZATION,
        header::CONTENT_TYPE,
        header::ACCEPT,
        header::ORIGIN,
        HeaderName::from_static("x-workspace-id"),
        HeaderName::from_static("x-tenant-id"),
        HeaderName::from_static("x-trace-id"),
        HeaderName::from_static("x-request-id"),
        HeaderName::from_static("x-api-key"),
        HeaderName::from_static("x-agent-memory-service-key"),
    ]);
    let expose = ExposeHeaders::list([
        header::CONTENT_TYPE,
        header::CONTENT_DISPOSITION,
        header::RETRY_AFTER,
    ]);
    let base = CorsLayer::new()
        .allow_methods(methods)
        .allow_headers(headers)
        .expose_headers(expose);
    if any_origin {
        return base
            .allow_origin(AllowOrigin::any())
            .allow_credentials(false);
    }
    let origins: Vec<HeaderValue> = cfg
        .cors_allow_origins
        .iter()
        .filter_map(|o| HeaderValue::from_str(o).ok())
        .collect();
    base.allow_origin(AllowOrigin::list(origins))
        .allow_credentials(use_credentials)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{body::Body, routing::get, Router};
    use tower::ServiceExt;

    #[tokio::test]
    async fn headers_and_wildcard_credentials_are_safe() {
        let cfg = OpsConfig {
            cors_allow_origins: vec!["*".into()],
            cors_allow_credentials: true,
            ..OpsConfig::default()
        };
        let app = Router::new()
            .route("/x", get(|| async { "ok" }))
            .layer(cors_layer(&cfg));
        let req = axum::http::Request::builder()
            .uri("/x")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(
            resp.headers()
                .get("access-control-allow-credentials")
                .and_then(|v| v.to_str().ok()),
            None
        );
    }
}

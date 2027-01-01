use axum::{
    extract::{Request, State},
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
    State(is_production): State<bool>,
    req: Request,
    next: Next,
) -> Response {
    let mut resp = next.run(req).await;
    for (k, v) in security_headers(is_production) {
        if let Ok(hv) = HeaderValue::from_str(v) {
            resp.headers_mut().entry(k).or_insert(hv);
        }
    }
    resp
}

pub fn cors_layer(cfg: &OpsConfig) -> CorsLayer {
    let any_origin = cfg.cors_allow_origins.iter().any(|o| o == "*");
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

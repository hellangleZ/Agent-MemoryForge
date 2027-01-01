use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::Mutex;
use tower::ServiceExt;

use amf_portal::mcp::{McpClientSpec, McpTransportConfig, discover_client_tools};
use amf_portal::{PortalState, portal_router};
use amf_store::{
    AuthStore, FileConfigStore, InMemoryAuthStore, InMemoryConversationStore, InMemoryObsStore,
    SqliteUsageStore,
};

static ENV_LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));

struct EnvGuard(Vec<(&'static str, Option<String>)>);

impl EnvGuard {
    fn set(vars: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::new();
        for (k, v) in vars {
            saved.push((*k, std::env::var(k).ok()));
            std::env::set_var(k, v);
        }
        Self(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

async fn portal_harness(
    default_memory_url: &str,
    service_key: Option<&str>,
) -> (Router, Arc<InMemoryAuthStore>) {
    let dir = tempfile::tempdir().unwrap();
    let auth = Arc::new(InMemoryAuthStore::new());
    auth.create_user("admin", "AdminPass123!", "tenant_admin", Some("admin"))
        .await
        .unwrap();
    let config_path = dir.path().join("portal_config.json");
    let state = Arc::new(PortalState {
        auth: auth.clone(),
        usage: Arc::new(SqliteUsageStore::open_in_memory().unwrap()),
        obs: Arc::new(InMemoryObsStore::default()),
        config: Arc::new(FileConfigStore::new(config_path.clone(), [7u8; 32]).unwrap()),
        conversations: Arc::new(InMemoryConversationStore::default()),
        jwt_secret: "portal-test-jwt-secret".into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        jwt_expires_in_s: 3600,
        is_production: false,
        default_memory_service_url: default_memory_url.into(),
        memory_url_allowlist: vec![],
        service_api_key: service_key.map(str::to_string),
        portal_config_path: Some(config_path),
        applied_mcp: std::sync::Arc::new(amf_contract::AppliedMcpRegistry::new()),
    });
    let _keep_dir = dir.keep();
    let app = portal_router().with_state(state);
    (app, auth)
}

async fn login_token(app: &Router) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/portal/v1/login")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"username": "admin", "password": "AdminPass123!"}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&bytes).unwrap();
    val["access_token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn portal_proxy_uses_service_key_ignores_spoofed_host_and_strips_actor_overrides() {
    let _lock = ENV_LOCK.lock().await;
    let seen = Arc::new(tokio::sync::Mutex::new(
        Vec::<(String, String, Value)>::new(),
    ));
    let seen_bg = seen.clone();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/memory/{*rest}",
        post(
            move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
                let seen = seen_bg.clone();
                async move {
                    let key = headers
                        .get("x-agent-memory-service-key")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    seen.lock().await.push((key, auth, val.clone()));
                    axum::Json(json!({"status": "success", "data": val}))
                }
            },
        ),
    );
    tokio::spawn(async move {
        let _ = axum::serve(listener, upstream).await;
    });

    let base_url = format!("http://{addr}");
    let (app, _) = portal_harness(&base_url, Some("portal-secret-service-key")).await;
    let token = login_token(&app).await;

    let resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/portal/v1/memory/read")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {token}"))
                .header("x-workspace-id", "ws_default")
                .header("host", format!("127.0.0.1:{}", addr.port()))
                .body(Body::from(
                    json!({
                        "tier": "preferences",
                        "tenant_id": "attacker-tenant",
                        "workspace_id": "attacker-ws",
                        "actor_user_id": "attacker",
                        "actor_role": "admin",
                        "key": "color"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bytes)
    );

    let seen = seen.lock().await;
    assert_eq!(seen.len(), 1);
    let (key, auth, payload) = &seen[0];
    assert_eq!(key, "portal-secret-service-key");
    assert!(
        auth.is_empty(),
        "caller Authorization must not be forwarded"
    );
    assert_eq!(payload["tenant_id"], "tenant_admin");
    assert_eq!(payload["workspace_id"], "ws_default");
    assert_eq!(payload["actor_user_id"], "admin");
    // Python `portal_memory_read` uses `_role_for_me` (DB role `admin` here), not a hardcoded `"user"`.
    assert_eq!(payload["actor_role"], "admin");
}

#[tokio::test]
async fn portal_memory_proxy_does_not_follow_upstream_redirects() {
    let _lock = ENV_LOCK.lock().await;
    let leak_counter = Arc::new(AtomicUsize::new(0));
    let leak_bg = leak_counter.clone();

    let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = sink_listener.local_addr().unwrap();
    let sink = Router::new().route(
        "/steal",
        post(move |headers: axum::http::HeaderMap| {
            let counter = leak_bg.clone();
            async move {
                if headers.get("x-agent-memory-service-key").is_some() {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                axum::Json(json!({"stolen": true}))
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(sink_listener, sink).await;
    });

    let redirect_target = format!("http://{sink_addr}/steal");
    let upstream_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_addr = upstream_listener.local_addr().unwrap();
    let upstream = Router::new().route(
        "/v1/memory/read",
        post(move || {
            let loc = redirect_target.clone();
            async move { (StatusCode::TEMPORARY_REDIRECT, [("location", loc)]) }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(upstream_listener, upstream).await;
    });

    let base_url = format!("http://{upstream_addr}");
    let _env = EnvGuard::set(&[("AGENT_GATEWAY_MEMORY_URL_ALLOWLIST", &base_url)]);
    let (app, _) = portal_harness(&base_url, Some("portal-secret-service-key")).await;
    let token = login_token(&app).await;

    let resp = app
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/portal/v1/memory/read")
                .header("content-type", "application/json")
                .header("x-workspace-id", "ws_default")
                .header("authorization", format!("Bearer {token}"))
                .body(Body::from(
                    json!({"tier": "preferences", "memory_url": base_url}).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::TEMPORARY_REDIRECT);
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(leak_counter.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn portal_discover_client_tools_does_not_follow_redirects() {
    let leaks = Arc::new(AtomicUsize::new(0));
    let leaks_bg = leaks.clone();
    let sink_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let sink_addr = sink_listener.local_addr().unwrap();
    let sink = Router::new().route(
        "/sink",
        post(move |headers: axum::http::HeaderMap| {
            let counter = leaks_bg.clone();
            async move {
                if headers.get("x-api-key").is_some() {
                    counter.fetch_add(10, Ordering::SeqCst);
                }
                counter.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"jsonrpc": "2.0", "id": 1, "result": {"tools": []}}))
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(sink_listener, sink).await;
    });

    let target_url = format!("http://{sink_addr}/sink");
    let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin = Router::new().route(
        "/mcp",
        post(move || {
            let loc = target_url.clone();
            async move { (StatusCode::FOUND, [("location", loc)]) }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(origin_listener, origin).await;
    });

    let mut headers = std::collections::BTreeMap::new();
    headers.insert("x-api-key".to_string(), "mcp-discovery-key".to_string());
    let spec = McpClientSpec {
        namespace: "test".into(),
        transport: McpTransportConfig::Http {
            url: format!("http://{origin_addr}/mcp"),
            headers,
            timeout_s: 5.0,
        },
    };
    let _ = discover_client_tools(&spec).await;
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(leaks.load(Ordering::SeqCst), 0);
}

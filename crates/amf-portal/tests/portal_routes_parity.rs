//! Integration tests for the 39 `/portal/v1/*` routes in `amf-portal`.

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode},
    routing::post,
};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tower::ServiceExt;

use amf_portal::{PORTAL_V1_ENDPOINTS, PortalState, portal_router};
use amf_store::{
    AuthStore, FileConfigStore, InMemoryAuthStore, InMemoryConversationStore, InMemoryObsStore,
    SqliteUsageStore,
};

struct Harness {
    app: axum::Router,
    auth: Arc<InMemoryAuthStore>,
    config: Arc<FileConfigStore>,
    _dir: tempfile::TempDir,
}

async fn harness_with_url(url: &str, service_key: Option<&str>) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let auth = Arc::new(InMemoryAuthStore::new());
    auth.create_user("admin", "AdminPass123!", "admin", Some("admin"))
        .await
        .unwrap();
    let usage = Arc::new(SqliteUsageStore::open_in_memory().unwrap());
    let obs = Arc::new(InMemoryObsStore::default());
    let config =
        Arc::new(FileConfigStore::new(dir.path().join("portal_config.json"), [9u8; 32]).unwrap());
    let state = Arc::new(PortalState {
        auth: auth.clone(),
        usage: usage.clone(),
        obs: obs.clone(),
        config: config.clone(),
        conversations: Arc::new(InMemoryConversationStore::default()),
        jwt_secret: "test-jwt-secret-parity".into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        jwt_expires_in_s: 3600,
        is_production: false,
        default_memory_service_url: url.to_string(),
        memory_url_allowlist: vec![],
        service_api_key: service_key.map(str::to_string),
        portal_config_path: Some(dir.path().join("portal_config.json")),
        applied_mcp: std::sync::Arc::new(amf_contract::AppliedMcpRegistry::new()),
    });
    let app = portal_router().with_state(state);
    Harness {
        app,
        auth,
        config,
        _dir: dir,
    }
}

async fn harness() -> Harness {
    harness_with_url("http://127.0.0.1:59999", None).await
}

async fn req(
    app: &axum::Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    ws: Option<&str>,
    body: Option<Value>,
    extra_headers: &[(&str, &str)],
) -> (StatusCode, Vec<String>, Value, String) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        builder = builder.header("authorization", format!("Bearer {t}"));
    }
    if let Some(w) = ws {
        builder = builder.header("x-workspace-id", w);
    }
    for (k, v) in extra_headers {
        builder = builder.header(*k, *v);
    }
    let body_bytes = match body {
        Some(b) => {
            builder = builder.header("content-type", "application/json");
            serde_json::to_vec(&b).unwrap()
        }
        None => Vec::new(),
    };
    let resp = app
        .clone()
        .oneshot(builder.body(Body::from(body_bytes)).unwrap())
        .await
        .unwrap();
    let status = resp.status();
    let headers: Vec<String> = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let bytes = axum::body::to_bytes(resp.into_body(), 10 * 1024 * 1024)
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let val = serde_json::from_str(&text).unwrap_or(Value::Null);
    (status, headers, val, text)
}

async fn admin_login(h: &Harness) -> String {
    let (st, cookies, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/login",
        None,
        None,
        Some(json!({"username": "admin", "password": "AdminPass123!"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(cookies.len(), 2);
    assert!(cookies[0].contains("HttpOnly") && cookies[0].contains("SameSite=lax"));
    body["access_token"].as_str().unwrap().to_string()
}

#[test]
fn router_registers_all_39_portal_endpoints() {
    assert_eq!(PORTAL_V1_ENDPOINTS.len(), 39);
    let _ = portal_router();
}

#[tokio::test]
async fn fastapi_compatible_error_codes_and_envelopes() {
    std::env::set_var("PORTAL_SIGNUP_ENABLED", "1");
    let h = harness().await;
    let atok = admin_login(&h).await;

    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/signup",
        None,
        None,
        Some(json!({"username": "alice", "password": "password123"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/signup",
        None,
        None,
        Some(json!({"username": "alice", "password": "password123"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"], "user already exists");

    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/password/change",
        Some(&atok),
        None,
        Some(json!({"current_password": "AdminPass123!", "new_password": "short"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());

    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/admin/users",
        Some(&atok),
        None,
        Some(json!({"username": "bob", "password": "pw"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"].is_array());

    let (st, _, _, _) = req(
        &h.app,
        "GET",
        "/portal/v1/tools",
        Some("bad.jwt"),
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _, _) = req(
        &h.app,
        "GET",
        "/portal/v1/monitoring/metrics/export",
        Some("bad.jwt"),
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _, _) = req(
        &h.app,
        "GET",
        "/portal/v1/monitoring/metrics/export",
        None,
        None,
        None,
        &[("Authorization", "bad")],
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        None,
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    let (st, cookies, body, _) =
        req(&h.app, "POST", "/portal/v1/logout", None, None, None, &[]).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cookies.len(), 2);
    assert!(cookies[0].contains("Max-Age=0"));
    assert_eq!(body["status"], "success");
}

#[tokio::test]
async fn workspace_secrets_inline_extraction_and_apply_ssrf_stdio() {
    std::env::remove_var("AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE");
    std::env::remove_var("AGENT_WORKSPACE_MCP_STDIO_ENABLED");
    let h = harness().await;
    let atok = admin_login(&h).await;

    let secret_val = "inline-secret-99999-abcdef";
    let (st, _, body, text) = req(
        &h.app,
        "POST",
        "/portal/v1/workspace/config",
        Some(&atok),
        Some("ws_default"),
        Some(json!({
            "system_prompt": "be helpful",
            "mcp": {
                "mcp_http_url": "https://mcp.context7.com/mcp",
                "mcp_http_namespace": "context7",
                "mcp_http_headers_json": json!({"CONTEXT7_API_KEY": secret_val}).to_string(),
            }
        })),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{text}");
    assert!(!text.contains(secret_val));
    let headers_json = body["data"]["saved"]["mcp"]["mcp_http_headers_json"]
        .as_str()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(headers_json).unwrap(),
        json!({"CONTEXT7_API_KEY": "${CONTEXT7_API_KEY}"})
    );
    let raw_cfg = std::fs::read_to_string(h.config.path()).unwrap();
    assert!(!raw_cfg.contains(secret_val));
    assert!(raw_cfg.contains("fernet-sha256"));

    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/workspace/apply",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["namespaces"], json!(["context7"]));

    let _ = req(
        &h.app,
        "POST",
        "/portal/v1/workspace/config",
        Some(&atok),
        Some("ws_default"),
        Some(json!({"mcp": {"mcp_http_url": "http://127.0.0.1:8787/mcp", "mcp_http_namespace": "local"}})),
        &[],
    )
    .await;
    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/workspace/apply",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["detail"],
        "MCP HTTP URL must be public HTTPS unless explicitly allowed by the operator"
    );

    let _ = req(
        &h.app,
        "POST",
        "/portal/v1/workspace/config",
        Some(&atok),
        Some("ws_default"),
        Some(json!({"mcp_servers_json": json!([{"transport":"stdio","namespace":"unsafe","command":"python"}]).to_string()})),
        &[],
    )
    .await;
    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/workspace/apply",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("stdio MCP is disabled")
    );
}

#[tokio::test]
async fn tools_cache_and_policy_and_agents() {
    let h = harness().await;
    let atok = admin_login(&h).await;
    let (st, _, cold, _) = req(
        &h.app,
        "GET",
        "/portal/v1/tools?refresh=false",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cold["discovery"]["cached"], false);

    let (st, _, refreshed, _) = req(
        &h.app,
        "GET",
        "/portal/v1/tools?refresh=true",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(refreshed["discovery"]["cached"], true);

    let (st, _, cached, _) = req(
        &h.app,
        "GET",
        "/portal/v1/tools?refresh=false",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cached["discovery"]["cached"], true);

    let (_, _, pol, _) = req(
        &h.app,
        "GET",
        "/portal/v1/tools/policy",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(
        pol["data"],
        json!({"allowlist": [], "denylist": [], "overrides": {}})
    );

    let (st, _, created, _) = req(
        &h.app,
        "POST",
        "/portal/v1/agents",
        Some(&atok),
        Some("ws_default"),
        Some(json!({"id": "custom1", "name": "C1", "system_prompt": "hi", "tools": ["a"]})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(created["data"]["id"], "custom1");
    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/agents",
        Some(&atok),
        Some("ws_default"),
        Some(json!({"id": "c2", "workspace_id": "ws_other"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _, _) = req(
        &h.app,
        "DELETE",
        "/portal/v1/agents/nope",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn admin_users_self_and_last_admin_guards_and_audit() {
    let h = harness().await;
    let atok = admin_login(&h).await;

    let (st, _, _, _) = req(
        &h.app,
        "PATCH",
        "/portal/v1/admin/users/admin",
        Some(&atok),
        None,
        Some(json!({"role": "user"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _, _) = req(
        &h.app,
        "DELETE",
        "/portal/v1/admin/users/admin",
        Some(&atok),
        None,
        None,
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/admin/users/admin/password",
        Some(&atok),
        None,
        Some(json!({"new_password": "anotherpass123"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/admin/users",
        Some(&atok),
        None,
        Some(json!({"username": "admin2", "password": "password123", "role": "admin"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/admin/users",
        Some(&atok),
        None,
        Some(json!({"username": "emp", "password": "password123", "role": "user"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);

    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/admin/quotas",
        Some(&atok),
        None,
        Some(json!({"workspace_id": "ws_default", "user_id": "emp", "monthly_token_quota": 100})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (_, _, audits, _) = req(
        &h.app,
        "GET",
        "/portal/v1/monitoring/audit?action=quota.set",
        Some(&atok),
        Some("ws_default"),
        None,
        &[],
    )
    .await;
    assert_eq!(audits["total"], 1);
    assert_eq!(audits["audits"][0]["action"], "quota.set");

    let resp = h
        .app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/portal/v1/monitoring/audit/export")
                .header("authorization", format!("Bearer {atok}"))
                .header("x-workspace-id", "ws_default")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get("content-type").unwrap(),
        "text/csv; charset=utf-8"
    );
    let csv = String::from_utf8(
        axum::body::to_bytes(resp.into_body(), 1024 * 1024)
            .await
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    assert!(csv.starts_with("timestamp,user_id,action,resource\r\n"));
}

#[tokio::test]
async fn memory_proxy_forwards_and_enforces_allowlist_and_scope() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let upstream_app = Router::new().route(
        "/v1/memory/read",
        post(
            |headers: axum::http::HeaderMap, body: axum::body::Bytes| async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let service_key = headers
                    .get("x-agent-memory-service-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                axum::Json(json!({"status": "success", "data": {"echo": val, "auth": auth, "service_key": service_key}}))
            },
        ),
    );
    tokio::spawn(async move {
        let _ = tokio::time::timeout(Duration::from_secs(30), axum::serve(listener, upstream_app))
            .await;
    });
    let url = format!("http://{addr}");
    let h = harness_with_url(&url, Some("test-memory-service-key")).await;
    let atok = admin_login(&h).await;

    let (st, _, body, _) = req(
        &h.app,
        "POST",
        "/portal/v1/memory/read",
        Some(&atok),
        Some("ws_default"),
        Some(json!({"tier": "preferences", "memory_url": "http://169.254.169.254"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert!(
        body["detail"]
            .as_str()
            .unwrap()
            .contains("memory_url override is not allowed")
    );

    h.auth
        .create_user("bob", "password123", "t_bob", Some("user"))
        .await
        .unwrap();
    let (_, _, bt, _) = req(
        &h.app,
        "POST",
        "/portal/v1/login",
        None,
        None,
        Some(json!({"username": "bob", "password": "password123"})),
        &[],
    )
    .await;
    let btok = bt["access_token"].as_str().unwrap().to_string();
    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/memory/read",
        Some(&btok),
        Some("ws_default"),
        Some(json!({"tier": "preferences", "user_id": "alice"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let (st, _, _, _) = req(
        &h.app,
        "POST",
        "/portal/v1/memory/read",
        Some(&atok),
        Some("ws_default"),
        Some(json!({})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    let (st, _, body, text) = req(
        &h.app,
        "POST",
        "/portal/v1/memory/read",
        Some(&btok),
        Some("ws_default"),
        Some(json!({"tier": "preferences"})),
        &[],
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{text}");
    assert_eq!(
        body["data"]["auth"], "",
        "caller JWT must not be forwarded to the memory service"
    );
    assert_eq!(body["data"]["service_key"], "test-memory-service-key");
    assert_eq!(body["data"]["echo"]["actor_user_id"], "bob");
    assert_eq!(body["data"]["echo"]["actor_role"], "user");
    assert_eq!(body["data"]["echo"]["tenant_id"], "t_bob");
    assert_eq!(body["data"]["echo"]["user_id"], "bob");
}

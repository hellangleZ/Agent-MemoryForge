use amf_api::{build_router, ApiConfig, AppState};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use serde_json::{json, Value};
use std::sync::Arc;

async fn spawn_full_app() -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let file_root = root.join("memory");
    std::fs::create_dir_all(&file_root).unwrap();
    std::env::set_var("PORTAL_AUTH_DB", root.join("portal_auth.db"));
    std::env::set_var("USAGE_DB", root.join("usage.db"));
    std::env::set_var("PORTAL_CONFIG_PATH", root.join("portal_config.json"));
    std::env::set_var("AUTH_JWT_SECRET", "scaffold-test-jwt-secret-0123456789");
    std::env::set_var("PORTAL_SIGNUP_ENABLED", "1");

    let backend = LocalFileBackend::new(LocalConfig {
        file_root,
        rebuild_enabled: true,
        neo4j_url: None,
    })
    .unwrap();
    let mut cfg = ApiConfig::from_env();
    cfg.auth_mode = amf_api::AuthMode::Unified;
    cfg.jwt.secret = "scaffold-test-jwt-secret-0123456789".into();
    cfg.jwt.audience = "portal".into();
    cfg.service_api_key = Some("scaffold-service-key".into());
    cfg.allow_unauth_local_dev = false;
    cfg.is_production = false;
    cfg.portal_config_path = Some(root.join("portal_config.json"));

    let state = AppState::new(MemoryBackendHandle::Local(Arc::new(backend)), cfg);
    let stores = state.init_runtime_stores().await;
    let _ = stores
        .auth
        .create_user("admin", "adminpass123", "admin", Some("admin"))
        .await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = build_router(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), dir)
}

#[tokio::test]
async fn merged_scaffold_routes_do_not_conflict_and_preserve_pr2_auth() {
    let (base, _dir) = spawn_full_app().await;
    let c = reqwest::Client::new();

    // /metrics and /health remain public (matching Python Gateway/Memory Service).
    let m = c.get(format!("{base}/metrics")).send().await.unwrap();
    assert_eq!(m.status(), 200);
    let h = c.get(format!("{base}/health")).send().await.unwrap();
    assert_eq!(h.status(), 200);
    let hz = c.get(format!("{base}/healthz")).send().await.unwrap();
    assert_eq!(hz.status(), 200);
    assert_eq!(
        hz.headers()
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );

    // Public portal login -> token pair + cookie.
    let login = c
        .post(format!("{base}/portal/v1/login"))
        .json(&json!({"username": "admin", "password": "adminpass123"}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), 200);
    let body: Value = login.json().await.unwrap();
    let access = body["access_token"].as_str().unwrap().to_string();
    let refresh1 = body["refresh_token"].as_str().unwrap().to_string();

    // Authenticated portal /me works via cookie or Bearer.
    let me_resp = c
        .get(format!("{base}/portal/v1/me"))
        .header("authorization", format!("Bearer {access}"))
        .send()
        .await
        .unwrap();
    assert_eq!(me_resp.status(), 200);
    let me_body: Value = me_resp.json().await.unwrap();
    assert_eq!(me_body["id"], "admin");
    assert_eq!(me_body["role"], "admin");

    // Refresh rotation rejects reuse of the old token (family revocation).
    let r1 = c
        .post(format!("{base}/portal/v1/token/refresh"))
        .json(&json!({"refresh_token": refresh1}))
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), 200);
    let reuse = c
        .post(format!("{base}/portal/v1/token/refresh"))
        .json(&json!({"refresh_token": refresh1}))
        .send()
        .await
        .unwrap();
    assert_eq!(reuse.status(), 401);

    // B2 chat endpoints are mounted and enforce JWT auth / x-workspace-id.
    let unauth_chat = c
        .post(format!("{base}/v1/chat"))
        .json(&json!({"user_id": "admin", "messages": []}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_chat.status(), 401);
    let agents = c
        .get(format!("{base}/v1/agents"))
        .header("authorization", format!("Bearer {access}"))
        .send()
        .await
        .unwrap();
    assert_eq!(agents.status(), 200);
    let agents_body: Value = agents.json().await.unwrap();
    assert!(agents_body["agents"]["pm-minimal"].is_string());

    // Full-chain returns Python-parity 403 when FULL_CHAIN_CONTROL_ENABLED != 1.
    let fc = c
        .get(format!("{base}/v1/full-chain/status"))
        .header("authorization", format!("Bearer {access}"))
        .header("x-workspace-id", "ws_default")
        .send()
        .await
        .unwrap();
    assert!(fc.status() == 403 || fc.status() == 503);

    // Portal shell at /portal-shell (non-colliding).
    let shell = c.get(format!("{base}/portal-shell")).send().await.unwrap();
    assert_eq!(shell.status(), 200);
}

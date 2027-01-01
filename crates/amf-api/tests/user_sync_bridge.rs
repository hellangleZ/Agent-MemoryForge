//! End-to-end integration tests for BY_RAG user sync bridge, local offboarding
//! enforcement (JWT + refresh), and admin bulk sync endpoints.

use amf_api::{build_router, ApiConfig, AppState};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use amf_store::AuthStore;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as TokioMutex;

static ENV_LOCK: TokioMutex<()> = TokioMutex::const_new(());

#[derive(Clone, Default)]
struct MockSyncState {
    requests: Arc<Mutex<Vec<(Value, String)>>>,
    mode: Arc<Mutex<String>>,
}

async fn mock_sync_handler(
    State(st): State<MockSyncState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let key = headers
        .get("x-byrag-tenant-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    st.requests.lock().unwrap().push((body.clone(), key));
    let mode = st.mode.lock().unwrap().clone();
    match mode.as_str() {
        "fail500" => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "boom"})),
        ),
        "unauth" => (StatusCode::UNAUTHORIZED, Json(json!({"detail": "bad key"}))),
        "slow" => {
            tokio::time::sleep(Duration::from_millis(2500)).await;
            (
                StatusCode::OK,
                Json(json!({"internal_tenant_id": "proj_slow"})),
            )
        }
        _ => {
            let active_count = body["users"]
                .as_array()
                .map(|a| a.iter().filter(|u| u["is_active"] == json!(true)).count())
                .unwrap_or(0);
            let users_len = body["users"].as_array().map(|a| a.len()).unwrap_or(0);
            (
                StatusCode::OK,
                Json(json!({
                    "internal_tenant_id": "proj_test_internal",
                    "created": 0,
                    "updated": users_len,
                    "activated": active_count,
                    "deactivated": users_len - active_count
                })),
            )
        }
    }
}

async fn spawn_mock_byrag() -> (String, MockSyncState) {
    let st = MockSyncState::default();
    let app = Router::new()
        .route(
            "/api/tenant/sync/users",
            axum::routing::post(mock_sync_handler),
        )
        .with_state(st.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), st)
}

fn base_api_config(service_key: &str) -> ApiConfig {
    ApiConfig {
        auth_mode: amf_api::AuthMode::Unified,
        jwt: amf_api::JwtConfig {
            secret: "test-jwt-secret-0123456789abcdef-xyz".into(),
            algorithm: "HS256".into(),
            audience: "portal".into(),
        },
        service_api_key: Some(service_key.into()),
        allow_unauth_local_dev: false,
        allow_privileged_service_actor: false,
        is_production: false,
        portal_config_path: None,
        strict_workspace_rbac: false,
        default_memory_service_url: "http://127.0.0.1:8001".into(),
        memory_url_allowlist: vec![],
        request_timeout: Duration::from_secs(5),
        max_body_bytes: 4 * 1024 * 1024,
        max_concurrency: 32,
        gateway_parity: amf_api::GatewayParityConfig {
            enable_portal: true,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    }
}

async fn spawn_amf(service_key: &str) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let auth_db = dir.path().join("portal_auth.db");
    let usage_db = dir.path().join("usage.db");
    let cfg_file = dir.path().join("portal_config.json");
    std::env::set_var("PORTAL_AUTH_DB", &auth_db);
    std::env::set_var("PORTAL_AUTH_DB_PATH", &auth_db);
    std::env::set_var("USAGE_DB", &usage_db);
    std::env::set_var("PORTAL_CONFIG_PATH", &cfg_file);
    std::env::set_var("AMF_RUNTIME_DIR", dir.path());
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().join("workspaces"),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let cfg = base_api_config(service_key);
    let state = AppState::new(MemoryBackendHandle::Local(backend), cfg);
    let stores = state.runtime_stores();

    let _ = stores
        .auth
        .create_user("admin", "AdminPass123!", "admin", Some("admin"))
        .await;
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), dir)
}

async fn send_post_req(
    client: &reqwest::Client,
    url: &str,
    body: Value,
    bearer: Option<&str>,
    svc_key: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = client.post(url).json(&body);
    if let Some(b) = bearer {
        req = req.bearer_auth(b).header("x-workspace-id", "ws_default");
    }
    if let Some(k) = svc_key {
        req = req.header("x-agent-memory-service-key", k);
    }
    let resp = req.send().await.unwrap();
    let st = resp.status();
    let bytes = resp.bytes().await.unwrap_or_default();
    let v = serde_json::from_slice(&bytes)
        .unwrap_or(json!({"raw": String::from_utf8_lossy(&bytes).to_string()}));
    (st, v)
}

async fn get_req(
    client: &reqwest::Client,
    url: &str,
    bearer: Option<&str>,
    svc_key: Option<&str>,
) -> (StatusCode, Value) {
    let mut req = client.get(url);
    if let Some(b) = bearer {
        req = req.bearer_auth(b).header("x-workspace-id", "ws_default");
    }
    if let Some(k) = svc_key {
        req = req.header("x-agent-memory-service-key", k);
    }
    let resp = req.send().await.unwrap();
    let st = resp.status();
    let bytes = resp.bytes().await.unwrap_or_default();
    let v = serde_json::from_slice(&bytes).unwrap_or(json!({}));
    (st, v)
}

async fn setup_admin(
    client: &reqwest::Client,
    url: &str,
    _svc_key: &str,
    admin_name: &str,
) -> (String, String) {
    // Bootstrap platform admin via service-key create_admin_user or admin store path:
    // create_admin_user requires an admin caller — use SqliteAuthStore bootstrap via env
    // easier: create platform admin directly via store in runtime_stores? We can create with `AMF_BOOTSTRAP_ADMIN_USERNAME`!
    let _ = admin_name;
    // Use bootstrap admin created from env in spawn? Here env AMF_BOOTSTRAP_ADMIN_USERNAME defaults to admin/AdminPass123!.
    let (st, body) = send_post_req(
        client,
        &format!("{url}/portal/v1/login"),
        json!({"username": admin_name, "password": "AdminPass123!"}),
        None,
        None,
    )
    .await;
    if st == StatusCode::OK {
        let tok = body["access_token"].as_str().unwrap().to_string();
        let rt = body["refresh_token"].as_str().unwrap().to_string();
        return (tok, rt);
    }
    // Fallback: bootstrap via env explicitly
    panic!("admin login failed: {st} {body}");
}

fn clear_bridge_env() {
    std::env::remove_var("AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED");
    std::env::remove_var("AGENT_MEMORY_BYRAG_RAG_URL");
    std::env::remove_var("AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY");
    std::env::remove_var("AGENT_MEMORY_BYRAG_USER_SYNC_TIMEOUT_MS");
}

#[tokio::test]
async fn user_sync_and_disable_end_to_end_with_local_offboarding() {
    let _lock = ENV_LOCK.lock().await;
    clear_bridge_env();
    std::env::set_var("AMF_BOOTSTRAP_ADMIN_USERNAME", "admin");
    std::env::set_var("AMF_BOOTSTRAP_ADMIN_PASSWORD", "AdminPass123!");
    std::env::set_var("AMF_BOOTSTRAP_ADMIN_TENANT", "admin");

    let key = "svc-test-key-sync";
    let (url, _dir) = spawn_amf(key).await;
    let client = reqwest::Client::new();

    let (admin_tok, admin_rt) = setup_admin(&client, &url, key, "admin").await;

    // Create two users in tenant t_sync_1 and one in t_other via admin API
    let run_tag = chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or(0)
        .unsigned_abs()
        % 1_000_000_000;
    let u_alice = format!("u_alice_{run_tag}");
    let u_bob = format!("u_bob_{run_tag}");
    let u_other = format!("u_other_{run_tag}");
    let ta_admin = format!("ta_sync1_{run_tag}");
    for (u, t) in [
        (&u_alice, "t_sync_1"),
        (&u_bob, "t_sync_1"),
        (&u_other, "t_other"),
    ] {
        let (st, body) = send_post_req(
            &client,
            &format!("{url}/portal/v1/admin/users"),
            json!({"username": u, "password": "UserPass12345!", "role": "user", "tenant_id": t}),
            Some(&admin_tok),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "create user {u}: {body}");
    }

    // Login alice -> obtain access + refresh token
    let (_, alice_login) = send_post_req(
        &client,
        &format!("{url}/portal/v1/login"),
        json!({"username": u_alice, "password": "UserPass12345!"}),
        None,
        None,
    )
    .await;
    let alice_jwt = alice_login["access_token"].as_str().unwrap().to_string();
    let alice_rt = alice_login["refresh_token"].as_str().unwrap().to_string();

    // Sanity: alice JWT works on /v1/memory/search and /portal/v1/me before disable
    let (st_s, _) = send_post_req(
        &client,
        &format!("{url}/v1/memory/search"),
        json!({"tier": "semantic", "query": "hello"}),
        Some(&alice_jwt),
        None,
    )
    .await;
    assert_eq!(st_s, StatusCode::OK);
    let (st_me, _) = get_req(
        &client,
        &format!("{url}/portal/v1/me"),
        Some(&alice_jwt),
        None,
    )
    .await;
    assert_eq!(st_me, StatusCode::OK);

    // Test 1: default bridge OFF -> zero calls to BY_RAG mock
    let (mock_url, mock) = spawn_mock_byrag().await;
    std::env::set_var("AGENT_MEMORY_BYRAG_RAG_URL", &mock_url);
    std::env::set_var(
        "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY",
        "proj-secret-key-123",
    );
    // USER_SYNC_ENABLED left unset -> disabled
    let (st_dis_off, body_off) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": u_alice, "tenant_id": "t_sync_1"}),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_dis_off, StatusCode::OK, "{body_off}");
    assert_eq!(body_off["byrag_sync"]["attempted"], json!(false));
    assert_eq!(
        mock.requests.lock().unwrap().len(),
        0,
        "bridge disabled must make 0 HTTP calls"
    );

    // Disabled user's existing access JWT must be rejected on /v1/memory/search AND /portal/v1/me!
    let (st_s_after, _) = send_post_req(
        &client,
        &format!("{url}/v1/memory/search"),
        json!({"tier": "semantic", "query": "hello"}),
        Some(&alice_jwt),
        None,
    )
    .await;
    assert!(
        st_s_after == StatusCode::UNAUTHORIZED || st_s_after == StatusCode::FORBIDDEN,
        "disabled JWT on /v1/memory/search got {st_s_after}"
    );
    let (st_me_after, _) = get_req(
        &client,
        &format!("{url}/portal/v1/me"),
        Some(&alice_jwt),
        None,
    )
    .await;
    assert!(
        st_me_after == StatusCode::UNAUTHORIZED || st_me_after == StatusCode::FORBIDDEN,
        "disabled JWT on /me got {st_me_after}"
    );

    // Refresh token must be rejected!
    let (st_ref, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/token/refresh"),
        json!({"refresh_token": alice_rt}),
        None,
        None,
    )
    .await;
    assert_eq!(
        st_ref,
        StatusCode::UNAUTHORIZED,
        "disabled user refresh must 401"
    );

    // Test 2: enable bridge + enable user -> BY_RAG receives is_active: true
    std::env::set_var("AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED", "true");
    let (st_en, body_en) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/enable"),
        json!({"username": u_alice, "tenant_id": "t_sync_1"}),
        None,
        Some(key), // service-key auth also works
    )
    .await;
    assert_eq!(st_en, StatusCode::OK, "{body_en}");
    assert_eq!(body_en["byrag_sync"]["ok"], json!(true), "{body_en}");
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].1, "proj-secret-key-123");
        assert_eq!(reqs[0].0["external_tenant_id"], "t_sync_1");
        assert_eq!(reqs[0].0["users"][0]["external_user_id"], u_alice);
        assert_eq!(reqs[0].0["users"][0]["is_active"], json!(true));
    }

    // Test 3: disable with bridge ON (non-strict) + BY_RAG 500 -> local succeeds, byrag_sync.ok == false
    *mock.mode.lock().unwrap() = "fail500".to_string();
    let (st_dis_fail, body_df) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": u_alice, "tenant_id": "t_sync_1"}),
        None,
        Some(key),
    )
    .await;
    assert_eq!(st_dis_fail, StatusCode::OK, "{body_df}");
    assert_eq!(body_df["byrag_sync"]["attempted"], json!(true));
    assert_eq!(
        body_df["byrag_sync"]["ok"],
        json!(false),
        "must not fake ok:true when BY_RAG 500"
    );
    let raw_err = body_df.to_string();
    assert!(
        !raw_err.contains("proj-secret-key-123"),
        "error response must never leak projection key"
    );

    // Test 4: strict_byrag_sync=true with BY_RAG 500 -> non-2xx and local user NOT disabled
    *mock.mode.lock().unwrap() = "fail500".to_string();
    let (st_strict, body_strict) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": u_bob, "tenant_id": "t_sync_1", "strict_byrag_sync": true}),
        None,
        Some(key),
    )
    .await;
    assert_eq!(st_strict, StatusCode::BAD_GATEWAY, "{body_strict}");
    // Bob should STILL be active (log in / use JWT)
    let (st_bob_login, bob_login) = send_post_req(
        &client,
        &format!("{url}/portal/v1/login"),
        json!({"username": u_bob, "password": "UserPass12345!"}),
        None,
        None,
    )
    .await;
    assert_eq!(
        st_bob_login,
        StatusCode::OK,
        "strict sync failure must not disable user locally: {bob_login}"
    );

    // Test 5: Non-admin JWT cannot disable someone else (403); cross-tenant admin cannot disable outside own tenant
    let (_, bob_login2) = send_post_req(
        &client,
        &format!("{url}/portal/v1/login"),
        json!({"username": u_bob, "password": "UserPass12345!"}),
        None,
        None,
    )
    .await;
    let bob_tok = bob_login2["access_token"].as_str().unwrap();
    let (st_nonadmin, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": u_alice, "tenant_id": "t_sync_1"}),
        Some(bob_tok),
        None,
    )
    .await;
    assert_eq!(st_nonadmin, StatusCode::FORBIDDEN);

    // Tenant-scoped admin in t_sync_1 trying to disable user in t_other -> 403
    std::env::set_var("PLATFORM_ADMIN_TENANTS", "non_matching_platform_tenant_xyz");
    let (st_create_ta, body_ta) = send_post_req(&client,
        &format!("{url}/portal/v1/admin/users"),
        json!({"username": ta_admin, "password": "UserPass12345!", "role": "admin", "tenant_id": "t_sync_1"}),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_create_ta, StatusCode::OK, "{body_ta}");
    let (_, ta_login) = send_post_req(
        &client,
        &format!("{url}/portal/v1/login"),
        json!({"username": ta_admin, "password": "UserPass12345!"}),
        None,
        None,
    )
    .await;
    let ta_tok = ta_login["access_token"].as_str().unwrap().to_string();
    let (st_cross, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": u_other, "tenant_id": "t_other"}),
        Some(&ta_tok),
        None,
    )
    .await;
    assert_eq!(
        st_cross,
        StatusCode::FORBIDDEN,
        "cross-tenant admin disable must be 403"
    );

    // Test 6: Bulk sync — bridge disabled -> 400 with env hints; bridge enabled -> batches all 3 users with flags
    std::env::set_var("AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED", "false");
    let (st_b_off, body_b_off) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/byrag/sync-users"),
        json!({"tenant_id": "t_sync_1"}),
        None,
        Some(key),
    )
    .await;
    assert_eq!(st_b_off, StatusCode::BAD_REQUEST, "{body_b_off}");
    assert!(body_b_off["detail"]
        .as_str()
        .unwrap()
        .contains("AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED"));

    std::env::set_var("AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED", "true");
    *mock.mode.lock().unwrap() = "ok".to_string();
    mock.requests.lock().unwrap().clear();

    // Ensure t_sync_1 has 3 users: u_alice (disabled earlier), u_bob (active), ta_sync1 (active)
    let (st_bulk, body_bulk) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/byrag/sync-users"),
        json!({"tenant_id": "t_sync_1"}),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_bulk, StatusCode::OK, "{body_bulk}");
    assert_eq!(body_bulk["ok"], json!(true), "{body_bulk}");
    assert_eq!(body_bulk["users_total"], json!(3), "{body_bulk}");
    assert_eq!(body_bulk["batches"], json!(1));
    assert_eq!(body_bulk["synced_batches"], json!(1));
    assert_eq!(
        body_bulk["byrag"]["internal_tenant_id"],
        "proj_test_internal"
    );
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        let users = reqs[0].0["users"].as_array().unwrap();
        assert_eq!(users.len(), 3);
        for u in users {
            let uname = u["external_user_id"].as_str().unwrap();
            if uname == u_alice {
                assert_eq!(u["is_active"], json!(false));
            } else {
                assert_eq!(u["is_active"], json!(true));
            }
        }
    }

    // Idempotent second run succeeds
    let (st_bulk2, body_bulk2) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/byrag/sync-users"),
        json!({"tenant_id": "t_sync_1"}),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_bulk2, StatusCode::OK);
    assert_eq!(body_bulk2["ok"], json!(true));

    // Bulk sync with BY_RAG 500 -> 200 with ok:false and non-sensitive errors
    *mock.mode.lock().unwrap() = "fail500".to_string();
    let (st_b500, body_b500) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/byrag/sync-users"),
        json!({"tenant_id": "t_sync_1"}),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_b500, StatusCode::OK);
    assert_eq!(body_b500["ok"], json!(false));
    assert!(!body_b500["errors"].as_array().unwrap().is_empty());
    assert!(!body_b500.to_string().contains("proj-secret-key-123"));

    // Verify admin's own tokens still work (not disabled)
    let (st_adm_me, _) = get_req(
        &client,
        &format!("{url}/portal/v1/me"),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_adm_me, StatusCode::OK);
    let _ = admin_rt;
    clear_bridge_env();
}

#[tokio::test]
async fn strict_sync_timeout_rollback_and_portal_status_table_idempotent() {
    let _lock = ENV_LOCK.lock().await;
    clear_bridge_env();
    let (mock_url, mock) = spawn_mock_byrag().await;
    *mock.mode.lock().unwrap() = "slow".to_string();

    std::env::set_var("AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED", "true");
    std::env::set_var("AGENT_MEMORY_BYRAG_RAG_URL", &mock_url);
    std::env::set_var(
        "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY",
        "proj-secret-key-456",
    );
    std::env::set_var("AGENT_MEMORY_BYRAG_USER_SYNC_TIMEOUT_MS", "400");

    let key = "svc-timeout-key";
    let (url, dir) = spawn_amf(key).await;
    let client = reqwest::Client::new();
    let (admin_tok, _) = setup_admin(&client, &url, key, "admin").await;

    // Create a user to test strict timeout rollback
    let run_tag = chrono::Utc::now()
        .timestamp_nanos_opt()
        .unwrap_or(0)
        .unsigned_abs()
        % 1_000_000_000;
    let uname = format!("u_timeout_{run_tag}");
    let (st_c, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users"),
        json!({"username": uname, "password": "UserPass12345!", "role": "user", "tenant_id": "t_timeout"}),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(st_c, StatusCode::OK);

    // Non-strict with timeout -> local disable succeeds (200), byrag_sync.ok == false (timeout detail, no key leak)
    let (st_d, body_d) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": uname, "tenant_id": "t_timeout"}),
        None,
        Some(key),
    )
    .await;
    assert_eq!(st_d, StatusCode::OK, "{body_d}");
    assert_eq!(body_d["byrag_sync"]["attempted"], json!(true));
    assert_eq!(body_d["byrag_sync"]["ok"], json!(false));
    assert!(body_d["byrag_sync"]["detail"]
        .as_str()
        .unwrap()
        .to_lowercase()
        .contains("timeout"));
    assert!(!body_d.to_string().contains("proj-secret-key-456"));

    // Re-enable first, then test strict timeout rollback (user remains active)
    *mock.mode.lock().unwrap() = "ok".to_string();
    let (_, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/enable"),
        json!({"username": uname, "tenant_id": "t_timeout"}),
        None,
        Some(key),
    )
    .await;
    *mock.mode.lock().unwrap() = "slow".to_string();
    let (st_strict, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/admin/users/disable"),
        json!({"username": uname, "tenant_id": "t_timeout", "strict_byrag_sync": true}),
        None,
        Some(key),
    )
    .await;
    assert_eq!(st_strict, StatusCode::BAD_GATEWAY);
    // User can still log in -> NOT disabled
    let (st_login, _) = send_post_req(
        &client,
        &format!("{url}/portal/v1/login"),
        json!({"username": uname, "password": "UserPass12345!"}),
        None,
        None,
    )
    .await;
    assert_eq!(
        st_login,
        StatusCode::OK,
        "strict timeout rollback must leave user active"
    );

    // Idempotency: reopen SqliteAuthStore on the SAME existing DB file -> init_schema runs CREATE TABLE IF NOT EXISTS cleanly
    let db_path = dir.path().join("portal_auth.db");
    for _ in 0..2 {
        let store = amf_store::SqliteAuthStore::open(&db_path)
            .expect("reopen existing DB without schema error");
        assert!(store.is_user_active(&uname).await.unwrap());
    }

    clear_bridge_env();
}

#[tokio::test]
async fn docs_fanout_enabled_flag_with_empty_url_or_key_stays_off() {
    // Verify via ByragDocsConfig::from_lookup that empty URL or key never enables fanout
    use amf_memory_core::byrag_docs::ByragDocsConfig;
    let with_empty_url = ByragDocsConfig::from_lookup(|k| match k {
        "AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED" => Some("true".into()),
        "AGENT_MEMORY_BYRAG_DOCS_URL" => Some("".into()),
        "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY" => Some("k".into()),
        _ => None,
    });
    assert!(
        with_empty_url.is_none(),
        "empty DOCS_URL must keep fanout off"
    );

    let with_empty_key = ByragDocsConfig::from_lookup(|k| match k {
        "AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED" => Some("true".into()),
        "AGENT_MEMORY_BYRAG_DOCS_URL" => Some("http://docs:8000".into()),
        "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY" => Some("   ".into()),
        _ => None,
    });
    assert!(
        with_empty_key.is_none(),
        "blank PROJECTION_KEY must keep fanout off"
    );
}

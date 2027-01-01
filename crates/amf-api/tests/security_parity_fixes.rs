use amf_api::{
    build_router, ApiConfig, AppState, AuthMode, GatewayParityConfig, GatewayUpstream, JwtConfig,
};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use amf_store::{AuditQuery, MetricQuery};
use axum::{
    http::{header::AUTHORIZATION, StatusCode},
    routing::{get as axum_get, post as axum_post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const SECRET: &str = "test-jwt-secret-value-0123456789";
const SERVICE_KEY: &str = "service-key-123";
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, Option<&str>)]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut prev = Vec::new();
        for (k, v) in vars {
            prev.push(((*k).to_string(), std::env::var(k).ok()));
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        Self { _lock: lock, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.prev {
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn token_for(sub: &str, tenant: &str, role_claim: Option<&str>) -> String {
    token_with_ws(sub, tenant, role_claim, None)
}

fn token_with_ws(sub: &str, tenant: &str, role_claim: Option<&str>, ws: Option<&str>) -> String {
    let now = chrono::Utc::now().timestamp();
    let mut claims = json!({
        "sub": sub, "tenant_id": tenant, "aud": "portal",
        "iat": now, "exp": now + 3600, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    if let Some(r) = role_claim {
        claims["role"] = json!(r);
    }
    if let Some(w) = ws {
        claims["workspace_id"] = json!(w);
    }
    jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap()
}

fn base_config() -> ApiConfig {
    ApiConfig {
        auth_mode: AuthMode::Unified,
        jwt: JwtConfig {
            secret: SECRET.into(),
            algorithm: "HS256".into(),
            audience: "portal".into(),
        },
        service_api_key: Some(SERVICE_KEY.into()),
        allow_unauth_local_dev: false,
        allow_privileged_service_actor: false,
        is_production: false,
        portal_config_path: None,
        strict_workspace_rbac: false,
        default_memory_service_url: "http://127.0.0.1:8001".into(),
        memory_url_allowlist: vec![],
        request_timeout: Duration::from_secs(5),
        max_body_bytes: 4 * 1024 * 1024,
        max_concurrency: 128,
        gateway_parity: GatewayParityConfig {
            enable_portal: false,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    }
}

struct TestApp {
    url: String,
    stores: Arc<amf_api::RuntimeStores>,
    _dir: tempfile::TempDir,
}

async fn spawn_with<F>(mut cfg: ApiConfig, configure: F) -> TestApp
where
    F: FnOnce(&mut AppState),
{
    let dir = tempfile::tempdir().unwrap();
    let portal_cfg_path = dir.path().join("portal_config.json");
    std::fs::write(
        &portal_cfg_path,
        r#"{
        "workspaces": {
            "tenantA": {
                "w1": {"id":"w1","owner":"alice"},
                "w2": {"id":"w2","owner":"alice"},
                "ws_default": {"id":"ws_default","owner":"tenantA"}
            }
        },
        "workspace_members": {
            "tenantA": {
                "w1": [{"user_id":"alice","role":"owner"},{"user_id":"bob","role":"member"}],
                "w2": [{"user_id":"alice","role":"member"}]
            }
        }
    }"#,
    )
    .unwrap();
    cfg.portal_config_path = Some(portal_cfg_path);
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().join("mem"),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let mut state = AppState::new(MemoryBackendHandle::Local(backend), cfg);
    configure(&mut state);
    let stores = state.runtime_stores();
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    TestApp {
        url: format!("http://{addr}"),
        stores,
        _dir: dir,
    }
}

async fn req(
    client: &reqwest::Client,
    method: &str,
    url: &str,
    token: Option<&str>,
    svc_key: Option<&str>,
    ws: Option<&str>,
    body: Option<&Value>,
) -> (u16, Value) {
    let mut r = match method {
        "GET" => client.get(url),
        _ => client.post(url),
    };
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    if let Some(k) = svc_key {
        r = r.header("x-agent-memory-service-key", k);
    }
    if let Some(w) = ws {
        r = r.header("x-workspace-id", w);
    }
    if let Some(b) = body {
        r = r.json(b);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    (status, val)
}

async fn post_json(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    key: Option<&str>,
    ws: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    req(client, "POST", url, token, key, ws, Some(body)).await
}

#[tokio::test]
async fn service_key_actor_rbac_matrix_matches_python() {
    let app = spawn_with(base_config(), |_| {}).await;
    let c = reqwest::Client::new();

    // Seed a private preference and semantic memory for alice via explicit admin actor.
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t", "workspace_id":"w", "tier":"preferences", "scope":"user",
            "content":"dark theme", "metadata":{"user_id":"alice","key":"theme","value":"dark"},
            "actor_role":"admin"
        }),
    )
    .await;
    assert_eq!(s, 200);
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t", "workspace_id":"w", "tier":"semantic", "scope":"project",
            "content":"shared semantic launch codename"
        }),
    )
    .await;
    assert_eq!(s, 200);

    // 1. Bare service key search: 200 and ONLY non-private hits.
    for q in ["theme", "shared semantic"] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/search", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t", "workspace_id":"w", "query":q}),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        let hits = body["data"]["hits"].as_array().unwrap();
        for h in hits {
            assert_ne!(h["tier"], json!("preferences"), "private leak: {body}");
        }
    }

    // 2. Bare service key read preferences for alice -> 403; without user_id -> 403.
    for b in [
        json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","user_id":"alice"}),
        json!({"tenant_id":"t","workspace_id":"w","tier":"preferences"}),
    ] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/read", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &b,
        )
        .await;
        assert_eq!(s, 403, "{body}");
        assert_eq!(body["detail"], json!("memory user scope denied"));
    }

    // 3. Bare service key write preferences/stm with metadata.user_id=alice -> 403.
    // (`wm` was removed from the 3-tier model: it is rejected with 422 before scoping.)
    for b in [
        json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","scope":"user","content":"x","metadata":{"user_id":"alice","key":"k"}}),
        json!({"tenant_id":"t","workspace_id":"w","tier":"stm","scope":"user","content":"x","conversation_id":"c1","metadata":{"user_id":"alice"}}),
    ] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &b,
        )
        .await;
        assert_eq!(s, 403, "{body}");
    }

    // 3b. Removed `wm`/`graph` memory tiers are rejected with 422 "Unsupported tier: ..." for
    // bare service-key callers on write/read/search (never 403/200).
    for b in [
        json!({"tenant_id":"t","workspace_id":"w","tier":"wm","scope":"user","content":"x","task_id":"t1","metadata":{"user_id":"alice","state":{"a":1}}}),
        json!({"tenant_id":"t","workspace_id":"w","tier":"graph","scope":"project","content":"s r o","subject":"s","relation":"r","obj":"o"}),
    ] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &b,
        )
        .await;
        let tier = b["tier"].as_str().unwrap();
        assert_eq!(s, 422, "{tier}: {body}");
        assert_eq!(body["detail"], json!(format!("Unsupported tier: {tier}")));
    }

    // 4. actor_user_id="bob" (actor_role omitted) -> acts as user "bob".
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/search", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","query":"theme","actor_user_id":"bob"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert!(body["data"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .all(|h| h["tier"] != json!("preferences")));
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","user_id":"alice","actor_user_id":"bob"}),
    )
    .await;
    assert_eq!(s, 403);
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","scope":"user","content":"x","metadata":{"user_id":"alice","key":"k"},"actor_user_id":"bob"}),
    )
    .await;
    assert_eq!(s, 403);
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","scope":"user","content":"hi","metadata":{"user_id":"bob","key":"k","value":"hi"},"actor_user_id":"bob"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","user_id":"bob","actor_user_id":"bob"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"], json!({"k": "hi"}));

    // 5. actor_role="admin" (no actor_user_id) -> privileged read/write/search without env flag.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/search", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","query":"dark","actor_role":"admin"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert!(body["data"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .any(|h| h["tier"] == json!("preferences")));
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","user_id":"alice","actor_role":"admin"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"], json!({"theme": "dark"}));
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","scope":"user","content":"x","metadata":{"user_id":"alice","key":"lang","value":"zh"},"actor_role":"admin"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");

    // 6. actor_user_id="alice", actor_role="service" -> write/read 200 (no env flag).
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","scope":"user","content":"blue","metadata":{"user_id":"alice","key":"color"},"actor_user_id":"alice","actor_role":"service"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"preferences","key":"color","actor_user_id":"alice","actor_role":"service"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"], json!("blue"));
}

#[tokio::test]
async fn jwt_anti_spoofing_and_db_role_parity() {
    let _env_guard = EnvGuard::set(&[]);
    let app = spawn_with(base_config(), |_| {}).await;
    let c = reqwest::Client::new();
    // Create tenant admin in DB with tenant != "admin".
    let tadmin_name = format!("tadmin_{}", uuid::Uuid::new_v4().simple());
    app.stores
        .auth
        .create_user(&tadmin_name, "Passw0rd123!", "tenantA", Some("admin"))
        .await
        .unwrap();

    // Seed alice preference via service key admin.
    post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"tenantA","workspace_id":"w1","tier":"preferences","scope":"user","content":"dark","metadata":{"user_id":"alice","key":"theme"},"actor_role":"admin"}),
    )
    .await;

    // JWT admin with no role claim in JWT -> DB role="admin" used, actor_role="admin" derived.
    let tadmin_tok = token_for(&tadmin_name, "tenantA", None);
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        Some(&tadmin_tok),
        None,
        Some("w1"),
        &json!({"tier":"preferences","user_id":"alice"}),
    )
    .await;
    assert_eq!(s, 200, "DB role admin must read user prefs: {body}");
    assert_eq!(body["data"]["theme"], json!("dark"));

    // JWT role claim "admin" for non-admin DB user "bob" is NOT trusted.
    let bob_admin_claim = token_for("bob", "tenantA", Some("admin"));
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        Some(&bob_admin_claim),
        None,
        Some("w1"),
        &json!({"tier":"preferences","user_id":"alice"}),
    )
    .await;
    assert_eq!(s, 403);

    // JWT callers cannot set privileged actor_role (even JWT admin or tenant admin).
    for tok in [&token_for("alice", "tenantA", None), &tadmin_tok] {
        for role in ["admin", "service", "system"] {
            let (s, _) = post_json(
                &c,
                &format!("{}/v1/memory/write", app.url),
                Some(tok),
                None,
                Some("w1"),
                &json!({"tier":"semantic","content":"x","actor_role":role}),
            )
            .await;
            assert_eq!(s, 403, "JWT actor_role={role} must be 403");
        }
        // actor_user_id != sub is rejected.
        let (s, _) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            Some(tok),
            None,
            Some("w1"),
            &json!({"tier":"semantic","content":"x","actor_user_id":"someone_else"}),
        )
        .await;
        assert_eq!(s, 403);
    }

    // Workspace access rules:
    // - ws_default non-member read -> 200, write -> 403 "workspace owner required" (write=True on write).
    // - rebuild requires write=True -> workspace member gets 403 "workspace owner required".
    let bob_tok = token_for("bob", "tenantA", None);
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/index/rebuild", app.url),
        Some(&bob_tok),
        None,
        Some("w1"),
        &json!({}),
    )
    .await;
    assert_eq!(s, 403, "{body}");
    assert_eq!(body["detail"], json!("workspace owner required"));

    // core_routes.py memory_write uses _assert_workspace_access default write=False,
    // so ws_default non-member write is allowed (matching Python gateway).
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        Some(&bob_tok),
        None,
        Some("ws_default"),
        &json!({"tier":"semantic","content":"nonmember write"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    // index/rebuild on ws_default without membership -> 403 workspace owner required.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/index/rebuild", app.url),
        Some(&bob_tok),
        None,
        Some("ws_default"),
        &json!({}),
    )
    .await;
    assert_eq!(s, 403, "{body}");
    assert_eq!(body["detail"], json!("workspace owner required"));
}

#[tokio::test]
async fn model_layer_pydantic_422_and_metadata_semantics() {
    let app = spawn_with(base_config(), |_| {}).await;
    let c = reqwest::Client::new();

    // Service-key missing fields -> detail array with input == ORIGINAL body (no injected actor fields).
    let original = json!({"workspace_id":"w","tier":"semantic","content":"x"});
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &original,
    )
    .await;
    assert_eq!(s, 422, "{body}");
    let detail = body["detail"].as_array().expect("detail array");
    assert_eq!(detail.len(), 2, "{detail:?}");
    assert_eq!(detail[0]["type"], json!("missing"));
    assert_eq!(detail[0]["loc"], json!(["body", "tenant_id"]));
    assert_eq!(detail[0]["input"], original);
    assert_eq!(detail[1]["loc"], json!(["body", "scope"]));
    assert_eq!(detail[1]["input"], original);
    assert!(original.get("actor_role").is_none());

    // Explicit null for non-Optional str fields -> 422 string_type array.
    for field in ["tenant_id", "workspace_id", "tier", "scope", "content"] {
        let mut b = json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"x"});
        b[field] = Value::Null;
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &b,
        )
        .await;
        assert_eq!(s, 422, "{field}: {body}");
        assert_eq!(body["detail"][0]["type"], json!("string_type"), "{body}");
        assert_eq!(body["detail"][0]["input"], Value::Null);
    }

    // metadata: null -> 422 dict_type (not silently treated as {}).
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"x","metadata":null}),
    )
    .await;
    assert_eq!(s, 422);
    assert_eq!(body["detail"][0]["type"], json!("dict_type"));

    // actor_user_id non-string -> 422.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"x","actor_user_id":123}),
    )
    .await;
    assert_eq!(s, 422);
    assert_eq!(body["detail"][0]["type"], json!("string_type"));

    // The removed `graph` memory tier is rejected with 422 even when subject/relation/obj are sent.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"graph","scope":"project","content":"s r o","subject":"s","relation":"r","obj":"o"}),
    )
    .await;
    assert_eq!(s, 422, "{body}");
    assert_eq!(body["detail"], json!("Unsupported tier: graph"));

    // `target: "wm"`/`"graph"` are rejected with 422 "Unsupported tier: ..." too.
    for removed in ["wm", "graph"] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"x","target":removed}),
        )
        .await;
        assert_eq!(s, 422, "target={removed}: {body}");
        assert_eq!(
            body["detail"],
            json!(format!("Unsupported tier: {removed}"))
        );
    }

    // 3-tier canonical `data` payload (and its `json` alias) is preserved for semantic writes.
    // `content` is still sent so the foundation local backend (pre-normalize_write) indexes text;
    // `data`-only canonical writes are covered against the gateway passthrough in three_tier_http.rs.
    for (field, data) in [
        (
            "data",
            json!({"text": "canonical constraint fact", "category": "constraint", "tags": ["ops"], "importance": 0.9}),
        ),
        (
            "json",
            json!({"text": "canonical constraint fact via alias", "category": "constraint"}),
        ),
    ] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"canonical constraint fact", field: data}),
        )
        .await;
        assert_eq!(s, 200, "{field}: {body}");
    }
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/search", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","query":"canonical constraint fact", "top_k": 10}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert!(
        body["data"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["snippet"]
                .as_str()
                .unwrap_or("")
                .contains("canonical constraint fact")),
        "data text must be indexed: {body}"
    );

    // Service-key search missing fields & bad top_k.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/search", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({}),
    )
    .await;
    assert_eq!(s, 422);
    assert_eq!(body["detail"].as_array().unwrap().len(), 3);
    for bad_top in [json!("abc"), json!(1.5), json!(0), json!(101)] {
        let (s, _) = post_json(
            &c,
            &format!("{}/v1/memory/search", app.url),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","query":"x","top_k":bad_top}),
        )
        .await;
        assert_eq!(s, 422, "top_k={bad_top} must 422");
    }

    // Service-key read missing tenant_id/workspace_id/tier -> 422 array.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({}),
    )
    .await;
    assert_eq!(s, 422);
    assert_eq!(body["detail"].as_array().unwrap().len(), 3);

    // JWT gateway FileFirstWriteProxyRequest:
    // missing tier -> 422; defaults scope="project" content=""; top-level overrides metadata.
    let alice = token_for("alice", "tenantA", None);
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        Some(&alice),
        None,
        Some("w1"),
        &json!({}),
    )
    .await;
    assert_eq!(s, 422);
    assert!(body["detail"].is_array());

    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "tier":"preferences",
            "key":"top_key",
            "value":"top_val",
            "metadata":{"key":"meta_key","value":"meta_val"}
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/read", app.url),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier":"preferences","key":"top_key"}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(body["data"], json!("top_val"));

    // The removed `graph` memory tier is rejected with 422 for JWT callers too (no metadata folding).
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier":"graph","subject":"svc_a","relation":"uses","obj":"db_a","content":"svc_a uses db_a"}),
    )
    .await;
    assert_eq!(s, 422, "{body}");
    assert_eq!(body["detail"], json!("Unsupported tier: graph"));

    // Removed `wm` tier -> 422 even when content is omitted.
    for tier in ["wm", "GRAPH", " wm "] {
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": tier, "task_id":"task1"}),
        )
        .await;
        assert_eq!(s, 422, "tier={tier:?}: {body}");
        assert_eq!(
            body["detail"],
            json!(format!("Unsupported tier: {}", tier.trim().to_lowercase()))
        );
    }

    // Gateway semantic write with omitted content -> defaults "" and is rejected 422 like Python.
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier":"semantic"}),
    )
    .await;
    assert_eq!(s, 422);
}

#[tokio::test]
async fn upstream_http_forwarding_preserves_status_body_and_blocks_redirects_and_jwt_leak() {
    for code in [401, 403, 404, 422, 400, 500] {
        let seen = Arc::new(Mutex::new(
            Vec::<(String, String, Option<String>, Value)>::new(),
        ));
        let s1 = seen.clone();
        let handler =
            move |headers: axum::http::HeaderMap, uri: axum::http::Uri, Json(body): Json<Value>| {
                let s2 = s1.clone();
                async move {
                    let auth = headers
                        .get(AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    let path = uri.path().to_string();
                    s2.lock()
                        .unwrap()
                        .push((path, "POST".into(), auth, body.clone()));
                    let status = StatusCode::from_u16(code).unwrap();
                    (
                        status,
                        Json(json!({"detail": [{"type": "upstream", "code": code}]})),
                    )
                }
            };
        let mock = Router::new()
            .route("/v1/memory/write", axum_post(handler.clone()))
            .route("/v1/memory/read", axum_post(handler.clone()))
            .route("/v1/memory/get", axum_post(handler.clone()))
            .route("/v1/memory/delete", axum_post(handler.clone()))
            .route("/v1/memory/stats", axum_post(handler.clone()))
            .route("/v1/memory/search", axum_post(handler.clone()))
            .route("/v1/memory/index/rebuild", axum_post(handler.clone()))
            .route("/v1/memory/retrieve", axum_post(handler.clone()))
            .route("/v1/memory/context", axum_post(handler.clone()))
            .route("/v1/memory/build_context", axum_post(handler.clone()))
            .route(
                "/v1/memory/status",
                axum_get(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        Json(json!({"detail": "status forbidden"})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(listener, mock).await.unwrap();
        });

        let cfg = base_config();
        let admin = token_for("root", "admin", Some("admin"));
        let app = spawn_with(cfg, |st| {
            st.upstream = Some(GatewayUpstream::Http {
                client: reqwest::Client::new(),
                base_url: upstream_url.clone(),
                service_key: Some(SERVICE_KEY.into()),
                timeout: Duration::from_secs(2),
            });
        })
        .await;
        let c = reqwest::Client::new();

        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/write", app.url),
            Some(&admin),
            None,
            Some("w1"),
            &json!({"tier":"semantic","content":"hello"}),
        )
        .await;
        assert_eq!(s, code, "upstream {code} status must be preserved: {body}");
        assert_eq!(body["detail"][0]["code"], json!(code), "{body}");

        let (s, _) = req(
            &c,
            "GET",
            &format!("{}/v1/memory/status", app.url),
            Some(&admin),
            None,
            Some("w1"),
            None,
        )
        .await;
        assert_eq!(s, 403);

        for p in [
            "/v1/memory/search",
            "/v1/memory/read",
            "/v1/memory/get",
            "/v1/memory/delete",
            "/v1/memory/stats",
            "/v1/memory/index/rebuild",
            "/v1/memory/retrieve",
            "/v1/memory/context",
            "/v1/memory/build_context",
        ] {
            let body_req = match p {
                "/v1/memory/read" => json!({"tier":"preferences"}),
                "/v1/memory/get" => json!({"path":"memory/a.md"}),
                "/v1/memory/delete" => json!({"path":"memory/a.md"}),
                "/v1/memory/search"
                | "/v1/memory/retrieve"
                | "/v1/memory/context"
                | "/v1/memory/build_context" => {
                    json!({"tier":"preferences","query":"q","queries":[{"name":"q","kind":"search","query":"q"}]})
                }
                _ => json!({}),
            };
            let (s, body) = post_json(
                &c,
                &format!("{}{}", app.url, p),
                Some(&admin),
                None,
                Some("w1"),
                &body_req,
            )
            .await;
            assert_eq!(s, code, "{p} upstream {code} must propagate: {body}");
        }

        // Verify Authorization header (end-user JWT) is NOT forwarded; service key header is present.
        let entries = seen.lock().unwrap();
        assert!(entries.len() >= 10);
        for (path, _, auth, body) in entries.iter() {
            assert!(auth.is_none(), "end-user JWT leaked on {path}: {auth:?}");
            assert_eq!(body["actor_role"], json!("admin"), "{path}: {body}");
        }
    }

    // Redirects must NOT be followed.
    let hits = Arc::new(AtomicUsize::new(0));
    let h2 = hits.clone();
    let redirect_app = Router::new()
        .route(
            "/v1/memory/write",
            axum_post(|| async {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [(axum::http::header::LOCATION, "/internal/secret")],
                    Json(json!({"detail": "redirect"})),
                )
            }),
        )
        .route(
            "/internal/secret",
            axum_get(move || {
                let h = h2.clone();
                async move {
                    h.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"secret": true}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let redirect_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, redirect_app).await.unwrap();
    });
    let app = spawn_with(base_config(), |st| {
        st.upstream = Some(GatewayUpstream::Http {
            client: reqwest::Client::new(),
            base_url: redirect_url,
            service_key: Some(SERVICE_KEY.into()),
            timeout: Duration::from_secs(2),
        });
    })
    .await;
    let c = reqwest::Client::new();
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"x"}),
    )
    .await;
    assert_ne!(s, 307);
    assert!(s >= 500, "redirect from upstream should be error, got {s}");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "redirect target must not be hit"
    );
}

#[tokio::test]
async fn health_readyz_and_unauth_local_dev_semantics() {
    // Health is public and returns ok/status/message.
    let app = spawn_with(base_config(), |_| {}).await;
    let c = reqwest::Client::new();
    let (s, body) = req(
        &c,
        "GET",
        &format!("{}/health", app.url),
        None,
        None,
        None,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(body["ok"], json!(true));
    assert_eq!(body["status"], json!("healthy"));
    assert_eq!(body["message"], json!("Memory service is running"));

    // ServiceKeyOnly without configured service key:
    // 500 by default; 200 anonymous ONLY when env flag explicitly truthy and non-prod.
    {
        let _env = EnvGuard::set(&[("AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV", None)]);
        let mut cfg = base_config();
        cfg.service_api_key = None;
        cfg.auth_mode = AuthMode::ServiceKeyOnly;
        cfg.allow_unauth_local_dev = true; // main.rs override must NOT bypass env flag.
        let app = spawn_with(cfg, |_| {}).await;
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/stats", app.url),
            None,
            None,
            None,
            &json!({"tenant_id":"t","workspace_id":"w"}),
        )
        .await;
        assert_eq!(s, 500, "{body}");
        assert_eq!(
            body["detail"],
            json!("AGENT_MEMORY_SERVICE_API_KEY must be configured")
        );
    }
    {
        let _env = EnvGuard::set(&[(
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
            Some("1"),
        )]);
        let mut cfg = base_config();
        cfg.service_api_key = None;
        cfg.auth_mode = AuthMode::ServiceKeyOnly;
        cfg.allow_unauth_local_dev = false; // from_env=false but explicit env=1 must allow.
        let app = spawn_with(cfg, |_| {}).await;
        let (s, body) = post_json(
            &c,
            &format!("{}/v1/memory/stats", app.url),
            None,
            None,
            None,
            &json!({"tenant_id":"t","workspace_id":"w"}),
        )
        .await;
        assert_eq!(s, 200, "{body}");
    }
    {
        let _env = EnvGuard::set(&[(
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
            Some("1"),
        )]);
        let mut cfg = base_config();
        cfg.service_api_key = None;
        cfg.auth_mode = AuthMode::ServiceKeyOnly;
        cfg.is_production = true;
        let app = spawn_with(cfg, |_| {}).await;
        let (s, _) = post_json(
            &c,
            &format!("{}/v1/memory/stats", app.url),
            None,
            None,
            None,
            &json!({"tenant_id":"t","workspace_id":"w"}),
        )
        .await;
        assert_eq!(s, 500, "production must never allow anonymous local dev");
    }

    // /readyz checks the exact 4 dependencies and returns 503 with detail.ok=false when down.
    {
        let _env = EnvGuard::set(&[
            ("REDIS_HOST", Some("127.0.0.1")),
            ("REDIS_PORT", Some("1")),
            ("NEO4J_URI", Some("bolt://127.0.0.1:1")),
            ("EMBEDDING_PROVIDER", Some("local")),
            (
                "EMBEDDING_SERVICE_URL",
                Some("http://127.0.0.1:1/v1/embeddings"),
            ),
            ("MEMORY_SERVICE_URL", Some("http://127.0.0.1:1")),
        ]);
        let app = spawn_with(base_config(), |_| {}).await;
        let (s, body) = req(
            &c,
            "GET",
            &format!("{}/readyz", app.url),
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(s, 503, "{body}");
        assert_eq!(body["detail"]["ok"], json!(false));
        let deps = body["detail"]["dependencies"].as_object().unwrap();
        assert_eq!(deps.len(), 4, "{deps:?}");
        for k in ["redis", "neo4j", "embedding", "memory"] {
            assert_eq!(deps[k]["ok"], json!(false), "{deps:?}");
        }
    }

    // /readyz 200 when stub services are listening and healthy.
    {
        // Minimal HTTP health server for embedding and memory.
        let health_router = Router::new()
            .route("/health", axum_get(|| async { Json(json!({"ok": true})) }))
            .route(
                "/v1/embeddings",
                axum_get(|| async { Json(json!({"ok": true})) }),
            );
        let emb_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let emb_port = emb_l.local_addr().unwrap().port();
        let mem_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mem_port = mem_l.local_addr().unwrap().port();
        let hr2 = health_router.clone();
        tokio::spawn(async move {
            axum::serve(emb_l, health_router).await.unwrap();
        });
        tokio::spawn(async move {
            axum::serve(mem_l, hr2).await.unwrap();
        });

        // Minimal RESP stub replying +PONG to PING.
        let redis_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redis_port = redis_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = redis_l.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    if let Ok(n) = stream.read(&mut buf).await {
                        if n > 0 {
                            let _ = stream.write_all(b"+PONG\r\n").await;
                        }
                    }
                });
            }
        });

        // Bolt stub: reads 20 bytes handshake and replies version [0,0,0,5].
        let neo4j_l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let neo4j_port = neo4j_l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = neo4j_l.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 20];
                    let _ = tokio::time::timeout(
                        Duration::from_millis(800),
                        stream.read_exact(&mut buf),
                    )
                    .await;
                    let _ = stream.write_all(&[0, 0, 0, 5]).await;
                });
            }
        });

        let _env = EnvGuard::set(&[
            ("REDIS_HOST", Some("127.0.0.1")),
            ("REDIS_PORT", Some(&redis_port.to_string())),
            ("REDIS_DB", Some("0")),
            ("REDIS_PASSWORD", None),
            ("NEO4J_URI", Some(&format!("bolt://127.0.0.1:{neo4j_port}"))),
            ("EMBEDDING_PROVIDER", Some("local")),
            (
                "EMBEDDING_SERVICE_URL",
                Some(&format!("http://127.0.0.1:{emb_port}/v1/embeddings")),
            ),
            (
                "MEMORY_SERVICE_URL",
                Some(&format!("http://127.0.0.1:{mem_port}")),
            ),
        ]);
        let app = spawn_with(base_config(), |_| {}).await;
        let (s, body) = req(
            &c,
            "GET",
            &format!("{}/readyz", app.url),
            None,
            None,
            None,
            None,
        )
        .await;
        assert_eq!(s, 200, "{body}");
        assert_eq!(body["ok"], json!(true));
        let deps = body["dependencies"].as_object().unwrap();
        assert_eq!(deps.len(), 4);
        for k in ["redis", "neo4j", "embedding", "memory"] {
            assert_eq!(deps[k]["ok"], json!(true), "{deps:?}");
        }
    }
}

#[tokio::test]
async fn production_secret_policy_and_h10_env_fallback() {
    {
        let _env = EnvGuard::set(&[
            ("APP_ENV", Some("production")),
            ("ENVIRONMENT", Some("production")),
            ("AUTH_REFRESH_TOKEN_HASH_SECRET", None),
            ("MEMORY_SERVICE_API_KEY", None),
            ("AGENT_MEMORY_SERVICE_API_KEY", Some("prod-svc-key")),
            ("AUTH_JWT_SECRET", Some("strong-jwt-secret-123")),
        ]);
        let cfg = ApiConfig::from_env();
        assert!(
            cfg.validate().is_err(),
            "missing AUTH_REFRESH_TOKEN_HASH_SECRET must fail in prod"
        );
    }
    {
        let _env = EnvGuard::set(&[
            ("APP_ENV", Some("production")),
            ("ENVIRONMENT", Some("production")),
            ("AUTH_REFRESH_TOKEN_HASH_SECRET", Some("dev-secret")),
            ("MEMORY_SERVICE_API_KEY", None),
            ("AGENT_MEMORY_SERVICE_API_KEY", Some("prod-svc-key")),
            ("AUTH_JWT_SECRET", Some("strong-jwt-secret-123")),
        ]);
        assert!(ApiConfig::from_env().validate().is_err());
    }
    {
        // C1: dev-secret JWT secret must be rejected even in ServiceKeyOnly mode.
        let _env = EnvGuard::set(&[
            ("APP_ENV", Some("production")),
            ("ENVIRONMENT", Some("production")),
            (
                "AUTH_REFRESH_TOKEN_HASH_SECRET",
                Some("strong-refresh-secret"),
            ),
            ("MEMORY_SERVICE_API_KEY", None),
            ("AGENT_MEMORY_SERVICE_API_KEY", Some("prod-svc-key")),
            ("AUTH_JWT_SECRET", Some("dev-secret")),
        ]);
        let mut cfg = ApiConfig::from_env();
        cfg.auth_mode = AuthMode::ServiceKeyOnly;
        cfg.gateway_parity.enable_portal = false;
        cfg.gateway_parity.enable_chat = false;
        cfg.gateway_parity.enable_full_chain = false;
        assert!(
            cfg.validate().is_err(),
            "dev-secret JWT secret must fail in prod ServiceKeyOnly"
        );
    }
    {
        // H10: MEMORY_SERVICE_API_KEY="" must fall back to AGENT_MEMORY_SERVICE_API_KEY.
        let _env = EnvGuard::set(&[
            ("APP_ENV", Some("development")),
            ("ENVIRONMENT", Some("development")),
            ("MEMORY_SERVICE_API_KEY", Some("")),
            ("AGENT_MEMORY_SERVICE_API_KEY", Some("fallback-key")),
        ]);
        let cfg = ApiConfig::from_env();
        assert_eq!(cfg.service_api_key.as_deref(), Some("fallback-key"));
        assert!(!cfg.allow_unauth_local_dev);
    }
}

#[tokio::test]
async fn gateway_write_records_obs_audit_and_metric() {
    let app = spawn_with(base_config(), |_| {}).await;
    let c = reqwest::Client::new();
    let alice = token_for("alice", "tenantA", None);
    let content = "Observability content for audit";
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier":"semantic","scope":"project","content":content,"metadata":{"tag":"audit"}}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let expected_path = body["data"]["path"].as_str().unwrap();

    let audits = app
        .stores
        .obs
        .query_audit_all(&AuditQuery {
            tenant_id: "tenantA".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let mw = audits
        .iter()
        .find(|e| e.action == "memory.write")
        .expect("memory.write audit recorded");
    assert_eq!(mw.actor, "alice");
    assert_eq!(mw.resource, "memory:semantic");
    assert!(mw.ok);
    let detail = mw.detail.as_ref().unwrap();
    assert_eq!(detail["tier"], json!("semantic"));
    assert_eq!(detail["scope"], json!("project"));
    assert_eq!(detail["content_len"], json!(content.len()));
    assert_eq!(
        detail["content_sha256"].as_str().unwrap().len(),
        64,
        "sha256 hex length"
    );
    assert_eq!(detail["path"], json!(expected_path));
    assert!(detail["duration_ms"].is_number());
    assert!(detail["metadata_keys"]
        .as_array()
        .unwrap()
        .contains(&json!("tag")));

    let metrics = app
        .stores
        .obs
        .query_metrics_all(&MetricQuery {
            tenant_id: "tenantA".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(metrics.iter().any(|m| m.name == "memory.write.duration_ms"));
}

#[tokio::test]
async fn service_key_context_includes_target_user_stm_and_no_anon_403() {
    let app = spawn_with(base_config(), |_| {}).await;
    let c = reqwest::Client::new();

    // Write alice STM + preference via service-key admin actor.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t", "workspace_id":"w", "tier":"stm", "scope":"user",
            "content":"Project Phoenix checkpoint summary",
            "conversation_id":"conv_a1",
            "metadata":{"user_id":"alice","stm_summary":{"final_answer":"Project Phoenix STM secret summary"}},
            "actor_user_id":"alice"
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, _) = post_json(
        &c,
        &format!("{}/v1/memory/write", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t", "workspace_id":"w", "tier":"preferences", "scope":"user",
            "content":"dark",
            "metadata":{"user_id":"alice","key":"theme","value":"dark"},
            "actor_user_id":"alice"
        }),
    )
    .await;
    assert_eq!(s, 200);

    // Service key with user_id="alice" (actor_user_id omitted) must include STM + preferences (C-05).
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/context", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","query":"Phoenix","user_id":"alice","conversation_id":"conv_a1"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let content = body["data"]["content"].as_str().unwrap_or("");
    assert!(
        content.contains("Project Phoenix STM secret summary"),
        "{content}"
    );
    assert!(content.contains("dark"), "{content}");

    // Service key without actor_user_id AND without user_id must not 403 on STM lane.
    let (s, body) = post_json(
        &c,
        &format!("{}/v1/memory/context", app.url),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id":"t","workspace_id":"w","query":"Phoenix","conversation_id":"conv_a1"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let content = body["data"]["content"].as_str().unwrap_or("");
    assert!(
        !content.contains("Project Phoenix STM secret summary"),
        "anon context leaked STM: {content}"
    );
}

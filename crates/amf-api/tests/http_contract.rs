use amf_api::{build_router, ApiConfig, AppState, AuthMode, JwtConfig};
use amf_memory_core::{LocalConfig, LocalFileBackend};
use axum::{
    http::StatusCode,
    routing::{get as axum_get, post as axum_post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::Arc;

const SECRET: &str = "test-jwt-secret-value-0123456789";
const SERVICE_KEY: &str = "service-key-123";

fn make_token(sub: &str, tenant: &str, exp_offset_s: i64) -> String {
    make_token_with_role(sub, tenant, exp_offset_s, None)
}

fn make_token_with_role(sub: &str, tenant: &str, exp_offset_s: i64, role: Option<&str>) -> String {
    let now = chrono::Utc::now().timestamp();
    let mut claims = json!({
        "sub": sub, "tenant_id": tenant, "aud": "portal",
        "iat": now, "exp": now + exp_offset_s, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    if let Some(r) = role {
        claims["role"] = json!(r);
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
        strict_workspace_rbac: true,
        default_memory_service_url: "http://127.0.0.1:8001".into(),
        memory_url_allowlist: vec![],
        request_timeout: std::time::Duration::from_secs(5),
        max_body_bytes: 4 * 1024 * 1024,
        max_concurrency: 128,
        gateway_parity: amf_api::GatewayParityConfig {
            enable_portal: false,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    }
}

async fn spawn_server(mut config: ApiConfig) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let portal_cfg_path = dir.path().join("portal_config.json");
    std::fs::write(&portal_cfg_path, r#"{
        "workspaces": {"tenantA": {"w1": {"id":"w1","owner":"alice"}, "w2": {"id":"w2","owner":"alice"}}, "tenantB": {"w1": {"id":"w1","owner":"alice"}}},
        "workspace_members": {
            "tenantA": {"w1": [{"user_id":"alice","role":"owner"},{"user_id":"bob","role":"member"}], "w2": [{"user_id":"alice","role":"member"}]},
            "tenantB": {"w1": [{"user_id":"alice","role":"owner"}]}
        }
    }"#).unwrap();
    config.portal_config_path = Some(portal_cfg_path);
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let handle = amf_memory_core::MemoryBackendHandle::Local(backend);
    let state = AppState::new(handle, config);
    let app: Router = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), dir)
}

async fn post(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    svc_key: Option<&str>,
    ws: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    let mut req = client.post(url).json(body);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(k) = svc_key {
        req = req.header("x-agent-memory-service-key", k);
    }
    if let Some(w) = ws {
        req = req.header("x-workspace-id", w);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    (status, val)
}

async fn get(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    svc_key: Option<&str>,
    ws: Option<&str>,
) -> (u16, Value) {
    let mut req = client.get(url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Some(k) = svc_key {
        req = req.header("x-agent-memory-service-key", k);
    }
    if let Some(w) = ws {
        req = req.header("x-workspace-id", w);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    (status, val)
}

#[tokio::test]
async fn gateway_cjk_pref_top_level_fallback_and_entry_id_only_delete() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();
    let token = make_token("alice", "tenantA", 3600);
    let post_url = format!("{url}/v1/memory/write");
    let del_url = format!("{url}/v1/memory/delete");
    let read_url = format!("{url}/v1/memory/read");

    // Top-level key/value fallback through gateway metadata folding with a CJK key.
    let (s, body) = post(
        &c,
        &post_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "语言", "value": "中文"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");

    let (s, body) = post(
        &c,
        &read_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "语言"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"], json!("中文"));

    // Top-level non-null fields override metadata keys (Python core_routes.py::_write_metadata_for_gateway).
    let (s, body) = post(
        &c,
        &post_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({
            "tier": "preferences",
            "value": "wrong",
            "metadata": {"key": "语言", "value": "繁體中文"}
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = post(
        &c,
        &read_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "语言"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"], json!("wrong"));

    // When top-level key/value are omitted/null, metadata keys are used.
    let (s, body) = post(
        &c,
        &post_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({
            "tier": "preferences",
            "value": null,
            "metadata": {"key": "语言", "value": "繁體中文"}
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = post(
        &c,
        &read_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "语言"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"], json!("繁體中文"));

    // Write semantic memory and delete it with entry_id only (empty and omitted path).
    let (s, body) = post(
        &c,
        &post_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "delete me by entry_id only"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let entry_id = body["data"]["entry_id"].as_str().unwrap().to_string();
    let (s, body) = post(
        &c,
        &del_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"path": "", "entry_id": entry_id}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"]["deleted"], json!(true));

    let (s, body) = post(
        &c,
        &post_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "delete me with omitted path"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let entry_id = body["data"]["entry_id"].as_str().unwrap().to_string();
    let (s, body) = post(
        &c,
        &del_url,
        Some(&token),
        None,
        Some("w1"),
        &json!({"entry_id": entry_id}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"]["deleted"], json!(true));

    // Empty path with neither entry_id nor selector is rejected with 400/422.
    for bad in [json!({"path": ""}), json!({})] {
        let (s, _) = post(&c, &del_url, Some(&token), None, Some("w1"), &bad).await;
        assert!(s == 400 || s == 422, "unexpected status {s}");
    }
}

#[tokio::test]
async fn gateway_jwt_and_workspace_header_enforced() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();
    let token = make_token("alice", "tenantA", 3600);

    // Python core_routes.py `/health` is public (needed by MemoryClient.health_check).
    let h = c.get(format!("{url}/health")).send().await.unwrap();
    assert_eq!(h.status(), 200);
    let h = c
        .get(format!("{url}/health"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(h.status(), 200);
    assert_eq!(h.json::<Value>().await.unwrap()["status"], "healthy");

    // No auth -> 401
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 401);

    // Missing x-workspace-id -> 400
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&token),
        None,
        None,
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 400);
    assert_eq!(body["detail"], "Missing x-workspace-id");

    // Unregistered workspace for non-admin user -> 403 (Python gateway parity)
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&token),
        None,
        Some("w_unregistered"),
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 403);

    // Invalid JWT -> 401
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some("garbage.jwt.token"),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 401);

    // Expired JWT -> 401
    let expired = make_token("alice", "tenantA", -60);
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&expired),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 401);

    // Wrong audience -> 401
    let now = chrono::Utc::now().timestamp();
    let wrong_aud = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &json!({"sub": "alice", "tenant_id": "tenantA", "aud": "other", "exp": now + 3600}),
        &jsonwebtoken::EncodingKey::from_secret(SECRET.as_bytes()),
    )
    .unwrap();
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&wrong_aud),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 401);

    // Valid JWT + workspace -> 200 with success envelope
    let (s, body) = post(&c, &format!("{url}/v1/memory/write"), Some(&token), None, Some("w1"), &json!({
        "tier": "semantic", "scope": "project", "content": "Gateway memory write success", "tenant_id": "evil-tenant-spoof"
    })).await;
    assert_eq!(s, 200);
    assert_eq!(body["status"], "success");
    assert!(body["data"]["entry_id"].is_string());
}

#[tokio::test]
async fn gateway_tenant_and_workspace_isolation_end_to_end() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();
    let alice_a = make_token("alice", "tenantA", 3600);
    let bob_a = make_token("bob", "tenantA", 3600);
    let alice_b = make_token("alice", "tenantB", 3600);

    // Alice in workspace w1 writes a private preference (cannot write another user's preference)
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice_a),
        None,
        Some("w1"),
        &json!({
            "tier": "preferences", "key": "theme", "value": "midnight-purple", "user_id": "bob"
        }),
    )
    .await;
    assert_eq!(s, 403, "cannot spoof another user's private preference");

    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice_a),
        None,
        Some("w1"),
        &json!({
            "tier": "preferences", "key": "theme", "value": "midnight-purple"
        }),
    )
    .await;
    assert_eq!(s, 200);

    // Alice writes semantic memory in workspace w1
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice_a),
        None,
        Some("w1"),
        &json!({
            "tier": "semantic", "content": "project_falcon_42 is the internal launch codename"
        }),
    )
    .await;
    assert_eq!(s, 200);

    // Same tenant different workspace w2 -> no leakage of w1 semantic memory
    let (s, res) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice_a),
        None,
        Some("w2"),
        &json!({"query": "project_falcon_42", "top_k": 10}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        res["data"]["hits"].as_array().unwrap().len(),
        0,
        "workspace isolation"
    );

    // Different tenant same workspace w1 -> no leakage
    let (s, res) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice_b),
        None,
        Some("w1"),
        &json!({"query": "project_falcon_42", "top_k": 10}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        res["data"]["hits"].as_array().unwrap().len(),
        0,
        "tenant isolation"
    );

    // Bob (non-admin) tries to read alice's preference -> 403
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        Some(&bob_a),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "user_id": "alice", "key": "theme"}),
    )
    .await;
    assert_eq!(s, 403);

    // Alice reads own preference -> value string shape
    let (s, res) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        Some(&alice_a),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "theme"}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(res["data"], json!("midnight-purple"));

    // Alice list own preferences -> dict shape
    let (_, res) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        Some(&alice_a),
        None,
        Some("w1"),
        &json!({"tier": "preferences"}),
    )
    .await;
    assert_eq!(res["data"], json!({"theme": "midnight-purple"}));
}

#[tokio::test]
async fn service_key_path_and_envelopes_and_status_and_rebuild() {
    // Python file_first.py gates rebuild on dynamic env AGENT_MEMORY_INDEX_REBUILD_ENABLED=1.
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "1");
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();

    // Wrong service key -> 401
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/stats"),
        None,
        Some("wrong"),
        None,
        &json!({"tenant_id": "t", "workspace_id": "w"}),
    )
    .await;
    assert_eq!(s, 401);

    // Missing tenant/workspace with service key -> 422 matching canonical schema requirement
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/stats"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id": "t"}),
    )
    .await;
    assert_eq!(s, 422);

    // Bare service key (actor_role defaults to "user", no actor_user_id) cannot write
    // private STM for user_id="alice" -> Python 403 memory user scope denied.
    let (s, res) = post(&c, &format!("{url}/v1/memory/write"), None, Some(SERVICE_KEY), None, &json!({
        "tenant_id": "t", "workspace_id": "w", "tier": "stm", "scope": "user", "content": "checkpoint", "user_id": "alice",
        "conversation_id": "conv-http", "metadata": {"stm_summary": {"final_answer": "checkpoint"}}
    })).await;
    assert_eq!(s, 403, "{res}");
    assert_eq!(res["detail"], json!("memory user scope denied"));

    // Explicit internal actor fields (or actor_role="admin") are honored on service-key auth.
    let (s, res) = post(&c, &format!("{url}/v1/memory/write"), None, Some(SERVICE_KEY), None, &json!({
        "tenant_id": "t", "workspace_id": "w", "tier": "stm", "scope": "user", "content": "checkpoint",
        "conversation_id": "conv-http", "actor_user_id": "alice",
        "metadata": {"user_id": "alice", "stm_summary": {"final_answer": "checkpoint"}}
    })).await;
    assert_eq!(s, 200);
    assert_eq!(res["status"], "success");
    assert!(res["data"]["path"].as_str().unwrap().ends_with(".md"));

    // Read stm returns list
    let (s, res) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id": "t", "workspace_id": "w", "tier": "stm", "conversation_id": "conv-http", "user_id": "alice", "actor_user_id": "alice", "actor_role": "user"
        }),
    )
    .await;
    assert_eq!(s, 200);
    assert!(res["data"].is_array());
    assert_eq!(res["data"][0]["summary"], "checkpoint");
    assert_eq!(res["data"][0]["content"], "checkpoint");

    // status requires service key and returns {"status":"success","data":{...}}
    let unauth = c
        .get(format!("{url}/v1/memory/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), 401);
    let st = c
        .get(format!("{url}/v1/memory/status"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(st.status(), 200);
    let stv: Value = st.json().await.unwrap();
    assert_eq!(stv["status"], "success");
    assert_eq!(stv["data"]["backend"], "file_first");

    // stats and index/rebuild
    let (_, stats) = post(
        &c,
        &format!("{url}/v1/memory/stats"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id": "t", "workspace_id": "w"}),
    )
    .await;
    assert_eq!(stats["data"]["stm"]["count"], 1);
    let (s, rb) = post(
        &c,
        &format!("{url}/v1/memory/index/rebuild"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({"tenant_id": "t", "workspace_id": "w"}),
    )
    .await;
    std::env::remove_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED");
    assert_eq!(s, 200, "{rb}");
    assert_eq!(rb["data"]["status"], "success");

    // Service-key callers must stay in their request body's tenant_id (not a
    // collapsed literal "service" tenant) while actor identity stays server-derived.
    for (tenant, content) in [
        ("tenant_alpha", "alpha_fact_canary"),
        ("tenant_beta", "beta_fact_canary"),
    ] {
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({
                "tenant_id": tenant, "workspace_id": "w", "tier": "semantic", "scope": "project",
                "content": content
            }),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        let path = body["data"]["path"].as_str().unwrap();
        assert!(path.ends_with(".md"));
        let (s, doc) = post(
            &c,
            &format!("{url}/v1/memory/get"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id": tenant, "workspace_id": "w", "path": path}),
        )
        .await;
        assert_eq!(s, 200, "{doc}");
        let text = doc["data"]["content"].as_str().unwrap();
        assert!(
            text.contains(&format!("\"tenant_id\":\"{tenant}\"")),
            "{text}"
        );
        assert!(!text.contains("\"tenant_id\":\"service\""), "{text}");
    }
    for (tenant, present, absent) in [
        ("tenant_alpha", "alpha_fact_canary", "beta_fact_canary"),
        ("tenant_beta", "beta_fact_canary", "alpha_fact_canary"),
    ] {
        let (s, res) = post(
            &c,
            &format!("{url}/v1/memory/search"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id": tenant, "workspace_id": "w", "query": "fact_canary"}),
        )
        .await;
        assert_eq!(s, 200, "{res}");
        let snippets: Vec<&str> = res["data"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["snippet"].as_str())
            .collect();
        assert!(
            snippets.iter().any(|s| s.contains(present)),
            "{tenant}: {res}"
        );
        assert!(
            !snippets.iter().any(|s| s.contains(absent)),
            "cross-tenant leak for {tenant}: {res}"
        );
    }
}

#[tokio::test]
async fn context_endpoint_call_count_and_stale_search_via_http() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();
    let token = make_token("alice", "tenantA", 3600);

    // Write preference and semantic, overwrite semantic via separate path to test line slicing
    post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "lang", "value": "zh"}),
    )
    .await;
    let (s, w) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&token),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "旧版代号 alpha_old_project"}),
    )
    .await;
    assert_eq!(s, 200);
    let p = w["data"]["path"].as_str().unwrap().to_string();
    let start_line = w["data"]["line_start"].as_i64().unwrap();

    // get returns exact lines starting at start_line
    let (s, g) = post(
        &c,
        &format!("{url}/v1/memory/get"),
        Some(&token),
        None,
        Some("w1"),
        &json!({"path": p, "start_line": start_line, "max_lines": 1}),
    )
    .await;
    assert_eq!(s, 200);
    assert!(g["data"]["content"]
        .as_str()
        .unwrap()
        .starts_with("<!-- am:entry "));

    // Build context with JWT -> single system message envelope, backend_calls <= 4
    let (s, ctx) = post(
        &c,
        &format!("{url}/v1/memory/context"),
        Some(&token),
        None,
        Some("w1"),
        &json!({
            "query": "lang", "conversation_id": "c1", "top_k": 5
        }),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(ctx["status"], "success");
    assert!(ctx["data"]["backend_calls"].as_u64().unwrap() <= 4);
    assert_eq!(ctx["data"]["messages"][0]["role"], "system");
    assert!(ctx["data"]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .contains("## User Preferences"));
}

#[tokio::test]
async fn byrag_backend_context_endpoint_makes_at_most_four_upstream_http_calls() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let count = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));
    let t2 = total.clone();
    let mock_all = Router::new()
        .route(
            "/v1/memory/read",
            axum::routing::post(move || {
                let t = t2.clone();
                async move {
                    t.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"status": "success", "data": {"k": "v"}}))
                }
            }),
        )
        .route(
            "/v1/memory/search",
            axum::routing::post(move || {
                let c = count.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    axum::Json(json!({"status": "success", "data": {"hits": []}}))
                }
            }),
        );
    let l2 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let a2 = l2.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(l2, mock_all).await.unwrap();
    });

    let client = reqwest::Client::builder().build().unwrap();
    let byrag = amf_memory_core::ByragHttpBackend::new(
        client,
        format!("http://{a2}"),
        Some(SERVICE_KEY.into()),
        std::time::Duration::from_millis(500),
        0,
        false,
        false,
    )
    .unwrap();
    let mut cfg = base_config();
    cfg.portal_config_path = Some(std::path::PathBuf::from("/nonexistent"));
    // Admin JWT in admin tenant bypasses workspace registry and enforces actor_user_id
    let token = make_token("root", "admin", 3600);

    // Use AppState with Byrag handle directly
    let bhandle = amf_memory_core::MemoryBackendHandle::Byrag(Arc::new(byrag));
    let state = AppState::new(bhandle, cfg);
    let app = build_router(state);
    let s_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let s_addr = s_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(s_listener, app).await.unwrap();
    });

    let c = reqwest::Client::new();
    let (s, body) = post(
        &c,
        &format!("http://{s_addr}/v1/memory/context"),
        Some(&token),
        None,
        Some("w1"),
        &json!({
            "query": "hello", "user_id": "u1", "conversation_id": "c1"
        }),
    )
    .await;
    assert_eq!(s, 200);
    assert!(body["data"]["backend_calls"].as_u64().unwrap() <= 4);
    let http_hits = total.load(Ordering::SeqCst);
    assert!(
        (1..=4).contains(&http_hits),
        "upstream HTTP calls must be <=4, got {http_hits}"
    );
}

#[tokio::test]
async fn p0_client_actor_elevation_is_rejected_and_gateway_scope_overrides_derived_fields() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();
    let alice = make_token("alice", "tenantA", 3600);
    let admin = make_token_with_role("root", "admin", 3600, Some("admin"));

    for role in ["service", "admin", "system", "SERVICE"] {
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": "semantic", "content": "x", "actor_role": role}),
        )
        .await;
        assert_eq!(s, 403, "client actor_role={role} must be rejected: {body}");
    }

    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id": "t", "workspace_id": "w", "tier": "semantic", "scope": "project", "content": "x",
            "actor_role": "service", "actor_user_id": "admin",
            "tenant_id": "spoofed"
        }),
    )
    .await;
    assert_eq!(
        s, 200,
        "trusted service-key path must accept explicit internal actor_role=service: {body}"
    );

    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id": "t", "workspace_id": "w", "tier": "semantic", "scope": "project", "content": "x",
            "actor_user_id": "alice", "actor_role": "user"
        }),
    )
    .await;
    assert_eq!(
        s, 200,
        "trusted service-key path must allow body actor_user_id with role clamped to user: {body}"
    );

    // Gateway scope always overrides derived tenant/workspace/actor fields.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "tier": "semantic", "content": "scope check",
            "tenant_id": "spoofed", "workspace_id": "spoofed",
            "actor_role": "user"
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let path = body["data"]["path"].as_str().unwrap().to_string();
    let (s, read_body) = post(
        &c,
        &format!("{url}/v1/memory/get"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"path": path}),
    )
    .await;
    assert_eq!(s, 200, "{read_body}");
    let content = read_body["data"]["content"].as_str().unwrap();
    assert!(content.contains("\"tenant_id\":\"tenantA\""), "{content}");
    assert!(content.contains("\"workspace_id\":\"w1\""), "{content}");
    assert!(
        !content.contains("spoofed"),
        "derived fields leaked: {content}"
    );
    assert!(!content.contains("\"actor_role\":\"service\""), "{content}");

    // Explicitly permitted privileged role is still server-derived for the actor identity.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&admin),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "admin role context", "actor_role": "service"}),
    )
    .await;
    assert_eq!(s, 403, "no caller may claim actor_role=service: {body}");
}

#[tokio::test]
async fn p0_jwt_non_admin_and_retrieve_enforce_private_actor_boundary() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();
    let alice = make_token("alice", "tenantA", 3600);
    let bob = make_token("bob", "tenantA", 3600);

    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "key": "private_theme", "value": "secret"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");

    // Bob cannot read Alice's private tier via read, retrieve, or context.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        Some(&bob),
        None,
        Some("w1"),
        &json!({"tier": "preferences", "user_id": "alice", "key": "private_theme"}),
    )
    .await;
    assert_eq!(s, 403, "{body}");

    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/retrieve"),
        Some(&bob),
        None,
        Some("w1"),
        &json!({
            "actor_user_id": "alice", "actor_role": "admin",
            "queries": [{
                "name": "prefs", "kind": "read", "tier": "preferences",
                "user_id": "alice", "key": "private_theme"
            }]
        }),
    )
    .await;
    assert_eq!(s, 403, "retrieve must reject elevated actor fields: {body}");

    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/retrieve"),
        Some(&bob),
        None,
        Some("w1"),
        &json!({
            "queries": [{
                "name": "prefs", "kind": "read", "tier": "preferences",
                "user_id": "alice", "key": "private_theme"
            }]
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let prefs = &body["data"]["results"][0]["data"];
    assert_ne!(
        prefs["private_theme"],
        json!("secret"),
        "private leak: {body}"
    );

    // Unauthenticated retrieve is rejected instead of returning 200 {}.
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/retrieve"),
        None,
        None,
        Some("w1"),
        &json!({"queries": []}),
    )
    .await;
    assert_eq!(s, 401);

    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/context"),
        Some(&bob),
        None,
        Some("w1"),
        &json!({"query": "private_theme", "user_id": "alice", "actor_role": "service"}),
    )
    .await;
    assert_eq!(s, 403, "context must reject actor_role elevation: {body}");
}

#[tokio::test]
async fn p0_all_routes_require_auth_and_propagate_401_403() {
    let (url, _dir) = spawn_server(base_config()).await;
    let c = reqwest::Client::new();

    let get_paths = ["/v1/memory/status"];
    for path in get_paths {
        let (s, body) = get(&c, &format!("{url}{path}"), None, None, None).await;
        assert_eq!(s, 401, "{path} must require auth: {body}");
        let (s, body) = get(&c, &format!("{url}{path}"), None, Some("wrong-key"), None).await;
        assert_eq!(s, 401, "{path} must reject bad key: {body}");
        assert_ne!(body, json!({}), "{path} must not fail open as 200 {{}}");
        let (s, _) = get(&c, &format!("{url}{path}"), None, Some(SERVICE_KEY), None).await;
        assert_eq!(s, 200, "{path} with valid service key");
    }
    // Public /readyz (Python core_routes.py:493) is unauthenticated: returns 200 or 503, never 401.
    {
        let (s, body) = get(&c, &format!("{url}/readyz"), None, None, None).await;
        assert!(s == 200 || s == 503, "/readyz must be public: {s} {body}");
        let (s, _) = get(&c, &format!("{url}/readyz"), None, Some("wrong-key"), None).await;
        assert_ne!(s, 401, "/readyz must not require auth: {s}");
    }

    let post_paths = [
        "/v1/memory/write",
        "/v1/memory/search",
        "/v1/memory/read",
        "/v1/memory/get",
        "/v1/memory/stats",
        "/v1/memory/index/rebuild",
        "/v1/memory/retrieve",
        "/v1/memory/delete",
        "/v1/memory/context",
        "/v1/memory/build_context",
    ];
    for path in post_paths {
        let (s, body) = post(&c, &format!("{url}{path}"), None, None, None, &json!({})).await;
        assert_eq!(s, 401, "{path} must require auth: {body}");
        let (s, body) = post(
            &c,
            &format!("{url}{path}"),
            None,
            Some("wrong-key"),
            None,
            &json!({}),
        )
        .await;
        assert_eq!(s, 401, "{path} must reject bad key: {body}");
        assert_ne!(body, json!({}), "{path} must not fail open as 200 {{}}");
    }

    let token = make_token("alice", "tenantA", 3600);
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&token),
        None,
        Some("w_unregistered"),
        &json!({"tier": "semantic", "content": "x"}),
    )
    .await;
    assert_eq!(s, 403, "{body}");
}

#[tokio::test]
async fn p0_upstream_401_403_and_health_readyz_degraded_semantics_propagate() {
    for code in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let app = Router::new()
            .route(
                "/v1/memory/write",
                axum_post(
                    move || async move { (code, Json(json!({"detail": "upstream denied"}))) },
                ),
            )
            .route(
                "/v1/memory/status",
                axum_get(move || async move { (code, Json(json!({"detail": "upstream denied"}))) }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut cfg = base_config();
        cfg.default_memory_service_url = upstream_url.clone();
        cfg.memory_url_allowlist = vec![upstream_url.clone()];
        cfg.portal_config_path = Some(std::path::PathBuf::from("/nonexistent"));
        // Admin JWT bypasses portal workspace membership registry.
        let token = make_token_with_role("root", "admin", 3600, Some("admin"));
        let state = AppState {
            upstream: Some(amf_api::GatewayUpstream::Http {
                client: reqwest::Client::new(),
                base_url: upstream_url,
                service_key: Some(SERVICE_KEY.into()),
                timeout: std::time::Duration::from_secs(2),
            }),
            ..AppState::new(
                amf_memory_core::MemoryBackendHandle::Local(Arc::new(
                    LocalFileBackend::new(LocalConfig {
                        file_root: tempfile::tempdir().unwrap().path().to_path_buf(),
                        rebuild_enabled: true,
                        neo4j_url: None,
                    })
                    .unwrap(),
                )),
                cfg,
            )
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let router = build_router(state);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let c = reqwest::Client::new();

        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            Some(&token),
            None,
            Some("w1"),
            &json!({"tier": "semantic", "content": "x"}),
        )
        .await;
        assert_eq!(s, code.as_u16(), "upstream {code} must propagate: {body}");
        assert_eq!(body["detail"], "upstream denied");
    }

    // health/readyz report upstream degraded explicitly and return 503 when BY_RAG is down.
    let bad_upstream = Router::new().route(
        "/v1/memory/status",
        axum_get(|| async {
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"detail": "down"})),
            )
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, bad_upstream).await.unwrap() });
    let byrag = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            upstream_url,
            Some(SERVICE_KEY.into()),
            std::time::Duration::from_millis(400),
            0,
            false,
            false,
        )
        .unwrap(),
    );
    let state = AppState::new(
        amf_memory_core::MemoryBackendHandle::Byrag(byrag),
        base_config(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let router = build_router(state);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let c = reqwest::Client::new();

    let (s, body) = get(&c, &format!("{url}/health"), None, Some(SERVICE_KEY), None).await;
    assert_eq!(s, 503, "degraded health must not be 200: {body}");
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["degraded"], true);
    let (s, body) = get(&c, &format!("{url}/readyz"), None, Some(SERVICE_KEY), None).await;
    assert_eq!(s, 503, "not-ready must return 503: {body}");
    assert_eq!(body["detail"]["ok"], json!(false));
    for dep in ["redis", "neo4j", "embedding", "memory"] {
        assert_eq!(
            body["detail"]["dependencies"][dep]["ok"],
            json!(false),
            "{body}"
        );
    }
}

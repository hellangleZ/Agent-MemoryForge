//! 3-tier canonical JSON memory contract tests at the `amf-api` boundary:
//! - removed `wm`/`graph` tiers return HTTP 422 ("Unsupported tier: ...") for service-key and JWT
//!   callers on write/read/search/retrieve (and `target: "wm"` on write), for both local dispatch
//!   and gateway-proxy (HTTP upstream) modes;
//! - `/context` response `data` exposes `stable_prefix` and `dynamic_context` alongside the
//!   existing envelope fields;
//! - gateway-proxy mode forwards the canonical 3-tier fields verbatim (`data` incl. `json` alias,
//!   timestamps, `supersedes`, `auto_supersede`, bitemporal filters, `entity`/`relation`,
//!   per-query retrieve fields) without dropping or leaking them;
//! - JWT writes forward canonical fields while server-deriving `actor_user_id`/`actor_role`
//!   (no privilege escalation).

use amf_api::{
    build_router, ApiConfig, AppState, AuthMode, GatewayParityConfig, GatewayUpstream, JwtConfig,
};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use axum::{http::StatusCode, routing::any, Json, Router};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

const SECRET: &str = "test-jwt-secret-value-0123456789";
const SERVICE_KEY: &str = "service-key-123";

fn make_token(sub: &str, tenant: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "sub": sub, "tenant_id": tenant, "role": "user", "aud": "portal",
        "iat": now, "exp": now + 3600, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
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

fn seed_portal_config(dir: &std::path::Path) -> std::path::PathBuf {
    let cfg = json!({
        "workspaces": {
            "t": {"w": {"owner": "alice"}, "w1": {"owner": "alice"}},
            "tenantA": {"w1": {"owner": "alice"}, "w": {"owner": "alice"}}
        },
        "workspace_members": {
            "t": {"w": [{"user_id": "alice", "role": "owner"}], "w1": [{"user_id": "alice", "role": "owner"}]},
            "tenantA": {"w1": [{"user_id": "alice", "role": "owner"}, {"user_id": "bob", "role": "owner"}], "w": [{"user_id": "alice", "role": "owner"}]}
        }
    });
    let p = dir.join("portal_config.json");
    std::fs::write(&p, cfg.to_string()).unwrap();
    p
}

async fn spawn_local(mut config: ApiConfig) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    config.portal_config_path = Some(seed_portal_config(dir.path()));
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let state = AppState::new(MemoryBackendHandle::Local(backend), config);
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), dir)
}

#[derive(Debug, Clone)]
struct Captured {
    path: String,
    body: Value,
}

struct MockUpstream {
    url: String,
    captured: Arc<Mutex<Vec<Captured>>>,
    hits: Arc<AtomicUsize>,
}

async fn spawn_mock_upstream() -> MockUpstream {
    let captured: Arc<Mutex<Vec<Captured>>> = Arc::new(Mutex::new(Vec::new()));
    let hits = Arc::new(AtomicUsize::new(0));
    let state = (captured.clone(), hits.clone());
    type CaptureTuple = (Arc<Mutex<Vec<Captured>>>, Arc<AtomicUsize>);
    let handler = |axum::extract::State((cap, hits)): axum::extract::State<CaptureTuple>,
                   req: axum::extract::Request| async move {
        hits.fetch_add(1, Ordering::SeqCst);
        let path = req.uri().path().to_string();
        let bytes = axum::body::to_bytes(req.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap_or_default();
        let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        cap.lock().unwrap().push(Captured {
            path: path.clone(),
            body: body.clone(),
        });
        let data = if path == "/v1/memory/context" {
            json!({
                "messages": [{"role": "system", "content": "ctx"}],
                "content": "ctx",
                "backend_calls": 1,
                "prefix_stable": true,
                "prompt_chars": 3,
                "degraded": false,
                "state": "ok",
                "stable_prefix": "## User Preferences\n- theme: dark",
                "dynamic_context": "## Relevant Semantic Facts\n- fact"
            })
        } else if path == "/v1/memory/retrieve" {
            json!({"results": [{"name": "q1", "ok": true, "data": {"k": "v"}}], "backend_calls": 1})
        } else {
            json!({"ok": true, "path": path, "echo": body})
        };
        (
            StatusCode::OK,
            Json(json!({"status": "success", "data": data})),
        )
    };
    let app = Router::new()
        .route("/v1/memory/{*rest}", any(handler))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    MockUpstream {
        url: format!("http://{addr}"),
        captured,
        hits,
    }
}

async fn spawn_proxy(upstream_url: &str) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = seed_portal_config(dir.path());
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let mut config = base_config();
    config.portal_config_path = Some(cfg_path);
    let mut state = AppState::new(MemoryBackendHandle::Local(backend), config);
    state.upstream = Some(GatewayUpstream::Http {
        client: reqwest::Client::new(),
        base_url: upstream_url.to_string(),
        service_key: Some("upstream-key".into()),
        timeout: Duration::from_secs(5),
    });
    let app = build_router(state);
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

#[tokio::test]
async fn removed_wm_and_graph_tiers_return_422_for_service_key_and_jwt_local_mode() {
    let (url, _dir) = spawn_local(base_config()).await;
    let c = reqwest::Client::new();
    let alice = make_token("alice", "tenantA");
    let bob_admin = make_token("bob", "tenantA"); // Default role is "user".

    for removed in ["wm", "graph", " WM ", "Graph"] {
        let expected = format!("Unsupported tier: {}", removed.trim().to_lowercase());

        // /write: service-key and JWT (bob is not admin, but the tier check runs before scoping).
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","tier":removed,"scope":"project","content":"x"}),
        )
        .await;
        assert_eq!(s, 422, "service-key write tier={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));

        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": removed, "content": "x"}),
        )
        .await;
        assert_eq!(s, 422, "jwt write tier={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));

        // target: "wm"/"graph" on write -> 422.
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": "semantic", "content": "x", "target": removed}),
        )
        .await;
        assert_eq!(s, 422, "jwt target={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"x","target":removed}),
        )
        .await;
        assert_eq!(s, 422, "service-key target={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));

        // /read: service-key and JWT.
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/read"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","tier":removed,"user_id":"alice"}),
        )
        .await;
        assert_eq!(s, 422, "service-key read tier={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));

        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/read"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": removed, "user_id": "alice"}),
        )
        .await;
        assert_eq!(s, 422, "jwt read tier={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));

        // /search: tiers containing the removed tier, service-key and JWT.
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/search"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","query":"x","tiers":["semantic", removed]}),
        )
        .await;
        assert_eq!(s, 422, "service-key search tiers=[{removed:?}]: {body}");
        assert_eq!(body["detail"], json!(expected));

        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/search"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"query": "x", "tiers": [removed]}),
        )
        .await;
        assert_eq!(s, 422, "jwt search tiers=[{removed:?}]: {body}");
        assert_eq!(body["detail"], json!(expected));

        // /retrieve: queries[].tier containing a removed tier.
        let (s, body) = post(
            &c,
            &format!("{url}/v1/memory/retrieve"),
            None,
            Some(SERVICE_KEY),
            None,
            &json!({"tenant_id":"t","workspace_id":"w","queries":[{"name":"q1","kind":"read","tier":removed}]}),
        )
        .await;
        assert_eq!(s, 422, "service-key retrieve tier={removed:?}: {body}");
        assert_eq!(body["detail"], json!(expected));
    }

    // `task_id` extra field and canonical `data` payload are accepted on write (200).
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project",
            "content":"service task-tagged fact","task_id":"task-extra-1"
        }),
    )
    .await;
    assert_eq!(s, 200, "task_id extra accepted: {body}");

    // JWT write with task_id accepted too.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier":"semantic","content":"jwt task-tagged fact","task_id":"task-2"}),
    )
    .await;
    assert_eq!(s, 200, "jwt task_id accepted: {body}");

    // Sanity: bob_admin token still works for a canonical tier (not removed).
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&bob_admin),
        None,
        Some("w1"),
        &json!({"tier":"semantic","content":"bob canonical fact"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["status"], "success");
}

#[tokio::test]
async fn removed_tiers_422_before_proxy_without_contacting_upstream() {
    let mock = spawn_mock_upstream().await;
    let (url, _dir) = spawn_proxy(&mock.url).await;
    let c = reqwest::Client::new();
    let alice = make_token("alice", "tenantA");

    for (path, body) in [
        (
            "/v1/memory/write",
            json!({"tenant_id":"t","workspace_id":"w","tier":"wm","scope":"project","content":"x"}),
        ),
        (
            "/v1/memory/read",
            json!({"tenant_id":"t","workspace_id":"w","tier":"graph"}),
        ),
        (
            "/v1/memory/search",
            json!({"tenant_id":"t","workspace_id":"w","query":"x","tiers":["wm"]}),
        ),
        (
            "/v1/memory/write",
            json!({"tier":"semantic","content":"x","target":"wm"}),
        ),
    ] {
        let (s, resp) = post(
            &c,
            &format!("{url}{path}"),
            None,
            Some(SERVICE_KEY),
            None,
            &body,
        )
        .await;
        assert_eq!(s, 422, "{path} {body}: {resp}");
        assert!(resp["detail"]
            .as_str()
            .unwrap()
            .starts_with("Unsupported tier: "));
    }
    // JWT path also rejected before forwarding.
    let (s, resp) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier":"wm","content":"x"}),
    )
    .await;
    assert_eq!(s, 422, "{resp}");
    assert_eq!(resp["detail"], json!("Unsupported tier: wm"));
    assert_eq!(
        mock.hits.load(Ordering::SeqCst),
        0,
        "removed tiers must be rejected before proxying upstream"
    );
}

#[tokio::test]
async fn context_response_data_includes_stable_prefix_and_dynamic_context() {
    // Local backend (foundation context returns empty strings; W3 returns populated blocks).
    let (url, _dir) = spawn_local(base_config()).await;
    let c = reqwest::Client::new();
    let alice = make_token("alice", "tenantA");
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/context"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"query": "theme", "conversation_id": "c1", "top_k": 5}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let data = body["data"].as_object().expect("data object");
    for k in ["stable_prefix", "dynamic_context"] {
        assert!(
            data.get(k).and_then(Value::as_str).is_some(),
            "context data must include string {k}: {body}"
        );
    }
    for k in [
        "messages",
        "content",
        "prefix_stable",
        "state",
        "backend_calls",
        "prompt_chars",
        "degraded",
    ] {
        assert!(data.contains_key(k), "context data must keep {k}: {body}");
    }
    assert!(body["data"]["messages"].is_array());
    assert!(body["data"]["content"].is_string());

    // /build_context alias returns the same fields.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/build_context"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"query": "theme"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert!(body["data"]
        .get("stable_prefix")
        .and_then(Value::as_str)
        .is_some());
    assert!(body["data"]
        .get("dynamic_context")
        .and_then(Value::as_str)
        .is_some());
    // Blank/omitted conversation_id does not 422 context.
    assert_eq!(body["status"], "success");
}

#[tokio::test]
async fn service_key_proxy_forwards_canonical_three_tier_fields_verbatim() {
    let mock = spawn_mock_upstream().await;
    let (url, _dir) = spawn_proxy(&mock.url).await;
    let c = reqwest::Client::new();

    // --- /write with `data` (object, semantic constraint) + timestamps + supersedes ---
    let write_data = json!({
        "text": "billing SLA is T+1", "category": "constraint", "tags": ["sla"],
        "importance": 0.8,
        "relationship": {"subject": "billing", "relation": "hosted_in", "object": "eu-west"}
    });
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","tier":"semantic","scope":"project","content":"billing SLA is T+1",
            "data": write_data,
            "occurred_at": "2027-01-01T10:00:00Z",
            "valid_from": 1700000000,
            "valid_until": "2028-01-01T00:00:00Z",
            "expires_at": 1893456000,
            "supersedes": ["entry-old-1"],
            "auto_supersede": true,
            "key": "sla", "value": {"days": 1}, "ttl_s": 3600
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/write");
        assert_eq!(
            last.body["data"], write_data,
            "data must be forwarded: {}",
            last.body
        );
        assert_eq!(last.body["occurred_at"], json!("2027-01-01T10:00:00Z"));
        assert_eq!(last.body["valid_from"], json!(1700000000));
        assert_eq!(last.body["valid_until"], json!("2028-01-01T00:00:00Z"));
        assert_eq!(last.body["expires_at"], json!(1893456000));
        assert_eq!(last.body["supersedes"], json!(["entry-old-1"]));
        assert_eq!(last.body["auto_supersede"], json!(true));
        assert_eq!(last.body["key"], json!("sla"));
        assert_eq!(last.body["value"], json!({"days": 1}));
        assert_eq!(last.body["ttl_s"], json!(3600));
        assert_eq!(last.body["metadata"]["ttl_s"], json!(3600));
    }

    // --- /write using the `json` alias for `data` (preferences key->native JSON value) ---
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","tier":"preferences","scope":"user","content":"theme: dark",
            "json": {"key": "theme", "value": {"mode": "dark"}},
            "user_id": "alice"
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/write");
        assert_eq!(
            last.body["json"],
            json!({"key": "theme", "value": {"mode": "dark"}}),
            "json alias must survive projection: {}",
            last.body
        );
        // Top-level user_id stripped, mirrored into metadata.user_id (app.py parity).
        assert!(last.body.get("user_id").is_none(), "{}", last.body);
        assert_eq!(last.body["metadata"]["user_id"], json!("alice"));
    }

    // --- /write stm chunk (summary/covers_from_turn/covers_to_turn) with epoch occurred_at ---
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","tier":"stm","scope":"user","content":"chunk summary",
            "conversation_id":"conv-1","user_id":"alice",
            "summary": "chunk summary", "covers_from_turn": 1, "covers_to_turn": 4,
            "occurred_at": 1700000000, "occurred_from": 1699999900, "occurred_to": 1700000000
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.body["summary"], json!("chunk summary"));
        assert_eq!(last.body["covers_from_turn"], json!(1));
        assert_eq!(last.body["covers_to_turn"], json!(4));
        assert_eq!(last.body["occurred_at"], json!(1700000000));
        assert_eq!(last.body["occurred_from"], json!(1699999900));
        assert_eq!(last.body["occurred_to"], json!(1700000000));
        assert_eq!(last.body["conversation_id"], json!("conv-1"));
        assert_eq!(last.body["metadata"]["conversation_id"], json!("conv-1"));
    }

    // --- /read forwards exclude_recent_turns / as_of / valid_at / include_superseded ---
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","tier":"stm","conversation_id":"conv-1","user_id":"alice",
            "exclude_recent_turns": 3, "as_of": "2027-01-01T00:00:00Z", "valid_at": 1700000000,
            "include_superseded": true
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/read");
        assert_eq!(last.body["exclude_recent_turns"], json!(3));
        assert_eq!(last.body["as_of"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(last.body["valid_at"], json!(1700000000));
        assert_eq!(last.body["include_superseded"], json!(true));
        assert_eq!(last.body["tier"], json!("stm"));
    }

    // --- /search forwards entity / relation / as_of / valid_at / include_superseded ---
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","query":"billing",
            "tiers": ["semantic"], "entity": "billing", "relation": "hosted_in",
            "as_of": 1700000000, "valid_at": "2027-01-01T00:00:00Z", "include_superseded": true
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/search");
        assert_eq!(last.body["entity"], json!("billing"));
        assert_eq!(last.body["relation"], json!("hosted_in"));
        assert_eq!(last.body["as_of"], json!(1700000000));
        assert_eq!(last.body["valid_at"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(last.body["include_superseded"], json!(true));
        assert_eq!(last.body["tiers"], json!(["semantic"]));
    }

    // --- /retrieve forwards per-query 3-tier fields verbatim inside queries[] ---
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/retrieve"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","timeout_ms": 5000,
            "queries": [
                {"name":"stm_chunk","kind":"read","tier":"stm","conversation_id":"conv-1","user_id":"alice",
                 "exclude_recent_turns": 2, "as_of":"2027-01-01T00:00:00Z", "valid_at": 1700000000, "include_superseded": true},
                {"name":"rel","kind":"search","query":"billing","tiers":["semantic"],
                 "entity":"billing","relation":"hosted_in","as_of": 1700000000, "extra_query_param": "keep-me"}
            ]
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/retrieve");
        let qs = last.body["queries"].as_array().unwrap();
        assert_eq!(qs.len(), 2);
        assert_eq!(qs[0]["exclude_recent_turns"], json!(2));
        assert_eq!(qs[0]["as_of"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(qs[0]["valid_at"], json!(1700000000));
        assert_eq!(qs[0]["include_superseded"], json!(true));
        assert_eq!(qs[1]["entity"], json!("billing"));
        assert_eq!(qs[1]["relation"], json!("hosted_in"));
        assert_eq!(qs[1]["as_of"], json!(1700000000));
        assert_eq!(qs[1]["extra_query_param"], json!("keep-me"));
        assert_eq!(last.body["timeout_ms"], json!(5000));
        // Envelope must NOT gain per-query fields.
        assert!(last.body.get("as_of").is_none());
        assert!(last.body.get("exclude_recent_turns").is_none());
    }

    // --- /context forwards 3-tier fields and response includes stable_prefix/dynamic_context ---
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/context"),
        None,
        Some(SERVICE_KEY),
        None,
        &json!({
            "tenant_id":"t","workspace_id":"w","query":"theme",
            "exclude_recent_turns": 1, "as_of": 1700000000, "valid_at": "2027-01-01T00:00:00Z",
            "include_superseded": true
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        body["data"]["stable_prefix"],
        json!("## User Preferences\n- theme: dark")
    );
    assert_eq!(
        body["data"]["dynamic_context"],
        json!("## Relevant Semantic Facts\n- fact")
    );
    assert_eq!(body["data"]["state"], json!("ok"));
    assert_eq!(body["data"]["prefix_stable"], json!(true));
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/context");
        assert_eq!(last.body["exclude_recent_turns"], json!(1));
        assert_eq!(last.body["as_of"], json!(1700000000));
        assert_eq!(last.body["valid_at"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(last.body["include_superseded"], json!(true));
    }
}

#[tokio::test]
async fn jwt_proxy_forwards_canonical_fields_without_actor_privilege_escalation() {
    let mock = spawn_mock_upstream().await;
    let (url, _dir) = spawn_proxy(&mock.url).await;
    let c = reqwest::Client::new();
    let alice = make_token("alice", "tenantA");

    // Non-privileged JWT user supplies canonical `data`, key/value, occurred_at and attempts to
    // spoof privileged actor fields.
    let data = json!({"text": "billing SLA is T+1", "category": "constraint", "tags": ["sla"], "importance": 0.7});
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "tier": "semantic", "scope": "project", "content": "billing SLA is T+1",
            "data": data,
            "occurred_at": "2027-01-01T10:00:00Z",
            "valid_from": 1700000000, "valid_until": "2028-01-01T00:00:00Z",
            "expires_at": 1893456000,
            "supersedes": ["entry-old-1"], "auto_supersede": true,
            "tenant_id": "evil-tenant", "workspace_id": "evil-ws"
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/write");
        assert_eq!(
            last.body["data"], data,
            "JWT write must forward `data`: {}",
            last.body
        );
        assert_eq!(last.body["occurred_at"], json!("2027-01-01T10:00:00Z"));
        assert_eq!(last.body["valid_from"], json!(1700000000));
        assert_eq!(last.body["valid_until"], json!("2028-01-01T00:00:00Z"));
        assert_eq!(last.body["expires_at"], json!(1893456000));
        assert_eq!(last.body["supersedes"], json!(["entry-old-1"]));
        assert_eq!(last.body["auto_supersede"], json!(true));
        // Server-derived identity, never the spoofed values.
        assert_eq!(last.body["actor_user_id"], json!("alice"));
        assert_eq!(last.body["actor_role"], json!("user"));
        assert_eq!(last.body["tenant_id"], json!("tenantA"));
        assert_eq!(last.body["workspace_id"], json!("w1"));
    }

    // Client-supplied actor_user_id different from JWT sub is rejected with 403.
    {
        let (s_actor, body_actor) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": "semantic", "content": "x", "actor_user_id": "admin"}),
        )
        .await;
        assert_eq!(s_actor, 403, "{body_actor}");
    }

    // Explicit privileged actor_role claim from JWT client is rejected with 403 by anti-spoofing.
    {
        let (s_role, body_role) = post(
            &c,
            &format!("{url}/v1/memory/write"),
            Some(&alice),
            None,
            Some("w1"),
            &json!({"tier": "semantic", "content": "x", "actor_role": "admin"}),
        )
        .await;
        assert_eq!(s_role, 403, "{body_role}");
    }

    // JWT preferences write with top-level key/value + user_id (own sub) forwards them and
    // mirrors user_id into metadata for private owner resolution.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "tier": "preferences", "key": "theme", "value": {"mode": "dark"},
            "valid_from": "2027-01-01T00:00:00Z"
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/write");
        assert_eq!(last.body["key"], json!("theme"));
        assert_eq!(last.body["value"], json!({"mode": "dark"}));
        assert_eq!(last.body["valid_from"], json!("2027-01-01T00:00:00Z"));
        // JWT private owner is mirrored into metadata.user_id (top-level user_id optional).
        assert_eq!(last.body["metadata"]["user_id"], json!("alice"));
        assert_eq!(last.body["metadata"]["key"], json!("theme"));
        assert_eq!(last.body["metadata"]["value"], json!({"mode": "dark"}));
        assert_eq!(last.body["actor_user_id"], json!("alice"));
        assert_eq!(last.body["actor_role"], json!("user"));
    }

    // JWT read/search forward bitemporal + entity/relation fields and scope server-side.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/read"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"tier": "stm", "conversation_id": "conv-1", "exclude_recent_turns": 2, "as_of": "2027-01-01T00:00:00Z", "valid_at": 1700000000, "include_superseded": true}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"query": "billing", "entity": "billing", "relation": "hosted_in", "as_of": 1700000000, "valid_at": "2027-01-01T00:00:00Z", "include_superseded": true}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let read = cap
            .iter()
            .rev()
            .find(|c| c.path == "/v1/memory/read")
            .unwrap();
        assert_eq!(read.body["exclude_recent_turns"], json!(2));
        assert_eq!(read.body["as_of"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(read.body["valid_at"], json!(1700000000));
        assert_eq!(read.body["include_superseded"], json!(true));
        assert_eq!(read.body["actor_user_id"], json!("alice"));
        assert_eq!(read.body["actor_role"], json!("user"));
        assert_eq!(read.body["workspace_id"], json!("w1"));
        let search = cap
            .iter()
            .rev()
            .find(|c| c.path == "/v1/memory/search")
            .unwrap();
        assert_eq!(search.body["entity"], json!("billing"));
        assert_eq!(search.body["relation"], json!("hosted_in"));
        assert_eq!(search.body["as_of"], json!(1700000000));
        assert_eq!(search.body["valid_at"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(search.body["include_superseded"], json!(true));
        assert_eq!(search.body["actor_user_id"], json!("alice"));
        assert_eq!(search.body["actor_role"], json!("user"));
    }

    // JWT retrieve per-query 3-tier fields survive apply_gateway_scope.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/retrieve"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "queries": [{"name":"q","kind":"read","tier":"stm","conversation_id":"conv-1",
                         "exclude_recent_turns": 2, "as_of": 1700000000, "valid_at": "2027-01-01T00:00:00Z",
                         "include_superseded": true}]
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/retrieve");
        let q = &last.body["queries"][0];
        assert_eq!(q["exclude_recent_turns"], json!(2));
        assert_eq!(q["as_of"], json!(1700000000));
        assert_eq!(q["valid_at"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(q["include_superseded"], json!(true));
        assert_eq!(last.body["actor_user_id"], json!("alice"));
        assert_eq!(last.body["actor_role"], json!("user"));
    }
}

/// Portal `/portal/v1/memory/read` must forward the 3-tier canonical read fields to the memory
/// service while keeping owner-injection security for private tiers (`preferences`, `stm` only).
#[tokio::test]
async fn portal_memory_read_forwards_canonical_fields_and_preserves_private_scope() {
    use amf_portal::{portal_router, PortalState};
    use amf_store::{
        AuthStore, FileConfigStore, InMemoryAuthStore, InMemoryConversationStore, InMemoryObsStore,
        SqliteUsageStore,
    };

    let mock = spawn_mock_upstream().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("portal_config.json");
    let auth = Arc::new(InMemoryAuthStore::new());
    auth.create_user("member", "MemberPass123!", "t1", Some("user"))
        .await
        .unwrap();
    let config = Arc::new(FileConfigStore::new(&cfg_path, [9u8; 32]).unwrap());
    let applied = Arc::new(amf_contract::AppliedMcpRegistry::new());
    let state = Arc::new(PortalState {
        auth,
        usage: Arc::new(SqliteUsageStore::open_in_memory().unwrap()),
        obs: Arc::new(InMemoryObsStore::default()),
        config,
        conversations: Arc::new(InMemoryConversationStore::default()),
        jwt_secret: SECRET.into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        jwt_expires_in_s: 3600,
        is_production: false,
        default_memory_service_url: mock.url.clone(),
        memory_url_allowlist: Vec::new(),
        service_api_key: Some("portal-svc-key".into()),
        portal_config_path: Some(cfg_path),
        applied_mcp: applied,
    });
    let app = portal_router().with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let base = format!("http://{addr}");
    let token =
        amf_store::create_portal_access_token(SECRET, "HS256", "portal", "member", "t1", 3600)
            .unwrap();
    let c = reqwest::Client::new();

    // stm read with exclude_recent_turns/as_of/valid_at/include_superseded forwards fields and
    // forces user_id to the caller for a non-admin.
    let resp = c
        .post(format!("{base}/portal/v1/memory/read"))
        .bearer_auth(&token)
        .header("x-workspace-id", "ws_default")
        .json(&json!({
            "tier": "stm", "conversation_id": "conv-1",
            "exclude_recent_turns": 2, "as_of": "2027-01-01T00:00:00Z",
            "valid_at": 1700000000, "include_superseded": true
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/read");
        assert_eq!(last.body["tier"], json!("stm"));
        assert_eq!(last.body["exclude_recent_turns"], json!(2));
        assert_eq!(last.body["as_of"], json!("2027-01-01T00:00:00Z"));
        assert_eq!(last.body["valid_at"], json!(1700000000));
        assert_eq!(last.body["include_superseded"], json!(true));
        assert_eq!(
            last.body["user_id"],
            json!("member"),
            "private stm owner forced to caller"
        );
        assert_eq!(last.body["actor_user_id"], json!("member"));
        assert_eq!(last.body["actor_role"], json!("user"));
    }

    // preferences cross-user read is still 403 (private-tier scope protection intact).
    let resp = c
        .post(format!("{base}/portal/v1/memory/read"))
        .bearer_auth(&token)
        .header("x-workspace-id", "ws_default")
        .json(&json!({"tier": "preferences", "user_id": "someone_else"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(
        resp.json::<Value>().await.unwrap()["detail"],
        json!("preference user scope denied")
    );

    // Removed `wm` tier: no private-tier owner injection; the query passes through (the memory
    // service itself rejects it with 422 `Unsupported tier: wm`, asserted by amf-api's own route).
    let resp = c
        .post(format!("{base}/portal/v1/memory/read"))
        .bearer_auth(&token)
        .header("x-workspace-id", "ws_default")
        .json(&json!({"tier": "wm", "user_id": "someone_else"}))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    {
        let cap = mock.captured.lock().unwrap();
        let last = cap.last().unwrap();
        assert_eq!(last.path, "/v1/memory/read");
        assert_eq!(last.body["tier"], json!("wm"));
        assert_eq!(
            last.body["user_id"],
            json!("someone_else"),
            "wm is no longer a private tier, so no owner injection/denial happens in the portal"
        );
    }
}

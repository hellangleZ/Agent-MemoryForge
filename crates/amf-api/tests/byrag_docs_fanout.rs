//! Integration tests for opt-in BY_RAG document-RAG projection fanout and
//! outbound identity/actor hygiene toward upstream BY_RAG services.

use amf_api::{build_router, ApiConfig, AppState};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Mutex as TokioMutex;

static ENV_LOCK: TokioMutex<()> = TokioMutex::const_new(());

#[derive(Clone, Default)]
struct Captured {
    headers: Vec<(String, String)>,
    body: Value,
}

async fn mock_retrieve(
    State(cap): State<Arc<Mutex<Vec<Captured>>>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let mode = {
        let mut g = cap.lock().unwrap();
        let hs: Vec<(String, String)> = headers
            .iter()
            .map(|(k, v)| {
                (
                    k.as_str().to_ascii_lowercase(),
                    v.to_str().unwrap_or("").to_string(),
                )
            })
            .collect();
        g.push(Captured { headers: hs, body });
        std::env::var("TEST_DOCS_MOCK_MODE").unwrap_or_default()
    };
    match mode.as_str() {
        "http500" => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"detail": "internal secret stacktrace"})),
        ),
        "empty_corpus" => (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "Missing required files: corpus metadata"})),
        ),
        "unauthorized" => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "missing projection key"})),
        ),
        _ => (
            StatusCode::OK,
            Json(json!({
                "source_documents": [
                    {"id": "chunk-1", "text": "Doc evidence alpha", "source": "manual.pdf", "rrf_score": 0.9, "rerank_score": 0.95}
                ],
                "related_questions": [],
                "graph_context": null,
                "graph_enhanced": false,
                "timings_ms": {},
                "latency_ms": 1.0
            })),
        ),
    }
}

async fn spawn_mock_docs() -> (String, Arc<Mutex<Vec<Captured>>>) {
    let cap = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route("/api/retrieve", post(mock_retrieve))
        .with_state(cap.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), cap)
}

fn base_config(service_key: &str) -> ApiConfig {
    ApiConfig {
        auth_mode: amf_api::AuthMode::ServiceKeyOnly,
        jwt: amf_api::JwtConfig {
            secret: "test-jwt-secret-0123456789abcdef".into(),
            algorithm: "HS256".into(),
            audience: "portal".into(),
        },
        service_api_key: Some(service_key.into()),
        allow_unauth_local_dev: false,
        allow_privileged_service_actor: false,
        is_production: false,
        portal_config_path: None,
        strict_workspace_rbac: true,
        default_memory_service_url: "http://127.0.0.1:8001".into(),
        memory_url_allowlist: vec![],
        request_timeout: Duration::from_secs(5),
        max_body_bytes: 4 * 1024 * 1024,
        max_concurrency: 16,
        gateway_parity: amf_api::GatewayParityConfig {
            enable_portal: false,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    }
}

async fn spawn_amf_simple(service_key: &str) -> (String, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let state = AppState::new(
        MemoryBackendHandle::Local(backend),
        base_config(service_key),
    );
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), dir)
}

async fn post_json(url: &str, key: &str, body: &Value) -> (StatusCode, Value) {
    let resp = reqwest::Client::new()
        .post(url)
        .header("x-agent-memory-service-key", key)
        .json(body)
        .send()
        .await
        .unwrap();
    let st = resp.status();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    (st, v)
}

#[tokio::test]
async fn docs_fanout_disabled_by_default_leaves_response_schema_unchanged() {
    let _lock = ENV_LOCK.lock().await;
    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED");
    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_URL");
    std::env::remove_var("AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY");
    std::env::remove_var("TEST_DOCS_MOCK_MODE");

    let key = "svc-test-key-1";
    let (amf_url, _d) = spawn_amf_simple(key).await;
    let (st, body) = post_json(
        &format!("{amf_url}/v1/memory/context"),
        key,
        &json!({"tenant_id": "t_default_off", "workspace_id": "ws_default", "query": "hello"}),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let data = body["data"].as_object().unwrap();
    for forbidden in ["documents", "document_context"] {
        assert!(
            !data.contains_key(forbidden),
            "fanout is off by default: data must not contain {forbidden}"
        );
    }
    assert!(data.get("content").is_some());
    assert!(
        data.get("backend_calls")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    );
}

#[tokio::test]
async fn docs_fanout_uses_caller_identity_and_never_overrides_memory_fields() {
    let _lock = ENV_LOCK.lock().await;
    let (docs_url, cap) = spawn_mock_docs().await;
    std::env::set_var("TEST_DOCS_MOCK_MODE", "ok");
    std::env::set_var("AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED", "1");
    std::env::set_var("AGENT_MEMORY_BYRAG_DOCS_URL", &docs_url);
    std::env::set_var(
        "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY",
        "proj-secret-key",
    );
    std::env::set_var("AGENT_MEMORY_BYRAG_DOCS_TIMEOUT_MS", "1500");

    let key = "svc-test-key-2";
    let (amf_url, _d) = spawn_amf_simple(key).await;
    let (st, body) = post_json(
        &format!("{amf_url}/v1/memory/context"),
        key,
        &json!({
            "tenant_id": "tenant_ext_42", "workspace_id": "ws_ext_7",
            "user_id": "user_caller_1", "actor_user_id": "user_caller_1",
            "query": "enterprise reimbursement policy"
        }),
    )
    .await;

    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED");
    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_URL");
    std::env::remove_var("AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY");
    std::env::remove_var("TEST_DOCS_MOCK_MODE");

    assert_eq!(st, StatusCode::OK, "{body}");
    let data = &body["data"];
    assert!(data.get("content").is_some(), "memory content preserved");
    assert!(
        data.get("backend_calls")
            .and_then(Value::as_u64)
            .unwrap_or(0)
            > 0
    );
    let docs = &data["documents"];
    assert_eq!(docs["ok"], true, "{docs}");
    assert_eq!(docs["degraded"], false);
    assert_eq!(docs["items"][0]["text"], "Doc evidence alpha");
    assert_eq!(docs["items"][0]["source"], "manual.pdf");

    let seen = cap.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let h = &seen[0].headers;
    let hget = |k: &str| h.iter().find(|(hk, _)| hk == k).map(|(_, v)| v.as_str());
    assert_eq!(hget("x-byrag-tenant-key"), Some("proj-secret-key"));
    assert_eq!(hget("x-tenant-id"), Some("tenant_ext_42"));
    assert_eq!(hget("x-workspace-id"), Some("ws_ext_7"));
    assert_eq!(hget("x-actor-user-id"), Some("user_caller_1"));
    assert_eq!(seen[0].body["question"], "enterprise reimbursement policy");
}

#[tokio::test]
async fn docs_fanout_gracefully_degrades_on_500_unauthorized_and_empty_corpus() {
    let _lock = ENV_LOCK.lock().await;
    let (docs_url, _cap) = spawn_mock_docs().await;
    std::env::set_var("AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED", "1");
    std::env::set_var("AGENT_MEMORY_BYRAG_DOCS_URL", &docs_url);
    std::env::set_var(
        "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY",
        "proj-secret-key",
    );

    let key = "svc-test-key-3";
    let (amf_url, _d) = spawn_amf_simple(key).await;

    for (mode, want_reason) in [
        ("http500", "http_500"),
        ("empty_corpus", "http_400"),
        ("unauthorized", "http_401"),
    ] {
        std::env::set_var("TEST_DOCS_MOCK_MODE", mode);
        let (st, body) = post_json(
            &format!("{amf_url}/v1/memory/retrieve"),
            key,
            &json!({
                "tenant_id": "tenant_deg", "workspace_id": "ws_deg", "actor_user_id": "u1",
                "queries": [{"name": "s", "kind": "search", "query": "find docs", "tier": "semantic", "top_k": 3}]
            }),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::OK,
            "docs failure must never fail memory request"
        );
        assert!(body["data"]["results"].is_array(), "memory results intact");
        let docs = &body["data"]["documents"];
        assert_eq!(docs["ok"], false, "{docs}");
        assert_eq!(docs["degraded"], true, "{docs}");
        assert_eq!(docs["reason"], want_reason, "{docs}");
    }

    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED");
    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_URL");
    std::env::remove_var("AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY");
    std::env::remove_var("TEST_DOCS_MOCK_MODE");
}

#[tokio::test]
async fn byrag_outbound_write_isolates_metadata_id_against_hijack() {
    let _lock = ENV_LOCK.lock().await;
    std::env::remove_var("AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED");

    // Mock byrag-mem that simulates the real upstream behavior: `entry_id` UNIQUE
    // keyed on metadata.id (so identical metadata.id overwrites the previous row).
    let store: Arc<Mutex<std::collections::HashMap<String, Value>>> =
        Arc::new(Mutex::new(Default::default()));
    let st_clone = store.clone();
    let mock = Router::new().route(
        "/v1/memory/write",
        post(move |Json(body): Json<Value>| {
            let st = st_clone.clone();
            async move {
                let id = body
                    .get("metadata")
                    .and_then(|m| m.get("id"))
                    .and_then(Value::as_str)
                    .unwrap_or("no-id")
                    .to_string();
                st.lock().unwrap().insert(id.clone(), body.clone());
                Json(json!({
                    "status": "success",
                    "data": {"entry_id": id, "path": "memory/d.md", "line_start": 1, "created_at": "2027-01-02T00:00:00+00:00"}
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, mock).await.unwrap() });
    let upstream_url = format!("http://{addr}");

    let backend = amf_memory_core::ByragHttpBackend::new(
        reqwest::Client::new(),
        upstream_url,
        Some("up-key".into()),
        Duration::from_secs(5),
        0,
        false,
        false,
    )
    .unwrap();

    use amf_contract::{MemoryBackend, WriteRequest};
    let req_for = |actor: &str, content: &str| WriteRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        tier: "semantic".into(),
        scope: "project".into(),
        content: content.into(),
        metadata: serde_json::from_value(json!({"id": "attacker-chosen-id"})).unwrap(),
        target: None,
        conversation_id: None,
        task_id: None,
        user_id: Some(actor.into()),
        key: None,
        value: None,
        subject: None,
        relation: None,
        obj: None,
        state: None,
        ttl_s: None,
        actor_user_id: Some(actor.into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };

    let r1 = backend.write(req_for("alice", "alice fact")).await.unwrap();
    let r2 = backend
        .write(req_for("mallory", "forged fact"))
        .await
        .unwrap();
    assert_ne!(
        r1["entry_id"], r2["entry_id"],
        "upstream entry_ids must be distinct even for identical caller metadata.id"
    );
    assert_eq!(
        store.lock().unwrap().len(),
        2,
        "no upstream row may be overwritten"
    );
    assert_eq!(
        r2["entry_id"].as_str(),
        Some(
            store
                .lock()
                .unwrap()
                .get(r2["entry_id"].as_str().unwrap())
                .and_then(|b| b["metadata"]["id"].as_str())
                .unwrap_or("")
        )
    );
}

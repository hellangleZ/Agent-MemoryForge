use amf_agent::llm::OpenAICompatLlmClient;
use amf_agent::{AgentRuntime, AgentRuntimeDeps};
use amf_chat_http::{chat_handler, list_runs_handler, ChatHttpState};
use amf_contract::{
    BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, RetrieveData,
    RetrieveRequest, SearchRequest, WriteRequest,
};
use amf_store::{
    create_portal_access_token, AuthStore, AuditEvent, ConfigStore, FileConfigStore,
    InMemoryAuthStore, InMemoryConversationStore, InMemoryObsStore, ObsStore, SqliteUsageStore,
};
use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::{IntoResponse, Response},
};
use serde_json::{json, Value};
use std::{future::Future, pin::Pin, sync::Arc};

type BoxBackendFut<'a> = Pin<Box<dyn Future<Output = Result<Value, BackendError>> + Send + 'a>>;
type BoxRetrieveFut<'a> =
    Pin<Box<dyn Future<Output = Result<RetrieveData, BackendError>> + Send + 'a>>;
type BoxStatusFut<'a> = Pin<Box<dyn Future<Output = Value> + Send + 'a>>;

struct MockMemory;

impl MemoryBackend for MockMemory {
    fn name(&self) -> &str {
        "mock"
    }
    fn write<'life0, 'async_trait>(&'life0 self, _: WriteRequest) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(json!({})) })
    }
    fn search<'life0, 'async_trait>(&'life0 self, _: SearchRequest) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(json!({"hits": []})) })
    }
    fn read<'life0, 'async_trait>(&'life0 self, _: ReadRequest) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(json!([])) })
    }
    fn get<'life0, 'async_trait>(&'life0 self, _: GetRequest) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(Value::Null) })
    }
    fn delete<'life0, 'async_trait>(&'life0 self, _: DeleteRequest) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(json!({})) })
    }
    fn stats<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _: &'life1 str,
        _: &'life2 str,
    ) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(json!({})) })
    }
    fn rebuild_index<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        _: &'life1 str,
        _: &'life2 str,
    ) -> BoxBackendFut<'async_trait>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(json!({})) })
    }
    fn retrieve<'life0, 'async_trait>(&'life0 self, _: RetrieveRequest) -> BoxRetrieveFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Err(BackendError::new(501, "unsupported")) })
    }
    fn status<'life0, 'async_trait>(&'life0 self) -> BoxStatusFut<'async_trait>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { json!({}) })
    }
}

/// Minimal loopback HTTP server answering OpenAI chat completions with `{"content":"OK"}`.
async fn spawn_mock_llm() -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                let mut total = 0usize;
                loop {
                    let Ok(n) = stream.read(&mut buf[total..]).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    total += n;
                    let text = String::from_utf8_lossy(&buf[..total]);
                    if let Some(hdr_end) = text.find("\r\n\r\n") {
                        let clen = text[..hdr_end]
                            .lines()
                            .filter_map(|l| l.split_once(':'))
                            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if total >= hdr_end + 4 + clen {
                            break;
                        }
                    }
                    if total >= buf.len() {
                        return;
                    }
                }
                let body =
                    br#"{"choices":[{"message":{"role":"assistant","content":"OK"}}]}"#;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(body).await;
                let _ = stream.shutdown().await;
            });
        }
    });
    format!("http://{addr}")
}

struct Harness {
    state: Arc<ChatHttpState>,
    obs: Arc<InMemoryObsStore>,
    config_path: std::path::PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        if let Some(parent) = self.config_path.parent() {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}

async fn harness_with_snapshot(snapshot: Option<Value>) -> Harness {
    let dir =
        std::env::temp_dir().join(format!("amf-w4-chat-{}", uuid::Uuid::new_v4().simple()));
    let config_path = dir.join("portal_config.json");
    let cfg_store = Arc::new(FileConfigStore::new(&config_path, [5u8; 32]).unwrap());
    if let Some(snap) = &snapshot {
        cfg_store.save(snap.clone()).await.unwrap();
    }
    let auth = Arc::new(InMemoryAuthStore::new());
    auth.create_user("alice", "pw123456", "t1", Some("user"))
        .await
        .unwrap();
    auth.create_user("bob", "pw123456", "t1", Some("user"))
        .await
        .unwrap();
    auth.create_user("mallory", "pw123456", "t_other", Some("user"))
        .await
        .unwrap();
    let obs = Arc::new(InMemoryObsStore::default());
    let usage = Arc::new(SqliteUsageStore::open_in_memory().unwrap());
    let conv = Arc::new(InMemoryConversationStore::default());
    let mut runtime = AgentRuntime::new(AgentRuntimeDeps {
        memory_backend: Arc::new(MockMemory),
        conversation_store: conv,
        auth_store: auth,
        usage_store: usage,
        obs_store: obs.clone(),
        config_store: cfg_store,
    });
    let llm_base = spawn_mock_llm().await;
    let http_client = runtime.http.clone();
    runtime.llm = Some(Arc::new(OpenAICompatLlmClient {
        base_url: llm_base,
        api_key: "mock-key".into(),
        model: "mock-model".into(),
        api_style: "chat".into(),
        api_version: None,
        client: http_client,
    }));
    let applied = Arc::new(amf_contract::AppliedMcpRegistry::new());
    if let Some(snap) = snapshot {
        applied.set("t1", "ws_default", snap);
    }
    runtime.applied_mcp = applied.clone();
    let state = Arc::new(ChatHttpState {
        runtime: Arc::new(runtime),
        obs: obs.clone(),
        jwt_secret: "w4-test-jwt-secret".into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        applied_mcp: applied,
    });
    Harness {
        state,
        obs,
        config_path,
    }
}

fn token(sub: &str, tenant: &str) -> String {
    create_portal_access_token(
        "w4-test-jwt-secret",
        "HS256",
        "portal",
        sub,
        tenant,
        3600,
    )
    .unwrap()
}

async fn call(
    state: &Arc<ChatHttpState>,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    ws: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(uri);
    if let Some(t) = bearer {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    if let Some(w) = ws {
        b = b.header("x-workspace-id", w);
    }
    b = b.header(header::CONTENT_TYPE, "application/json");
    let bytes = match body {
        Some(v) => serde_json::to_vec(&v).unwrap(),
        None => Vec::new(),
    };
    let req = b.body(Body::from(bytes)).unwrap();
    let resp: Response = if method == "GET" {
        list_runs_handler(axum::extract::State(state.clone()), req)
            .await
            .into_response()
    } else {
        chat_handler(axum::extract::State(state.clone()), req)
            .await
            .into_response()
    };
    let st = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    let val: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
    (st, val)
}

async fn recorded_audits(obs: &InMemoryObsStore) -> Vec<AuditEvent> {
    obs.query_audit(&amf_store::AuditQuery {
        tenant_id: String::new(),
        workspace_id: None,
        limit: 500,
        action: None,
        actor: None,
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn m20_missing_messages_and_user_id_return_422_empty_messages_return_200_error() {
    let h = harness_with_snapshot(None).await;
    let tok = token("alice", "t1");

    let (st, body) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some(&tok),
        Some("ws_default"),
        Some(json!({"user_id": "alice"})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    let detail = body["detail"].as_array().expect("detail array");
    assert!(detail
        .iter()
        .any(|d| d["type"] == "missing" && d["loc"] == json!(["body", "messages"])));

    let (st, body) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some(&tok),
        Some("ws_default"),
        Some(json!({"messages": []})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body["detail"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["loc"] == json!(["body", "user_id"])));

    let (st, body) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some(&tok),
        Some("ws_default"),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let detail_arr = body["detail"].as_array().unwrap();
    assert_eq!(detail_arr[0]["loc"], json!(["body", "user_id"]));
    assert_eq!(detail_arr[1]["loc"], json!(["body", "messages"]));

    let (st, body) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some(&tok),
        Some("ws_nonmember"),
        Some(json!({"user_id": "alice", "messages": []})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "error");
    assert_eq!(body["error"], "messages must not be empty");
    assert_eq!(body["conversation_id"], "");

    let (st, body) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some(&tok),
        Some("ws_default"),
        Some(json!({"user_id": "alice", "messages": [{"role": "hacker", "content": "x"}]})),
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "literal_error");
    assert_eq!(body["detail"][0]["loc"], json!(["body", "messages", 0, "role"]));

    let (st, _) = call(
        &h.state,
        "POST",
        "/v1/chat",
        None,
        Some("ws_default"),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    // Bearer format is valid for "bad.jwt", so missing x-workspace-id yields 400 like Python.
    let (st, _) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some("bad.jwt"),
        None,
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn m08_list_runs_tenant_visible_microsecond_iso_and_cross_tenant_isolated() {
    let h = harness_with_snapshot(None).await;
    let ts = 1_798_790_400.123456_f64;
    for (ts_ev, action) in [(ts, "chat.request"), (ts + 0.25, "chat.success")] {
        h.obs
            .record_audit(AuditEvent {
                ts_s: ts_ev,
                tenant_id: "t1".into(),
                workspace_id: "ws_default".into(),
                actor: "bob".into(),
                action: action.into(),
                resource: "agent:pm-minimal".into(),
                ok: true,
                detail: Some(
                    json!({"trace_id": "trace_bob_123456", "agent": "pm-minimal", "conversation_id": "t1:ws_default:bob:c1"})
                        .as_object()
                        .unwrap()
                        .clone(),
                ),
            })
            .await
            .unwrap();
    }
    h.obs
        .record_audit(AuditEvent {
            ts_s: ts + 100.0,
            tenant_id: "t_other".into(),
            workspace_id: "ws_default".into(),
            actor: "mallory".into(),
            action: "chat.request".into(),
            resource: "agent:pm-minimal".into(),
            ok: true,
            detail: Some(
                json!({"trace_id": "trace_other_secret", "agent": "pm-minimal"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        })
        .await
        .unwrap();

    let (st, body) = call(
        &h.state,
        "GET",
        "/v1/runs",
        Some(&token("alice", "t1")),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(body["total"], 1, "{body}");
    let run = &body["runs"][0];
    assert_eq!(run["trace_id"], "trace_bob_123456");
    assert_eq!(run["status"], "success");
    // Python sets `created_at` from the first (newest-first) event of the trace.
    assert_eq!(run["created_at"], "2027-01-01T08:00:00.373456+00:00");
    assert_eq!(run["duration_ms"], 250.0);

    let (_, body_other) = call(
        &h.state,
        "GET",
        "/v1/runs",
        Some(&token("mallory", "t_other")),
        None,
        None,
    )
    .await;
    assert_eq!(body_other["total"], 1);
    assert_eq!(body_other["runs"][0]["trace_id"], "trace_other_secret");

    h.obs
        .record_audit(AuditEvent {
            ts_s: 1_798_790_440.0,
            tenant_id: "t1".into(),
            workspace_id: "ws_default".into(),
            actor: "bob".into(),
            action: "chat.request".into(),
            resource: "agent:pm-minimal".into(),
            ok: true,
            detail: Some(
                json!({"trace_id": "trace_int_ts", "agent": "pm-minimal"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        })
        .await
        .unwrap();
    let (_, body) = call(
        &h.state,
        "GET",
        "/v1/runs",
        Some(&token("alice", "t1")),
        None,
        None,
    )
    .await;
    let int_run = body["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["trace_id"] == "trace_int_ts")
        .unwrap();
    assert_eq!(int_run["created_at"], "2027-01-01T08:00:40+00:00");

    let (st, body) = call(
        &h.state,
        "GET",
        "/v1/runs?page=abc",
        Some(&token("alice", "t1")),
        None,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["type"], "int_parsing");
}

#[tokio::test]
async fn m07_chat_emits_mcp_tool_and_distill_intent_audits_once_each() {
    let snapshot = json!({
        "tenant_workspace_mcp": {
            "t1": {
                "ws_default": {
                    "mcp_http_url": "http://127.0.0.1:1/mcp",
                    "mcp_http_namespace": "context7"
                }
            }
        }
    });
    let h = harness_with_snapshot(Some(snapshot)).await;
    let tok = token("alice", "t1");
    let (st, body) = call(
        &h.state,
        "POST",
        "/v1/chat",
        Some(&tok),
        Some("ws_default"),
        Some(json!({
            "agent": "pm-minimal",
            "user_id": "alice",
            "conversation_id": "c_m07",
            "messages": [{"role": "user", "content": "hello there"}],
            "max_tool_turns": 1
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "success", "{body}");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    let audits = recorded_audits(&h.obs).await;
    let by_action = |action: &str| -> Vec<&AuditEvent> {
        audits.iter().filter(|e| e.action == action).collect()
    };
    let mcp_intents = by_action("mcp.intent");
    assert_eq!(
        mcp_intents.len(),
        1,
        "expected exactly one mcp.intent, got {audits:?}"
    );
    let md = mcp_intents[0].detail.as_ref().unwrap();
    assert_eq!(md["configured_namespaces"], json!(["context7"]));
    assert!(md.get("selected_namespaces").is_some());
    assert!(md.get("skipped_namespaces").is_some());

    let tool_intents = by_action("tool.intent");
    assert_eq!(
        tool_intents.len(),
        1,
        "tool.intent must not be duplicated: {tool_intents:?}"
    );
    let td = tool_intents[0].detail.as_ref().unwrap();
    assert!(td.get("memory_tools_visible").is_some(), "{td:?}");
    assert!(td.get("external_tools_visible").is_some(), "{td:?}");
    assert!(td["visible_tools"].is_array());

    let distill = by_action("distill.enqueue");
    assert_eq!(
        distill.len(),
        1,
        "expected exactly one distill.enqueue: {audits:?}"
    );
    let dd = distill[0].detail.as_ref().unwrap();
    assert!(dd.get("status").is_some(), "{dd:?}");
}

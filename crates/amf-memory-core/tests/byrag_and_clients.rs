use amf_clients::{DecisionClient, JinaClient, MuseClient, MuseConfig, Neo4jClient, QdrantClient};
use amf_contract::{
    ContextRequest, GetRequest, MemoryBackend, ReadRequest, SearchRequest, WriteRequest,
};
use amf_memory_core::{build_context_for, ByragHttpBackend};
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post, put},
    Json, Router,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};

type RecordedRequests = Arc<std::sync::Mutex<Vec<(String, HashMap<String, String>, Value)>>>;

#[derive(Clone, Default)]
struct MockState {
    requests: RecordedRequests,
    search_count: Arc<AtomicUsize>,
    fail_search: Arc<AtomicUsize>,
}

async fn spawn_mock(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

async fn mock_write(
    State(s): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let hdrs: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_string().to_lowercase(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    s.requests
        .lock()
        .unwrap()
        .push(("write".into(), hdrs.clone(), body.clone()));
    if hdrs.get("x-agent-memory-service-key").map(|s| s.as_str()) != Some("byrag-secret-key") {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "Unauthorized"})),
        );
    }
    if hdrs.contains_key("authorization") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "end-user JWT must not be forwarded"})),
        );
    }
    (
        StatusCode::OK,
        Json(
            json!({"status": "success", "data": {"entry_id": "byrag-e1", "path": "memory/mock.md", "created_at": "2026-01-01T00:00:00+00:00", "line_start": 1}}),
        ),
    )
}

async fn mock_search(
    State(s): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let count = s.search_count.fetch_add(1, Ordering::SeqCst);
    let hdrs: HashMap<String, String> = headers
        .iter()
        .map(|(k, v)| {
            (
                k.to_string().to_lowercase(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    s.requests
        .lock()
        .unwrap()
        .push(("search".into(), hdrs, body));
    if count < s.fail_search.load(Ordering::SeqCst) {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"detail": "upstream busy"})),
        );
    }
    (
        StatusCode::OK,
        Json(
            json!({"status": "success", "data": {"hits": [{"score": 1.5, "snippet": "byrag hit", "path": "memory/mock.md", "line": 1, "entry_id": "e", "tier": "semantic", "scope": "project", "memory_kind": "semantic_fact", "created_at": null, "metadata": {}}]}}),
        ),
    )
}

async fn mock_read(State(_s): State<MockState>, Json(body): Json<Value>) -> Json<Value> {
    let data = if body["tier"] == "preferences" {
        json!({"theme": "dark"})
    } else if body["tier"] == "stm" {
        json!([{"final_answer": "ok"}])
    } else {
        Value::Null
    };
    Json(json!({"status": "success", "data": data}))
}

fn byrag_backend(url: &str, fail_open_search: bool, fail_open_read: bool) -> ByragHttpBackend {
    ByragHttpBackend::new(
        reqwest::Client::builder()
            .pool_max_idle_per_host(8)
            .build()
            .unwrap(),
        url.to_string(),
        Some("byrag-secret-key".into()),
        Duration::from_millis(800),
        2,
        fail_open_read,
        fail_open_search,
    )
    .unwrap()
}

#[tokio::test]
async fn byrag_http_routes_and_service_key_no_jwt_forwarding() {
    let mock = MockState::default();
    let app = Router::new()
        .route("/v1/memory/write", post(mock_write))
        .route("/v1/memory/search", post(mock_search))
        .route("/v1/memory/read", post(mock_read))
        .route(
            "/v1/memory/status",
            get(|| async { Json(json!({"status": "success", "data": {"backend": "file_first"}})) }),
        )
        .with_state(mock.clone());
    let url = spawn_mock(app).await;
    let b = byrag_backend(&url, false, false);

    let w = b
        .write(WriteRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "semantic".into(),
            scope: "project".into(),
            content: "hello".into(),
            metadata: Default::default(),
            target: None,
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            value: None,
            subject: None,
            relation: None,
            obj: None,
            state: None,
            ttl_s: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(w["entry_id"], "byrag-e1");

    let s = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "hello".into(),
            top_k: 5,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s["hits"][0]["snippet"], "byrag hit");

    let reqs = mock.requests.lock().unwrap();
    assert_eq!(reqs.len(), 2);
    assert!(reqs.iter().all(
        |(_, h, _)| h.get("x-agent-memory-service-key").map(String::as_str)
            == Some("byrag-secret-key")
    ));
    assert!(reqs
        .iter()
        .all(|(_, h, _)| !h.contains_key("authorization")));
}

#[tokio::test]
async fn byrag_fail_open_search_vs_fail_closed_write_and_bounded_retries() {
    let mock = MockState {
        fail_search: Arc::new(AtomicUsize::new(2)),
        ..Default::default()
    };
    let app = Router::new()
        .route("/v1/memory/search", post(mock_search))
        .route(
            "/v1/memory/write",
            post(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({"detail": "boom"})),
                )
            }),
        )
        .route(
            "/v1/memory/read",
            post(|| async { (StatusCode::BAD_GATEWAY, Json(json!({"detail": "down"}))) }),
        )
        .with_state(mock.clone());
    let url = spawn_mock(app).await;
    let b = byrag_backend(&url, true, true);

    // First 2 attempts 503, 3rd succeeds -> bounded retry recovers
    let s = b
        .search(SearchRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            query: "q".into(),
            top_k: 5,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: None,
            actor_role: None,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        s["hits"].as_array().unwrap().len(),
        1,
        "retry must recover from transient 503"
    );

    // Now fail_search high enough to exhaust retries -> fail-open empty hits
    mock.fail_search.store(10, Ordering::SeqCst);
    let s2 = b
        .search(SearchRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            query: "q2".into(),
            top_k: 5,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: None,
            actor_role: None,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(s2["hits"].as_array().unwrap().len(), 0);

    // Write failure is NEVER fail-open
    let w_err = b
        .write(WriteRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "semantic".into(),
            scope: "project".into(),
            content: "x".into(),
            metadata: Default::default(),
            target: None,
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            value: None,
            subject: None,
            relation: None,
            obj: None,
            state: None,
            ttl_s: None,
            actor_user_id: None,
            actor_role: None,
            ..Default::default()
        })
        .await;
    assert!(w_err.is_err());
    assert!(
        mock.search_count.load(Ordering::SeqCst) >= 5,
        "bounded retries must not loop forever"
    );

    // Fail-open read returns tier-shaped default
    let r = b
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "preferences".into(),
            conversation_id: None,
            task_id: None,
            user_id: Some("a".into()),
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some("a".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(r, json!({}));
}

#[tokio::test]
async fn build_context_makes_at_most_four_backend_calls() {
    #[derive(Default)]
    struct CountingBackend {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl MemoryBackend for CountingBackend {
        fn name(&self) -> &str {
            "counting"
        }
        async fn write(&self, _: WriteRequest) -> Result<Value, amf_contract::BackendError> {
            Ok(Value::Null)
        }
        async fn search(&self, _: SearchRequest) -> Result<Value, amf_contract::BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(json!({"hits": []}))
        }
        async fn read(&self, req: ReadRequest) -> Result<Value, amf_contract::BackendError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(if req.tier == "preferences" {
                json!({"a": 1})
            } else {
                json!([])
            })
        }
        async fn get(&self, _: GetRequest) -> Result<Value, amf_contract::BackendError> {
            Ok(Value::Null)
        }
        async fn delete(
            &self,
            _: amf_contract::DeleteRequest,
        ) -> Result<Value, amf_contract::BackendError> {
            Ok(Value::Null)
        }
        async fn stats(&self, _: &str, _: &str) -> Result<Value, amf_contract::BackendError> {
            Ok(json!({}))
        }
        async fn rebuild_index(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Value, amf_contract::BackendError> {
            Ok(json!({}))
        }
        async fn status(&self) -> Value {
            json!({})
        }
    }
    let b = CountingBackend::default();
    let start = std::time::Instant::now();
    let ctx = build_context_for(
        &b,
        ContextRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            query: "q".into(),
            user_id: Some("u".into()),
            conversation_id: Some("c".into()),
            task_id: None,
            system_prompt: None,
            top_k: 5,
            semantic_top_k: None,
            graph_top_k: None,
            stm_last_k: 2,
            preference_limit: 50,
            include_preferences: true,
            include_stm: true,
            include_semantic: true,
            include_graph: true,
            include_wm: false,
            include_sources: false,
            fail_open: true,
            max_chars: 6000,
            max_search_queries: 2,
            actor_user_id: Some("u".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        b.calls.load(Ordering::SeqCst),
        3,
        "only 3 canonical lanes (preferences, stm, semantic): include_graph/include_wm ignored"
    );
    assert_eq!(ctx.backend_calls, 3);
    // Parallel fan-out of 3 x 20ms calls finishes well under serial 60ms
    assert!(
        start.elapsed() < Duration::from_millis(65),
        "fan-out should be concurrent, took {:?}",
        start.elapsed()
    );
}

#[tokio::test]
async fn a102_clients_jina_decision_muse_qdrant_neo4j_protocols() {
    let decision_in_flight = Arc::new(AtomicUsize::new(0));
    let decision_max_seen = Arc::new(AtomicUsize::new(0));
    let d_in = decision_in_flight.clone();
    let d_max = decision_max_seen.clone();
    let app = Router::new()
        .route(
            "/v1/embeddings",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(
                    headers.get("authorization").and_then(|v| v.to_str().ok()),
                    Some("Bearer test-jina-key")
                );
                let n = body["input"].as_array().map(|a| a.len()).unwrap_or(0);
                let data: Vec<Value> = (0..n)
                    .map(|i| json!({"index": i, "embedding": [0.6, 0.8]}))
                    .collect();
                Json(json!({"data": data}))
            }),
        )
        .route(
            "/v1/rerank",
            post(|| async { Json(json!({"results": [{"index": 1, "relevance_score": 0.95}]})) }),
        )
        .route(
            "/decide",
            post(move || {
                let d_in = d_in.clone();
                let d_max = d_max.clone();
                async move {
                    let cur = d_in.fetch_add(1, Ordering::SeqCst) + 1;
                    d_max.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    d_in.fetch_sub(1, Ordering::SeqCst);
                    Json(json!({"answers": {"need_bm25": {"choice": "yes"}}}))
                }
            }),
        )
        .route(
            "/v1/chat/completions",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["reasoning"]["effort"], "low");
                Json(json!({"choices": [{"message": {"role": "assistant", "content": "ok"}}]}))
            }),
        )
        .route(
            "/v1/responses",
            post(|Json(body): Json<Value>| async move {
                assert_eq!(body["reasoning"]["effort"], "low");
                Json(json!({"output_text": "ok"}))
            }),
        )
        .route(
            "/qdrant/collections/byrag_amf_memory/points",
            put(|| async { Json(json!({"status": "ok"})) }),
        )
        .route(
            "/qdrant/collections/byrag_amf_memory/points/search",
            post(|| async { Json(json!({"result": [{"id": "p1", "score": 0.9}]})) }),
        )
        .route(
            "/neo4j/db/neo4j/tx/commit",
            post(|| async { Json(json!({"results": [], "errors": []})) }),
        )
        .layer(tower::limit::ConcurrencyLimitLayer::new(256));

    let url = spawn_mock(app).await;
    let http = amf_clients::build_http_client(10, 16);

    let jina = JinaClient::from_urls(
        http.clone(),
        &url,
        Some("test-jina-key".into()),
        "jina-embeddings-v3",
        "jina-rerank",
    );
    let v = jina.embed("hello world").await.unwrap();
    assert!((v[0] - 0.6).abs() < 1e-5 && (v[1] - 0.8).abs() < 1e-5);
    // Cache hit returns same vector without another network call
    let v2 = jina.embed("hello world").await.unwrap();
    assert_eq!(v, v2);
    let rr = jina
        .rerank("q", &["a".into(), "b".into()], 1)
        .await
        .unwrap();
    assert_eq!(rr[0].index, 1);

    let decision = Arc::new(DecisionClient::with_url(
        http.clone(),
        format!("{url}/decide"),
        None,
    ));
    let mut handles = Vec::new();
    for _ in 0..6 {
        let d = decision.clone();
        handles.push(tokio::spawn(async move {
            d.decide(json!("state"), json!({"q": {"type": "choice"}}))
                .await
        }));
    }
    for h in handles {
        assert!(h.await.unwrap().is_some());
    }
    assert_eq!(
        decision_max_seen.load(Ordering::SeqCst),
        1,
        "decision client must be single-flight"
    );

    let muse = MuseClient::from_config(
        http.clone(),
        MuseConfig {
            base_url: format!("{url}/v1"),
            api_key: None,
            model: "muse".into(),
            timeout_s: 5,
        },
    );
    assert!(muse
        .chat(&[json!({"role": "user", "content": "hi"})])
        .await
        .is_ok());
    assert!(muse.responses(&json!("hi"), Some("be brief")).await.is_ok());

    let qdrant = QdrantClient::with_url(http.clone(), url.clone(), "byrag_amf_memory".into(), None);
    qdrant
        .upsert(&[amf_clients::QdrantPoint {
            id: "p1".into(),
            vector: vec![0.6, 0.8],
            payload: json!({"tenant_id": "t"}),
        }])
        .await
        .unwrap();
    let qres = qdrant.search(&[0.6, 0.8], 3, None).await.unwrap();
    assert_eq!(qres[0]["id"], "p1");
    let neo = Neo4jClient::with_url(http, &url, None, None);
    assert!(neo
        .upsert_edge(&amf_clients::GraphEdge {
            subject: "A".into(),
            relation: "R".into(),
            obj: "B".into(),
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            scope: "project".into(),
            entry_id: "e".into(),
            source_path: "p".into(),
        })
        .await
        .is_ok());
}

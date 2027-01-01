use amf_clients::{DecisionClient, JinaClient};
use amf_contract::{ContextRequest, SDK_MEMORY_CONTEXT_RULES};
use amf_memory_core::{
    build_context_for, build_context_for_with_timeout_ms, clamp_context_retrieve_timeout_ms,
    context_retrieve_timeout_ms_from, normalize_vector_query, planner_budget_ms_from,
    planner_enabled_from, ByragHttpBackend, ContextPlanner, LocalConfig, LocalFileBackend,
};
use axum::{
    http::StatusCode,
    routing::{any, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};

fn ctx_req(query: &str) -> ContextRequest {
    ContextRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        query: query.into(),
        user_id: Some("u1".into()),
        conversation_id: Some("c1".into()),
        task_id: None,
        system_prompt: Some("FIXED_SYSTEM_PROMPT".into()),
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
        exclude_recent_turns: None,
        as_of: None,
        valid_at: None,
        include_superseded: false,
        actor_user_id: Some("u1".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

async fn spawn_router(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

#[test]
fn retrieve_timeout_and_planner_defaults_and_clamps() {
    assert_eq!(context_retrieve_timeout_ms_from(None), 2700);
    assert_eq!(context_retrieve_timeout_ms_from(Some("")), 2700);
    assert_eq!(context_retrieve_timeout_ms_from(Some("invalid")), 2700);
    assert_eq!(context_retrieve_timeout_ms_from(Some("1500")), 1500);
    assert_eq!(clamp_context_retrieve_timeout_ms(0), 300);
    assert_eq!(clamp_context_retrieve_timeout_ms(50), 300);
    assert_eq!(clamp_context_retrieve_timeout_ms(300), 300);
    assert_eq!(clamp_context_retrieve_timeout_ms(3000), 3000);
    assert_eq!(clamp_context_retrieve_timeout_ms(3001), 3000);
    assert_eq!(clamp_context_retrieve_timeout_ms(60_000), 3000);

    assert!(!planner_enabled_from(None));
    assert!(!planner_enabled_from(Some("false")));
    assert!(planner_enabled_from(Some("true")));
    assert_eq!(planner_budget_ms_from(None), 150);
    assert_eq!(planner_budget_ms_from(Some("invalid")), 150);
    assert_eq!(planner_budget_ms_from(Some("80")), 80);
    assert_eq!(planner_budget_ms_from(Some("151")), 150);
    assert_eq!(planner_budget_ms_from(Some("1000")), 150);

    assert_eq!(amf_memory_core::embedding_timeout_ms_from(None), 2700);
    assert_eq!(
        amf_memory_core::embedding_timeout_ms_from(Some("bad")),
        2700
    );
    assert_eq!(amf_memory_core::embedding_timeout_ms_from(Some("0")), 2700);
    assert_eq!(
        amf_memory_core::embedding_timeout_ms_from(Some("3600")),
        3600
    );
    assert_eq!(amf_memory_core::embedding_timeout_ms_from(Some("10")), 100);
    assert_eq!(
        amf_memory_core::embedding_timeout_ms_from(Some("99999")),
        15000
    );
}

#[tokio::test]
async fn context_sends_clamped_timeout_ms_in_retrieve_request() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let s = seen.clone();
    let app = Router::new().route(
        "/v1/memory/retrieve",
        post(move |Json(body): Json<Value>| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push(body.clone());
                let results: Vec<Value> = body["queries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|q| {
                        json!({
                            "name": q["name"],
                            "ok": true,
                            "data": {"hits": [{"snippet": "fact from byrag"}]}
                        })
                    })
                    .collect();
                Json(json!({"status": "success", "data": {"results": results, "backend_calls": results.len()}}))
            }
        }),
    );
    let url = spawn_router(app).await;
    let backend = ByragHttpBackend::new(
        reqwest::Client::new(),
        url,
        None,
        Duration::from_secs(3),
        0,
        false,
        false,
    )
    .unwrap();

    for raw in [900u64, 10, 50_000] {
        let ctx = build_context_for_with_timeout_ms(&backend, ctx_req("q"), raw)
            .await
            .unwrap();
        assert!(!ctx.degraded);
        assert!(ctx.content.contains("fact from byrag"));
    }
    let bodies = seen.lock().unwrap();
    let sent: Vec<u64> = bodies
        .iter()
        .map(|b| b["timeout_ms"].as_u64().unwrap())
        .collect();
    assert_eq!(sent, vec![900, 300, 3000]);
}

#[tokio::test]
async fn context_times_out_quickly_with_valid_degraded_content_and_no_muse() {
    let all_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let ap = all_paths.clone();
    let muse_hits = Arc::new(AtomicUsize::new(0));
    let mh = muse_hits.clone();
    let app = Router::new()
        .route(
            "/v1/memory/retrieve",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(3)).await;
                Json(json!({"status": "success", "data": {"results": []}}))
            }),
        )
        .route(
            "/v1/chat/completions",
            post(move || {
                let mh = mh.clone();
                async move {
                    mh.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"choices": [{"message": {"content": "should never happen"}}]}))
                }
            }),
        )
        .route(
            "/{*rest}",
            any(move |req: axum::extract::Request| {
                let ap = ap.clone();
                async move {
                    ap.lock().unwrap().push(req.uri().path().to_string());
                    StatusCode::NOT_FOUND
                }
            }),
        );
    let url = spawn_router(app).await;
    let backend = ByragHttpBackend::new(
        reqwest::Client::new(),
        url,
        None,
        Duration::from_secs(10),
        3,
        true,
        true,
    )
    .unwrap();

    let start = Instant::now();
    let ctx = build_context_for_with_timeout_ms(&backend, ctx_req("important question"), 150)
        .await
        .unwrap();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(900),
        "context timeout took too long: {elapsed:?}"
    );
    assert!(ctx.degraded, "timeout must mark context degraded");
    assert!(
        !ctx.prefix_stable,
        "degraded context cannot claim prefix_stable"
    );
    assert_eq!(ctx.state, "degraded");
    assert!(!ctx.content.is_empty());
    assert!(ctx.content.contains(SDK_MEMORY_CONTEXT_RULES));
    assert!(ctx.content.contains("FIXED_SYSTEM_PROMPT"));
    assert_eq!(ctx.messages[0]["content"], json!(ctx.content));
    assert_eq!(ctx.prompt_chars, ctx.content.chars().count());

    let mut strict = ctx_req("strict");
    strict.fail_open = false;
    let start = Instant::now();
    let err = build_context_for_with_timeout_ms(&backend, strict, 120)
        .await
        .unwrap_err();
    assert_eq!(err.status, 504);
    assert!(start.elapsed() < Duration::from_millis(600));
    assert_eq!(muse_hits.load(Ordering::SeqCst), 0);
    for p in all_paths.lock().unwrap().iter() {
        assert!(
            !p.contains("chat/completions") && !p.contains("api/query") && !p.contains("responses")
        );
    }
}

#[tokio::test]
async fn planner_caps_decision_budget_at_150ms_and_falls_back_deterministically() {
    let calls = Arc::new(AtomicUsize::new(0));
    let c = calls.clone();
    let app = Router::new().route(
        "/decide",
        post(move || {
            let c = c.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(2)).await;
                Json(json!({"answers": {"include_stm": {"choice": "exclude"}}}))
            }
        }),
    );
    let url = spawn_router(app).await;
    let client = Arc::new(
        DecisionClient::with_url(reqwest::Client::new(), format!("{url}/decide"), None)
            .with_tuning(amf_clients::DecisionTuning {
                timeout_budget: Duration::from_secs(4),
                max_retries: 3,
                retry_base_delay: Duration::from_millis(50),
            }),
    );
    let planner = ContextPlanner::new(client, true, 0.0);
    assert_eq!(planner.timeout_budget_ms(), 150);

    let mut req = ctx_req("should i use stm");
    let before = req.clone();
    let start = Instant::now();
    assert!(
        !planner.apply(&mut req).await,
        "timeout must return no-plan"
    );
    assert!(start.elapsed() < Duration::from_millis(500));
    assert_eq!(req.query, before.query);
    assert_eq!(req.include_stm, before.include_stm);
    assert_eq!(req.include_semantic, before.include_semantic);
    assert_eq!(req.include_preferences, before.include_preferences);
    assert_eq!(req.include_graph, before.include_graph);
    assert_eq!(req.stm_last_k, before.stm_last_k);
    assert_eq!(req.semantic_top_k, before.semantic_top_k);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn context_success_path_makes_only_memory_retrieve_http_calls() {
    let paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let ps = paths.clone();
    let app = Router::new().fallback(move |req: axum::extract::Request| {
        let ps = ps.clone();
        async move {
            let path = req.uri().path().to_string();
            ps.lock().unwrap().push(path.clone());
            if path == "/v1/memory/retrieve" {
                Json(json!({"status": "success", "data": {
                    "results": [{"name": "semantic", "ok": true, "data": {"hits": [{"snippet": "ok"}]}}],
                    "backend_calls": 1
                }}))
            } else {
                Json(json!({"detail": "unexpected path"}))
            }
        }
    });
    let url = spawn_router(app).await;
    let backend = ByragHttpBackend::new(
        reqwest::Client::new(),
        url,
        None,
        Duration::from_millis(800),
        0,
        true,
        true,
    )
    .unwrap();
    let mut req = ctx_req("q");
    req.include_preferences = false;
    req.include_stm = false;
    // Legacy graph flag is set to `true` here to prove `/context` never issues
    // a `graph` (or `wm`) lane even when the legacy flag is enabled.
    req.include_graph = true;
    let ctx = build_context_for(&backend, req).await.unwrap();
    assert!(!ctx.degraded);
    let recorded = paths.lock().unwrap();
    assert!(!recorded.is_empty());
    assert!(recorded.iter().all(|p| p == "/v1/memory/retrieve"));
}

#[tokio::test]
async fn context_batch_retrieve_sends_only_three_canonical_lanes() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let s = seen.clone();
    let app = Router::new().route(
        "/v1/memory/retrieve",
        post(move |Json(body): Json<Value>| {
            let s = s.clone();
            async move {
                s.lock().unwrap().push(body.clone());
                let results: Vec<Value> = body["queries"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|q| json!({"name": q["name"], "ok": true, "data": {"hits": []}}))
                    .collect();
                Json(json!({"status": "success", "data": {"results": results, "backend_calls": 1}}))
            }
        }),
    );
    let url = spawn_router(app).await;
    let backend = ByragHttpBackend::new(
        reqwest::Client::new(),
        url,
        None,
        Duration::from_millis(800),
        0,
        false,
        false,
    )
    .unwrap();
    let mut req = ctx_req("q");
    // Legacy flags on with task_id + graph_top_k: still never sent.
    req.include_wm = true;
    req.include_graph = true;
    req.graph_top_k = Some(5);
    req.task_id = Some("legacy-task".into());
    let _ = build_context_for(&backend, req).await.unwrap();
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let names: Vec<&str> = bodies[0]["queries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["preferences", "stm", "semantic"]);
    let dumped = bodies[0].to_string();
    assert!(!dumped.contains("\"tier\":\"wm\""));
    assert!(!dumped.contains("\"tier\":\"graph\""));
    assert!(!dumped.contains("legacy-task"));
}

#[tokio::test]
async fn simple_query_vector_cache_hits_ttl_and_normalizes_without_result_caching() {
    let embed_calls = Arc::new(AtomicUsize::new(0));
    let ec = embed_calls.clone();
    let app = Router::new().route(
        "/v1/embeddings",
        post(move |Json(body): Json<Value>| {
            let ec = ec.clone();
            async move {
                ec.fetch_add(1, Ordering::SeqCst);
                let texts = body["input"].as_array().unwrap();
                let data: Vec<Value> = texts
                    .iter()
                    .enumerate()
                    .map(|(i, _)| json!({"index": i, "embedding": [1.0, 0.0, 0.5, 0.0]}))
                    .collect();
                Json(json!({"data": data}))
            }
        }),
    );
    let url = spawn_router(app).await;
    let dir = tempfile::tempdir().unwrap();
    let local = LocalFileBackend::new(LocalConfig {
        file_root: dir.path().to_path_buf(),
        rebuild_enabled: true,
        neo4j_url: None,
    })
    .unwrap()
    .with_embedder_for_test(Arc::new(JinaClient::from_urls(
        reqwest::Client::new(),
        &url,
        None,
        "test-embed",
        "test-rerank",
    )));

    assert_eq!(normalize_vector_query("  Hello   World "), "hello world");
    let v1 = local
        .query_embedding_with_ttl("  Hello   World ", Duration::from_secs(60))
        .await
        .unwrap();
    let v2 = local
        .query_embedding_with_ttl("hello world", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(v1, v2);
    assert_eq!(embed_calls.load(Ordering::SeqCst), 1);
    assert_eq!(local.cached_query_vector_count(), 1);

    local
        .query_embedding_with_ttl("other query", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(embed_calls.load(Ordering::SeqCst), 2);
    assert_eq!(local.cached_query_vector_count(), 2);

    local
        .query_embedding_with_ttl("HELLO world", Duration::ZERO)
        .await
        .unwrap();
    assert_eq!(embed_calls.load(Ordering::SeqCst), 3);
}

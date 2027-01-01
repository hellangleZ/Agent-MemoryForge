use amf_clients::{DecisionClient, DecisionTuning};
use amf_contract::{ContextRequest, MemoryBackend, RetrieveRequest, SDK_MEMORY_CONTEXT_RULES};
use amf_memory_core::{
    build_context_for, ContextPlanner, LocalConfig, LocalFileBackend, MemoryBackendHandle,
};
use axum::{
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use std::time::Duration;

fn ctx_req(query: &str) -> ContextRequest {
    ContextRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        query: query.into(),
        user_id: Some("u1".into()),
        conversation_id: Some("c1".into()),
        task_id: None,
        system_prompt: Some("FIXED_SYSTEM_PROMPT_V1".into()),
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

#[tokio::test]
async fn retrieve_batch_single_http_call_assembles_exact_context_and_no_jwt() {
    let batch_hits = Arc::new(AtomicUsize::new(0));
    let fanout_hits = Arc::new(AtomicUsize::new(0));
    let seen_body = Arc::new(Mutex::new(Value::Null));

    let bh = batch_hits.clone();
    let sb = seen_body.clone();
    let fh_read = fanout_hits.clone();
    let fh_search = fanout_hits.clone();
    let app = Router::new()
        .route(
            "/v1/memory/retrieve",
            post(move |headers: HeaderMap, Json(body): Json<Value>| {
                let bh = bh.clone();
                let sb = sb.clone();
                async move {
                    bh.fetch_add(1, Ordering::SeqCst);
                    assert_eq!(
                        headers.get("x-agent-memory-service-key").and_then(|v| v.to_str().ok()),
                        Some("byrag-svc-key")
                    );
                    assert!(
                        headers.get("authorization").is_none(),
                        "must never forward end-user JWT"
                    );
                    *sb.lock().unwrap() = body.clone();
                    let mut results = Vec::new();
                    for q in body["queries"].as_array().unwrap() {
                        let name = q["name"].as_str().unwrap();
                        let data = match name {
                            "preferences" => json!({"z_key": "last", "a_key": "first"}),
                            "stm" => json!([{"final_answer": "volatile turn summary"}]),
                            "semantic" => json!({"hits": [{"score": 1.0, "snippet": "stable semantic fact", "path": "p.md", "line": 2}]}),
                            _ => Value::Null,
                        };
                        results.push(json!({"name": name, "ok": true, "data": data, "latency_ms": 1.5}));
                    }
                    let n = results.len();
                    Json(json!({"status": "success", "data": {"results": results, "backend_calls": n}}))
                }
            }),
        )
        .route(
            "/v1/memory/read",
            post(move || {
                let fh = fh_read.clone();
                async move {
                    fh.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"status": "success", "data": {}}))
                }
            }),
        )
        .route(
            "/v1/memory/search",
            post(move || {
                let fh = fh_search.clone();
                async move {
                    fh.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"status": "success", "data": {"hits": []}}))
                }
            }),
        );
    let url = spawn_router(app).await;
    let b = MemoryBackendHandle::Byrag(Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            url,
            Some("byrag-svc-key".into()),
            Duration::from_millis(800),
            0,
            false,
            false,
        )
        .unwrap()
        .with_retrieve_enabled(true),
    ));
    let backend = b.as_backend();

    let ctx = build_context_for(backend.as_ref(), ctx_req("semantic query"))
        .await
        .unwrap();
    assert_eq!(batch_hits.load(Ordering::SeqCst), 1);
    assert_eq!(
        fanout_hits.load(Ordering::SeqCst),
        0,
        "no per-tier calls on batch success"
    );
    assert_eq!(ctx.backend_calls, 1);
    assert!(
        !ctx.prefix_stable,
        "volatile STM + sources cannot claim prefix_stable"
    );
    assert_eq!(ctx.state, "ok");
    assert!(ctx.prompt_chars <= 6000);
    assert_eq!(
        ctx.content.chars().count(),
        ctx.prompt_chars,
        "prompt_chars matches content"
    );
    assert_eq!(ctx.messages[0]["content"], json!(ctx.content));

    let pos_sys = ctx.content.find("FIXED_SYSTEM_PROMPT_V1").unwrap();
    let pos_rules = ctx.content.find(SDK_MEMORY_CONTEXT_RULES).unwrap();
    let pos_pref = ctx.content.find("## User Preferences").unwrap();
    let pos_stm = ctx.content.find("## Recent Conversation Memory").unwrap();
    let pos_sem = ctx.content.find("## Relevant Semantic Facts").unwrap();
    assert!(pos_sys < pos_rules && pos_rules < pos_pref);
    // stable_prefix (preferences) -> dynamic_context (semantic -> STM).
    assert!(pos_pref < pos_sem && pos_sem < pos_stm);
    assert!(!ctx.content.contains("## Knowledge Graph"));
    assert!(!ctx.content.contains("## Working Memory"));
    // Preferences are sorted by key (a_key < z_key), independent of insertion order.
    assert!(ctx.stable_prefix.contains("- a_key: first\n- z_key: last"));
    assert_eq!(
        ctx.content,
        format!(
            "{}\n\n{}\n\n{}\n\n{}",
            "FIXED_SYSTEM_PROMPT_V1",
            SDK_MEMORY_CONTEXT_RULES,
            ctx.stable_prefix,
            ctx.dynamic_context
        )
    );

    let sent = seen_body.lock().unwrap().clone();
    assert_eq!(sent["tenant_id"], "t1");
    assert_eq!(sent["workspace_id"], "w1");
    assert_eq!(sent["actor_user_id"], "u1");
    assert_eq!(sent["actor_role"], "user");
    // 3 lanes only: preferences, stm, semantic (no wm/graph).
    let names: Vec<&str> = sent["queries"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, vec!["preferences", "stm", "semantic"]);
    assert_eq!(sent["queries"].as_array().unwrap().len(), 3);
    assert_eq!(sent["queries"][0]["kind"], "read");
    assert_eq!(sent["queries"][0]["tier"], "preferences");
    let stm_q = sent["queries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|q| q["tier"] == "stm")
        .expect("STM query present");
    assert_eq!(stm_q["user_id"], "u1");
    assert_eq!(sent["queries"][2]["kind"], "search");
    assert_eq!(sent["queries"][2]["tiers"], json!(["semantic"]));

    // Deterministic identical prefix across repeated identical inputs.
    let ctx2 = build_context_for(backend.as_ref(), ctx_req("semantic query"))
        .await
        .unwrap();
    assert_eq!(ctx.content, ctx2.content);
}

#[tokio::test]
async fn retrieve_per_query_fail_open_keeps_other_sections() {
    let app = Router::new().route(
        "/v1/memory/retrieve",
        post(|| async {
            Json(json!({
                "status": "success",
                "data": {
                    "results": [
                        {"name": "preferences", "ok": false, "error": "boom"},
                        {"name": "stm", "ok": true, "data": [{"final_answer": "stm ok"}]},
                        {"name": "semantic", "ok": true, "data": {"hits": [{"snippet": "sem ok"}]}},
                        {"name": "graph", "ok": false, "error": "legacy graph lane ignored"}
                    ],
                    "backend_calls": 3
                }
            }))
        }),
    );
    let url = spawn_router(app).await;
    let b = amf_memory_core::ByragHttpBackend::new(
        reqwest::Client::new(),
        url,
        None,
        Duration::from_millis(500),
        0,
        true,
        true,
    )
    .unwrap();
    let ctx = build_context_for(&b, ctx_req("q")).await.unwrap();
    assert_eq!(ctx.backend_calls, 1);
    assert!(!ctx.content.contains("## User Preferences"));
    assert!(!ctx.content.contains("## Knowledge Graph"));
    assert!(!ctx.content.contains("legacy graph lane ignored"));
    assert!(ctx.stable_prefix.is_empty());
    assert!(ctx.dynamic_context.contains("## Relevant Semantic Facts"));
    assert!(ctx
        .dynamic_context
        .contains("## Recent Conversation Memory"));
    assert!(ctx.content.contains("stm ok"));
    assert!(ctx.content.contains("sem ok"));
    assert!(!ctx.prefix_stable);
}

#[tokio::test]
async fn retrieve_404_501_and_env_disabled_fall_back_to_at_most_four_calls() {
    for code in [StatusCode::NOT_FOUND, StatusCode::NOT_IMPLEMENTED] {
        let batch_hits = Arc::new(AtomicUsize::new(0));
        let fanout_hits = Arc::new(AtomicUsize::new(0));
        let bh = batch_hits.clone();
        let fr = fanout_hits.clone();
        let fs = fanout_hits.clone();
        let app = Router::new()
            .route(
                "/v1/memory/retrieve",
                post(move || {
                    let bh = bh.clone();
                    async move {
                        bh.fetch_add(1, Ordering::SeqCst);
                        (code, Json(json!({"detail": "unsupported"})))
                    }
                }),
            )
            .route(
                "/v1/memory/read",
                post(move || {
                    let fr = fr.clone();
                    async move {
                        fr.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"status": "success", "data": {"lang": "zh"}}))
                    }
                }),
            )
            .route(
                "/v1/memory/search",
                post(move || {
                    let fs = fs.clone();
                    async move {
                        fs.fetch_add(1, Ordering::SeqCst);
                        Json(json!({"status": "success", "data": {"hits": [{"snippet": "s"}]}}))
                    }
                }),
            );
        let url = spawn_router(app).await;
        let b = amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            url,
            None,
            Duration::from_millis(500),
            0,
            false,
            false,
        )
        .unwrap();
        let ctx = build_context_for(&b, ctx_req("q")).await.unwrap();
        assert_eq!(batch_hits.load(Ordering::SeqCst), 1);
        let fan = fanout_hits.load(Ordering::SeqCst);
        assert!(
            (2..=3).contains(&fan),
            "expected 2..=3 fanout calls (3 memory lanes), got {fan}"
        );
        assert!(ctx.backend_calls <= 3);
        assert!(ctx.content.contains("## User Preferences"));
    }

    // Directly verify AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED=false disables batch.
    let b_disabled = amf_memory_core::ByragHttpBackend::new(
        reqwest::Client::new(),
        "http://127.0.0.1:1".into(),
        None,
        Duration::from_millis(100),
        0,
        true,
        true,
    )
    .unwrap()
    .with_retrieve_enabled(false);
    let err = b_disabled
        .retrieve(RetrieveRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            actor_user_id: None,
            actor_role: None,
            queries: vec![],
            timeout_ms: None,
        })
        .await
        .unwrap_err();
    assert_eq!(err.status, 501);
}

#[tokio::test]
async fn max_chars_slices_chars_with_ellipsis_and_zero_is_unlimited() {
    let dir = tempfile::tempdir().unwrap();
    let local = LocalFileBackend::new(LocalConfig {
        file_root: dir.path().to_path_buf(),
        rebuild_enabled: true,
        neo4j_url: None,
    })
    .unwrap();
    let mut full_req = ctx_req("query");
    full_req.system_prompt = Some("ABCDEFGHIJKLMNOPQRSTUVWXYZ".into());
    full_req.max_chars = 0;
    let full = build_context_for(&local, full_req).await.unwrap();
    assert_eq!(full.prompt_chars, full.content.chars().count());
    assert!(full
        .content
        .starts_with("ABCDEFGHIJKLMNOPQRSTUVWXYZ\n\n## Memory Use Rules"));
    assert!(!full.content.ends_with("\n..."));
    assert_eq!(full.messages[0]["content"], json!(full.content));
    assert!(
        !full.prefix_stable,
        "volatile STM requested -> prefix_stable false"
    );

    for max_chars in [1, 5, 50, 120] {
        let mut req = ctx_req("query");
        req.max_chars = max_chars;
        req.system_prompt = Some("ABCDEFGHIJKLMNOPQRSTUVWXYZ".into());
        let ctx = build_context_for(&local, req).await.unwrap();
        let head: String = full.content.chars().take(max_chars).collect();
        let expected = format!("{}\n...", head.trim_end());
        assert_eq!(ctx.content, expected);
        assert_eq!(ctx.prompt_chars, ctx.content.chars().count());
        assert!(!ctx.prefix_stable);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn decision_planner_429_retry_timeout_and_singleflight_fallback() {
    let attempts = Arc::new(AtomicUsize::new(0));
    let in_flight = Arc::new(AtomicUsize::new(0));
    let max_in_flight = Arc::new(AtomicUsize::new(0));
    let a = attempts.clone();
    let inf = in_flight.clone();
    let mif = max_in_flight.clone();
    let app = Router::new().route(
        "/decide",
        post(move || {
            let a = a.clone();
            let inf = inf.clone();
            let mif = mif.clone();
            async move {
                let n = inf.fetch_add(1, Ordering::SeqCst) + 1;
                mif.fetch_max(n, Ordering::SeqCst);
                let att = a.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(20)).await;
                inf.fetch_sub(1, Ordering::SeqCst);
                if att < 1 {
                    return (
                        StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error": "rate"})),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "answers": {
                            "include_preferences": {"choice": "include", "confidence": 0.95},
                            "include_stm": {"choice": "exclude", "confidence": 0.9},
                            "include_semantic": {"choice": "include", "confidence": 0.9},
                            "semantic_top_k": {"score": 2, "confidence": 0.9}
                        }
                    })),
                )
            }
        }),
    );
    let url = spawn_router(app).await;
    let client = Arc::new(
        DecisionClient::with_url(
            reqwest::Client::new(),
            format!("{url}/decide"),
            Some("k".into()),
        )
        .with_tuning(DecisionTuning {
            timeout_budget: Duration::from_millis(280),
            max_retries: 2,
            retry_base_delay: Duration::from_millis(15),
        }),
    );
    let planner = Arc::new(ContextPlanner::new(client, true, 0.0));

    // Non-blocking single-flight: overlapping calls do not queue behind each other;
    // they deterministically skip and keep defaults, while one call proceeds.
    let handles: Vec<_> = (0..3)
        .map(|_| {
            let p = planner.clone();
            tokio::spawn(async move {
                let mut req = ctx_req("what is my preference");
                p.apply(&mut req).await.then_some(req)
            })
        })
        .collect();
    let outcomes: Vec<_> = futures::future::join_all(handles)
        .await
        .into_iter()
        .map(|h| h.unwrap())
        .collect();
    assert!(outcomes.iter().filter(|o| o.is_some()).count() <= 1);

    // Sequential call hits a 429 once, retries within budget, and applies the plan.
    attempts.store(0, Ordering::SeqCst);
    let mut req = ctx_req("what is my preference");
    assert!(planner.apply(&mut req).await);
    assert!(req.include_preferences);
    assert!(!req.include_stm, "STM excluded by planner");
    assert_eq!(req.stm_last_k, 0);
    assert_eq!(
        req.semantic_top_k,
        Some(5),
        "score index 2 maps to bucket 5"
    );
    // Legacy graph lane is ignored by /context (see context_three_tier_cache).
    assert_eq!(
        max_in_flight.load(Ordering::SeqCst),
        1,
        "Decision planner must be single-flight"
    );
    assert!(
        attempts.load(Ordering::SeqCst) >= 2,
        "429 must trigger at least one retry"
    );

    // Timeout fallback -> no plan, request defaults unchanged.
    let slow_app = Router::new().route(
        "/decide",
        post(|| async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            Json(json!({"answers": {}}))
        }),
    );
    let slow_url = spawn_router(slow_app).await;
    let slow_client = Arc::new(
        DecisionClient::with_url(reqwest::Client::new(), format!("{slow_url}/decide"), None)
            .with_tuning(DecisionTuning {
                timeout_budget: Duration::from_millis(90),
                max_retries: 2,
                retry_base_delay: Duration::from_millis(20),
            }),
    );
    let slow_planner = ContextPlanner::new(slow_client.clone(), true, 0.0);
    let start = std::time::Instant::now();
    let mut req = ctx_req("query");
    let before = req.clone();
    let planned = slow_planner.apply(&mut req).await;
    assert!(!planned, "timeout must produce deterministic no-plan");
    assert!(start.elapsed() < Duration::from_millis(400));
    assert_eq!(req.include_stm, before.include_stm);
    assert_eq!(req.include_semantic, before.include_semantic);
    assert_eq!(req.include_graph, before.include_graph);
    assert_eq!(req.stm_last_k, before.stm_last_k);

    // Disabled planner also no-plan without network.
    let off_planner = ContextPlanner::new(slow_client, false, 0.0);
    assert!(!off_planner.apply(&mut req).await);
}

use amf_api::{build_router, ApiConfig, AppState, AuthMode, JwtConfig};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use axum::{
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use std::time::Duration;

const SECRET: &str = "test-jwt-secret-value-0123456789";
const SERVICE_KEY: &str = "service-key-123";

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
        max_concurrency: 64,
        gateway_parity: amf_api::GatewayParityConfig {
            enable_portal: false,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    }
}

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn simple_profile_status_and_health_expose_capability_contract() {
    let dir = tempfile::tempdir().unwrap();
    let local = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let url = serve(build_router(AppState::new(
        MemoryBackendHandle::Local(local),
        base_config(),
    )))
    .await;
    let c = reqwest::Client::new();
    let h: Value = c
        .get(format!("{url}/health"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h["status"], "healthy");
    assert_eq!(h["profile"], "simple");
    assert_eq!(h["mode"], "simple");
    assert_eq!(h["backend"], "file_first");
    assert_eq!(h["degraded"], false);
    assert!(h["checks"]["fts"].is_boolean());

    let r = c
        .get(format!("{url}/readyz"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap();
    // Python `/readyz` is public and checks redis/neo4j/embedding/memory: 200 only
    // when all four are up, otherwise 503 with detail={"ok": false, "dependencies": ...}.
    let r_status = r.status();
    let r_body: Value = r.json().await.unwrap();
    if r_status == StatusCode::OK {
        assert_eq!(r_body["ok"], json!(true), "{r_body}");
    } else {
        assert_eq!(r_status, StatusCode::SERVICE_UNAVAILABLE, "{r_body}");
        assert_eq!(r_body["detail"]["ok"], json!(false), "{r_body}");
    }
    let deps = if r_status == StatusCode::OK {
        &r_body["dependencies"]
    } else {
        &r_body["detail"]["dependencies"]
    };
    for key in ["redis", "neo4j", "embedding", "memory"] {
        assert!(deps.get(key).and_then(|v| v.get("ok")).is_some(), "{deps}");
    }
    assert!(
        deps.get("postgres").is_none(),
        "postgres must not be in /readyz deps: {deps}"
    );

    let s: Value = c
        .get(format!("{url}/v1/memory/status"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(s["status"], "success");
    let d = &s["data"];
    assert_eq!(d["mode"], "simple");
    assert_eq!(d["profile"], "simple");
    assert_eq!(d["backend"], "file_first");
    for field in [
        "store",
        "retrieve",
        "bulk_retrieve",
        "fts",
        "vector",
        "decision",
        "degraded",
        "upstream",
        "vector_enabled",
        "decision_model",
        "file_root",
        "index_rebuild_required",
        "storage_profile_dual_configured",
    ] {
        assert!(
            !d[field].is_null() || field == "upstream",
            "missing field {field}"
        );
    }
    for removed in [
        "rerank",
        "rerank_model",
        "llm",
        "llm_model",
        "embedding_model",
    ] {
        assert!(
            d.get(removed).is_none(),
            "unused capability {removed} must not be claimed"
        );
    }
    assert_eq!(h["checks"]["fts"], true);
    assert!(h["checks"].get("rerank").is_none());
    assert!(h["checks"].get("llm").is_none());
}

#[tokio::test]
async fn gateway_context_uses_one_retrieve_http_call_with_service_key_only() {
    let batch_calls = Arc::new(AtomicUsize::new(0));
    let tier_calls = Arc::new(AtomicUsize::new(0));
    let bc = batch_calls.clone();
    let tr1 = tier_calls.clone();
    let ts1 = tier_calls.clone();
    let mock = Router::new()
        .route(
            "/v1/memory/retrieve",
            post(move |h: HeaderMap, Json(b): Json<Value>| {
                let bc = bc.clone();
                async move {
                    assert_eq!(
                        h.get("x-agent-memory-service-key")
                            .and_then(|v| v.to_str().ok()),
                        Some("byrag-key")
                    );
                    assert!(h.get("authorization").is_none());
                    bc.fetch_add(1, Ordering::SeqCst);
                    let mut res = Vec::new();
                    for q in b["queries"].as_array().unwrap() {
                        let n = q["name"].as_str().unwrap();
                        let data = if n == "preferences" {
                            json!({"theme": "dark"})
                        } else if q["kind"] == "search" {
                            json!({"hits": [{"snippet": "fact"}]})
                        } else {
                            json!([])
                        };
                        res.push(json!({"name": n, "ok": true, "data": data}));
                    }
                    Json(json!({"status": "success", "data": {"results": res, "backend_calls": 1}}))
                }
            }),
        )
        .route(
            "/v1/memory/read",
            post(move || {
                let tr = tr1.clone();
                async move {
                    tr.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"status": "success", "data": {}}))
                }
            }),
        )
        .route(
            "/v1/memory/search",
            post(move || {
                let ts = ts1.clone();
                async move {
                    ts.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"status": "success", "data": {"hits": []}}))
                }
            }),
        );
    let mock_url = serve(mock).await;
    let b = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            mock_url,
            Some("byrag-key".into()),
            Duration::from_millis(500),
            0,
            false,
            false,
        )
        .unwrap(),
    );
    let mut cfg = base_config();
    cfg.portal_config_path = Some("/nonexistent".into());
    let url = serve(build_router(AppState::new(
        MemoryBackendHandle::Byrag(b),
        cfg,
    )))
    .await;

    let resp = reqwest::Client::new()
        .post(format!("{url}/v1/memory/context"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .json(&json!({
            "tenant_id": "t", "workspace_id": "w", "query": "fact",
            "user_id": "u", "conversation_id": "c"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    assert_eq!(v["data"]["backend_calls"], 1);
    assert_eq!(v["data"]["prefix_stable"], false);
    assert_eq!(v["data"]["state"], "ok");
    assert!(v["data"]["content"]
        .as_str()
        .unwrap()
        .contains("- theme: dark"));
    assert_eq!(batch_calls.load(Ordering::SeqCst), 1);
    assert_eq!(tier_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn context_http_planner_and_slow_byrag_stay_under_slo_without_muse() {
    use amf_clients::{DecisionClient, DecisionTuning};
    use amf_memory_core::ContextPlanner;
    use std::sync::Mutex;

    let decide_calls = Arc::new(AtomicUsize::new(0));
    let dc = decide_calls.clone();
    let decision_app = Router::new().route(
        "/decide",
        post(move || {
            let dc = dc.clone();
            async move {
                dc.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(2)).await;
                Json(json!({"answers": {}}))
            }
        }),
    );
    let decision_url = serve(decision_app).await;

    let muse_hits = Arc::new(AtomicUsize::new(0));
    let mh = muse_hits.clone();
    let muse_app = Router::new().fallback(move || {
        let mh = mh.clone();
        async move {
            mh.fetch_add(1, Ordering::SeqCst);
            Json(json!({"choices": []}))
        }
    });
    let muse_url = serve(muse_app).await;
    let _ = muse_url;

    let retrieve_bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
    let rb = retrieve_bodies.clone();
    let byrag_app = Router::new().route(
        "/v1/memory/retrieve",
        post(move |Json(b): Json<Value>| {
            let rb = rb.clone();
            async move {
                rb.lock().unwrap().push(b);
                tokio::time::sleep(Duration::from_secs(5)).await;
                Json(json!({"status": "success", "data": {"results": []}}))
            }
        }),
    );
    let byrag_url = serve(byrag_app).await;

    let b = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            byrag_url,
            Some("byrag-key".into()),
            Duration::from_secs(5),
            2,
            true,
            true,
        )
        .unwrap(),
    );
    let planner = ContextPlanner::new(
        Arc::new(
            DecisionClient::with_url(
                reqwest::Client::new(),
                format!("{decision_url}/decide"),
                None,
            )
            .with_tuning(DecisionTuning {
                timeout_budget: Duration::from_secs(4),
                max_retries: 2,
                retry_base_delay: Duration::from_millis(50),
            }),
        ),
        true,
        0.0,
    );
    let state = AppState::new(MemoryBackendHandle::Byrag(b), base_config())
        .with_context_planner(Arc::new(planner));
    let url = serve(build_router(state)).await;

    let start = std::time::Instant::now();
    let resp = reqwest::Client::new()
        .post(format!("{url}/v1/memory/context"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .json(&json!({
            "tenant_id": "t", "workspace_id": "w", "query": "fact",
            "user_id": "u", "conversation_id": "c"
        }))
        .send()
        .await
        .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(resp.status(), 200);
    let v: Value = resp.json().await.unwrap();
    assert!(
        elapsed < Duration::from_millis(3500),
        "planner+retrieve end-to-end context exceeded context budget: {elapsed:?}"
    );
    assert_eq!(v["data"]["degraded"], true);
    assert_eq!(v["data"]["prefix_stable"], false);
    assert_eq!(v["data"]["state"], "degraded");
    assert!(v["data"]["content"]
        .as_str()
        .unwrap()
        .contains("Memory Use Rules"));
    assert_eq!(decide_calls.load(Ordering::SeqCst), 1);
    let bodies = retrieve_bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        1,
        "batch retrieve timeout must not retry/fanout"
    );
    let sent_timeout = bodies[0]["timeout_ms"].as_u64().unwrap();
    assert!(
        (2400..=2700).contains(&sent_timeout),
        "expected planner remainder budget (2400..=2700ms), got {sent_timeout}"
    );
    assert_eq!(muse_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn byrag_health_reflects_upstream_and_retrieve_degradation() {
    let upstream_healthy_flag = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let uf = upstream_healthy_flag.clone();
    let upstream2 = Router::new()
        .route(
            "/v1/memory/status",
            axum::routing::get(move || {
                let uf = uf.clone();
                async move {
                    if uf.load(Ordering::SeqCst) {
                        (
                            StatusCode::OK,
                            Json(json!({"status": "success", "data": {}})),
                        )
                    } else {
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            Json(json!({"detail": "byrag down"})),
                        )
                    }
                }
            }),
        )
        .route(
            "/v1/memory/retrieve",
            axum::routing::post(|| async {
                Json(json!({"status": "success", "data": {"results": [], "backend_calls": 0}}))
            }),
        );
    let url = serve(upstream2).await;

    let b = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            url,
            None,
            Duration::from_millis(400),
            0,
            true,
            true,
        )
        .unwrap(),
    );
    let serve_url = serve(build_router(AppState::new(
        MemoryBackendHandle::Byrag(b.clone()),
        base_config(),
    )))
    .await;
    let c = reqwest::Client::new();

    // Probe startup fails (down flag toggled below) -> degraded.
    upstream_healthy_flag.store(false, Ordering::SeqCst);
    b.probe_startup().await;
    let h1: Value = c
        .get(format!("{serve_url}/health"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h1["status"], "degraded");
    assert_eq!(h1["degraded"], true);
    assert_eq!(h1["checks"]["store"], false);
    assert_eq!(h1["checks"]["retrieve"], false);
    assert_eq!(h1["upstream_ok"], false);

    // Upstream recovers -> healthy.
    upstream_healthy_flag.store(true, Ordering::SeqCst);
    b.probe_startup().await;
    let h2: Value = c
        .get(format!("{serve_url}/health"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(h2["status"], "healthy");
    assert_eq!(h2["degraded"], false);
    assert_eq!(h2["checks"]["store"], true);
}

#[tokio::test]
async fn byrag_401_and_403_propagate_not_fail_open_in_context_and_search() {
    for code in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let app = Router::new()
            .route(
                "/v1/memory/search",
                post(move || async move { (code, Json(json!({"detail": "forbidden by byrag"}))) }),
            )
            .route(
                "/v1/memory/read",
                post(move || async move { (code, Json(json!({"detail": "forbidden by byrag"}))) }),
            )
            .route(
                "/v1/memory/retrieve",
                post(move || async move { (code, Json(json!({"detail": "forbidden by byrag"}))) }),
            );
        let url = serve(app).await;
        let b = Arc::new(
            amf_memory_core::ByragHttpBackend::new(
                reqwest::Client::new(),
                url,
                Some("wrong-key".into()),
                Duration::from_millis(400),
                0,
                true,
                true,
            )
            .unwrap(),
        );
        let serve_url = serve(build_router(AppState::new(
            MemoryBackendHandle::Byrag(b.clone()),
            base_config(),
        )))
        .await;
        let c = reqwest::Client::new();

        // Direct search fails open flag=true, must STILL return 401/403.
        let s = c
            .post(format!("{serve_url}/v1/memory/search"))
            .header("x-agent-memory-service-key", SERVICE_KEY)
            .json(&json!({"tenant_id": "t", "workspace_id": "w", "query": "q"}))
            .send()
            .await
            .unwrap();
        assert_eq!(s.status(), code);

        // Direct read likewise.
        let r = c
            .post(format!("{serve_url}/v1/memory/read"))
            .header("x-agent-memory-service-key", SERVICE_KEY)
            .json(&json!({"tenant_id": "t", "workspace_id": "w", "tier": "preferences"}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), code);

        // Context batch retrieve 401/403 must propagate rather than returning 200 degraded.
        let ctx = c
            .post(format!("{serve_url}/v1/memory/context"))
            .header("x-agent-memory-service-key", SERVICE_KEY)
            .json(&json!({"tenant_id": "t", "workspace_id": "w", "query": "q", "fail_open": true}))
            .send()
            .await
            .unwrap();
        assert_eq!(ctx.status(), code);
    }
}

#[tokio::test]
async fn health_reports_fanout_200_when_bulk_retrieve_disabled_by_operator() {
    use std::sync::atomic::{AtomicBool, Ordering};

    // Mock upstream whose /v1/memory/status health can be toggled.
    let upstream_ok = Arc::new(AtomicBool::new(true));
    let flag = upstream_ok.clone();
    let upstream_app = Router::new().route(
        "/v1/memory/status",
        axum::routing::get(move || {
            let ok = flag.load(Ordering::SeqCst);
            async move {
                if ok {
                    (
                        StatusCode::OK,
                        axum::Json(serde_json::json!({"status": "ok"})),
                    )
                } else {
                    (
                        StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(serde_json::json!({"status": "down"})),
                    )
                }
            }
        }),
    );
    let upstream_url = serve(upstream_app).await;

    // Operator explicitly opted out of bulk retrieve (fan-out mode).
    let b = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            upstream_url.clone(),
            None,
            Duration::from_millis(400),
            0,
            true,
            true,
        )
        .unwrap()
        .with_retrieve_enabled(false),
    );
    b.probe_startup().await;

    let serve_url = serve(build_router(AppState::new(
        MemoryBackendHandle::Byrag(b.clone()),
        base_config(),
    )))
    .await;
    let c = reqwest::Client::new();

    // 1) Upstream healthy + bulk disabled by operator -> /health MUST be 200, not 503.
    let r1 = c
        .get(format!("{serve_url}/health"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(
        r1.status(),
        StatusCode::OK,
        "operator fan-out opt-out must be healthy"
    );
    let h1: Value = r1.json().await.unwrap();
    assert_eq!(h1["ok"], true);
    assert_eq!(h1["degraded"], false);
    assert_eq!(h1["status"], "healthy");
    assert_eq!(h1["retrieve"], "fanout");
    assert_eq!(h1["checks"]["store"], true);
    assert_eq!(h1["checks"]["retrieve"], true);
    assert_eq!(h1["upstream_ok"], true);

    // 2) Upstream genuinely unreachable while bulk disabled -> /health MUST be 503.
    upstream_ok.store(false, Ordering::SeqCst);
    let r2 = c
        .get(format!("{serve_url}/health"))
        .header("x-agent-memory-service-key", SERVICE_KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::SERVICE_UNAVAILABLE);
    let h2: Value = r2.json().await.unwrap();
    assert_eq!(h2["ok"], false);
    assert_eq!(h2["degraded"], true);
    assert_eq!(h2["upstream_ok"], false);
}

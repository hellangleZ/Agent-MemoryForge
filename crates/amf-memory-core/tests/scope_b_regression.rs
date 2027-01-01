use amf_contract::RetrieveQuery;
use amf_contract::{ContextRequest, MemoryBackend, ReadRequest, SearchRequest, WriteRequest};
use amf_memory_core::{
    build_context_for, dual_profile_configured, ensure_single_authoritative_profile, LocalConfig,
    LocalFileBackend,
};
use axum::{routing::post, Json, Router};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn new_local(root: &std::path::Path) -> LocalFileBackend {
    LocalFileBackend::new(LocalConfig {
        file_root: root.to_path_buf(),
        rebuild_enabled: true,
        neo4j_url: None,
    })
    .unwrap()
}

fn write_req(tier: &str, content: &str, metadata: Value, actor: &str, role: &str) -> WriteRequest {
    let obj = metadata.as_object().cloned().unwrap_or_default();
    WriteRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        tier: tier.into(),
        scope: if matches!(tier, "preferences" | "stm" | "wm") {
            "user".into()
        } else {
            "project".into()
        },
        content: content.into(),
        metadata: obj.clone(),
        target: None,
        conversation_id: obj
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        task_id: obj
            .get("task_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        user_id: obj
            .get("user_id")
            .and_then(Value::as_str)
            .map(str::to_string),
        key: obj.get("key").and_then(Value::as_str).map(str::to_string),
        value: obj.get("value").cloned(),
        subject: obj
            .get("subject")
            .and_then(Value::as_str)
            .map(str::to_string),
        relation: obj
            .get("relation")
            .and_then(Value::as_str)
            .map(str::to_string),
        obj: obj.get("obj").and_then(Value::as_str).map(str::to_string),
        state: obj.get("state").cloned(),
        ttl_s: obj.get("ttl_s").and_then(Value::as_i64),
        actor_user_id: Some(actor.into()),
        actor_role: Some(role.into()),
    }
}

fn search_req(query: &str) -> SearchRequest {
    SearchRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        query: query.into(),
        top_k: 10,
        tiers: None,
        scopes: None,
        memory_kinds: None,
        path_prefixes: None,
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
    }
}

fn ctx_req() -> ContextRequest {
    ContextRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        query: "ttl_semantic_fresh".into(),
        user_id: Some("alice".into()),
        conversation_id: Some("conv1".into()),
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
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn startup_reconciles_missing_and_stale_index_from_markdown_files() {
    let dir = tempfile::tempdir().unwrap();
    let first = new_local(dir.path());
    first
        .write(write_req(
            "semantic",
            "reconcile_marker_alpha durable fact",
            json!({}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    first
        .write(write_req(
            "graph",
            "",
            json!({"subject": "alpha", "relation": "uses", "obj": "rust"}),
            "svc",
            "service",
        ))
        .await
        .unwrap();

    // Simulate restart with a deleted derived index.
    let ws_root = dir.path().join(format!("t_{}__ws_{}", "t", "w"));
    let _ = ws_root;
    drop(first);
    let index_path = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .find(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .unwrap()
        .path()
        .join(".index/index.sqlite");
    std::fs::remove_file(&index_path).unwrap();

    let restarted = new_local(dir.path());
    restarted.reconcile_all_workspaces().unwrap();
    let hits = restarted
        .search(search_req("reconcile_marker_alpha"))
        .await
        .unwrap();
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);

    // Add a Markdown entry externally to simulate a stale index after restart.
    let stale = new_local(dir.path());
    let ws_root = index_path.parent().unwrap().parent().unwrap();
    let external = ws_root.join("memory/external.md");
    let meta = json!({
        "id": "external_1", "tier": "semantic", "scope": "project",
        "created_at": "2027-01-01T00:00:00+00:00"
    });
    std::fs::write(
        &external,
        format!(
            "<!-- am:entry {} -->\nreconcile_marker_beta external file entry\n",
            meta
        ),
    )
    .unwrap();
    stale.reconcile_all_workspaces().unwrap();
    let hits = stale
        .search(search_req("reconcile_marker_beta"))
        .await
        .unwrap();
    assert_eq!(
        hits["hits"].as_array().unwrap().len(),
        1,
        "recreated backend must reconcile externally appended Markdown file"
    );
    assert_eq!(
        stale
            .search(search_req("reconcile_marker_alpha"))
            .await
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ttl_expires_only_wm_on_read_and_not_other_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let backend = new_local(dir.path());
    let past = json!(chrono::Utc::now().timestamp() as f64 - 10.0);
    let future = json!(chrono::Utc::now().timestamp() as f64 + 3600.0);

    backend
        .write(write_req(
            "semantic",
            "ttl_semantic_expired unique_token_s1",
            json!({"expires_at_s": past}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "semantic",
            "ttl_semantic_fresh unique_token_s2",
            json!({"expires_at_s": future}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "graph",
            "",
            json!({
                "expires_at_s": past,
                "subject": "ttl_graph", "relation": "uses", "obj": "rust"
            }),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "preferences",
            "",
            json!({"key": "expired_theme", "value": "dark", "user_id": "alice", "expires_at_s": past}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "stm",
            "ttl_stm_expired",
            json!({"conversation_id": "c_ttl", "user_id": "alice", "expires_at_s": past}),
            "alice",
            "user",
        ))
        .await
        .unwrap();

    let sem = backend
        .search(search_req("ttl_semantic_fresh"))
        .await
        .unwrap();
    assert_eq!(
        sem["hits"].as_array().unwrap().len(),
        1,
        "non-WM semantic with past expires_at_s is NOT expired by search (Python parity)"
    );
    let hit = &sem["hits"][0];
    assert_eq!(hit["metadata"]["expires_at_s"], future);
    let sem_expired = backend
        .search(search_req("ttl_semantic_expired"))
        .await
        .unwrap();
    assert_eq!(sem_expired["hits"].as_array().unwrap().len(), 1);
    assert_eq!(
        backend.search(search_req("ttl_graph")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "graph entries never expire via expires_at_s"
    );

    let pref = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "preferences".into(),
            conversation_id: None,
            task_id: None,
            user_id: Some("alice".into()),
            key: Some("expired_theme".into()),
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(
        pref,
        json!("dark"),
        "preferences with past expires_at_s must remain readable"
    );

    let stm = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "stm".into(),
            conversation_id: Some("c_ttl".into()),
            task_id: None,
            user_id: Some("alice".into()),
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(
        stm,
        json!([{}]),
        "stm with past expires_at_s must remain readable (no stm_summary -> {{}})"
    );

    // Non-WM Markdown files must NOT be physically deleted on search/read.
    let ws_root = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .find(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .unwrap()
        .path();
    let non_wm_md_count = |sub: &str| -> usize {
        fn walk(d: &std::path::Path) -> usize {
            std::fs::read_dir(d)
                .map(|it| {
                    it.flatten()
                        .map(|e| {
                            let p = e.path();
                            if p.is_dir() {
                                walk(&p)
                            } else if p.extension().map(|x| x == "md").unwrap_or(false) {
                                1
                            } else {
                                0
                            }
                        })
                        .sum()
                })
                .unwrap_or(0)
        }
        walk(&ws_root.join(sub))
    };
    assert!(non_wm_md_count("preferences") >= 1);
    assert!(non_wm_md_count("stm") >= 1);
    assert!(non_wm_md_count("memory") >= 1);

    // WM TTL: Python only expires WM on `read(tier="wm")` via `expires_at_s`,
    // then unlinks the Markdown and removes the index row.
    let mut wm_req = write_req(
        "wm",
        "wm_expiring_marker",
        json!({"task_id": "task_wm_exp", "ttl_s": 1, "user_id": "alice"}),
        "alice",
        "user",
    );
    wm_req.task_id = Some("task_wm_exp".into());
    backend.write(wm_req).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1150)).await;
    let wm_read = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "wm".into(),
            conversation_id: None,
            task_id: Some("task_wm_exp".into()),
            user_id: None,
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(wm_read, Value::Null, "expired WM read must return null");
    assert!(!ws_root
        .join("wm")
        .join("alice--2bd806c97f0e00af1a1fc3328fa763a9")
        .read_dir()
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| e.file_name().to_string_lossy().starts_with("task_wm_exp")));

    let ctx = build_context_for(&backend, ctx_req()).await.unwrap();
    assert!(ctx.content.contains("## Relevant Semantic Facts"));
    assert!(ctx.content.contains("ttl_semantic_fresh unique_token_s2"));
    let mut ctx_exp = ctx_req();
    ctx_exp.query = "ttl_semantic_expired".into();
    let ctx_exp = build_context_for(&backend, ctx_exp).await.unwrap();
    assert!(
        ctx_exp
            .content
            .contains("ttl_semantic_expired unique_token_s1"),
        "non-WM semantic past expires_at_s must remain in context: {}",
        ctx_exp.content
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wm_requires_explicit_task_id_and_appears_in_context() {
    let dir = tempfile::tempdir().unwrap();
    let backend = new_local(dir.path());
    backend
        .write(write_req(
            "wm",
            "",
            json!({"task_id": "task_42", "state": {"progress": 87}, "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "preferences",
            "",
            json!({"key": "theme", "value": "dark", "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap();

    let mut without_task = ctx_req();
    without_task.include_wm = true;
    let skipped = build_context_for(&backend, without_task).await.unwrap();
    assert!(!skipped.content.contains("Working Memory"));
    assert!(!skipped.prefix_stable);

    let mut with_task = ctx_req();
    with_task.include_wm = true;
    with_task.task_id = Some("task_42".into());
    let wm_read = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "wm".into(),
            conversation_id: None,
            task_id: Some("task_42".into()),
            user_id: Some("alice".into()),
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(wm_read["progress"], 87);

    let included = build_context_for(&backend, with_task.clone())
        .await
        .unwrap();
    assert_eq!(included.backend_calls, 5);
    assert!(included.content.contains("## Working Memory"));
    assert!(included.content.contains("- progress: 87"));
    assert!(included.content.contains("## User Preferences"));

    // Verify the batch retrieve query carries task_id for WM.
    let app = Router::new().route(
        "/v1/memory/retrieve",
        post(|Json(body): Json<Value>| async move {
            let wm_query = body["queries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|q| q["name"] == "wm")
                .unwrap();
            assert_eq!(wm_query["task_id"], "task_42");
            Json(json!({"status": "success", "data": {"results": [
                {"name": "wm", "ok": true, "data": {"hits": [{"snippet": "Working Memory", "path": "wm/x.md", "line": 1}]}}
            ]}}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let byrag = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            format!("http://{addr}"),
            None,
            Duration::from_secs(5),
            0,
            true,
            true,
        )
        .unwrap(),
    );
    let batched = build_context_for(byrag.as_ref(), with_task).await.unwrap();
    assert!(batched.content.contains("## Working Memory"));
}

#[tokio::test(flavor = "multi_thread")]
async fn context_budget_prioritizes_stable_sections_dedups_and_reports_state() {
    let dir = tempfile::tempdir().unwrap();
    let backend = new_local(dir.path());
    backend
        .write(write_req(
            "preferences",
            "",
            json!({"key": "theme", "value": "dark", "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "semantic",
            "STABLE_FACT_ALPHA",
            json!({}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "stm",
            "VOLATILE_STM_BETA",
            json!({"conversation_id": "conv1", "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap();

    let mut req = ctx_req();
    req.max_chars = 400;
    req.query = "STABLE_FACT_ALPHA".into();
    let ctx = build_context_for(&backend, req).await.unwrap();
    // Python MemoryClient.build_context with max_chars=400 on this fixture has no
    // system_prompt and no stm_summary (STM read -> [{}] -> no STM section), so it
    // formats to 333 chars and does not truncate at all (verified with Python
    // create_app TestClient + MemoryClient.build_context).
    assert_eq!(
        ctx.content.chars().count(),
        333,
        "canonical section text should fit within 400 without truncation: {}",
        ctx.content
    );
    assert!(!ctx.content.ends_with("\n..."));
    assert!(ctx.content.contains("## User Preferences"));
    assert!(ctx.content.contains("## Relevant Semantic Facts"));
    assert!(ctx.content.contains("STABLE_FACT_ALPHA"));
    assert!(!ctx.content.contains("## Recent Conversation Memory"));
    assert!(!ctx.content.contains("VOLATILE_STM_BETA"));

    // Python `max_chars` truncation is `content[:max_chars].rstrip() + "\n..."`.
    let mut trunc_req = ctx_req();
    trunc_req.max_chars = 310;
    trunc_req.query = "STABLE_FACT_ALPHA".into();
    let trunc_ctx = build_context_for(&backend, trunc_req).await.unwrap();
    assert!(trunc_ctx.content.chars().count() <= 314);
    assert!(trunc_ctx.content.ends_with("\n..."));
    assert!(trunc_ctx.content.contains("## User Preferences"));
    assert!(!trunc_ctx.content.contains("STABLE_FACT_ALPHA"));

    let mut empty_req = ctx_req();
    empty_req.query = "no_such_memory".into();
    empty_req.include_preferences = false;
    empty_req.include_stm = false;
    empty_req.include_semantic = false;
    empty_req.include_graph = false;
    let empty = build_context_for(&backend, empty_req).await.unwrap();
    assert_eq!(empty.state, "empty");
    assert!(!empty.prefix_stable);

    // Python _format_hits_context does not dedup identical snippets across hits
    // and formats sources as ` (path:line)`.
    let app = Router::new().route(
        "/v1/memory/retrieve",
        post(|| async {
            Json(json!({"status": "success", "data": {"results": [
                {"name": "preferences", "ok": true, "data": {}},
                {"name": "stm", "ok": true, "data": []},
                {"name": "semantic", "ok": true, "data": {"hits": [
                    {"snippet": "duplicate fact", "path": "memory/a.md", "line": 1, "entry_id": "e1"},
                    {"snippet": "duplicate fact", "path": "memory/a.md", "line": 1, "entry_id": "e1"}
                ]}},
                {"name": "graph", "ok": true, "data": {"hits": []}}
            ]}}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let byrag = Arc::new(
        amf_memory_core::ByragHttpBackend::new(
            reqwest::Client::new(),
            format!("http://{addr}"),
            None,
            Duration::from_secs(5),
            0,
            true,
            true,
        )
        .unwrap(),
    );
    let mut src_req = ctx_req();
    src_req.include_sources = true;
    let with_sources = build_context_for(byrag.as_ref(), src_req).await.unwrap();
    assert_eq!(
        with_sources.content.matches("duplicate fact").count(),
        2,
        "Python does not dedup identical snippets across hits"
    );
    assert!(with_sources.content.contains("(memory/a.md:1)"));
    assert!(!with_sources.content.contains("am:entry:"));
    assert!(!with_sources.prefix_stable);
}

#[tokio::test(flavor = "multi_thread")]
async fn byrag_http_filters_expired_entries_in_search_and_retrieve() {
    let app = Router::new()
        .route(
            "/v1/memory/search",
            post(|| async {
                Json(json!({"status": "success", "data": {"hits": [
                    {"snippet": "expired_sem", "metadata": {"tier": "wm", "expires_at_s": 1.0}},
                    {"snippet": "fresh_sem", "metadata": {"tier": "wm", "expires_at_s": 9999999999.0}}
                ]}}))
            }),
        )
        .route(
            "/v1/memory/retrieve",
            post(|| async {
                Json(json!({"status": "success", "data": {"results": [
                    {"name": "wm", "ok": true, "data": {"expired_key": "v", "metadata": {"tier": "wm", "expires_at_s": 1.0}}},
                    {"name": "semantic", "ok": true, "data": {"hits": [
                        {"snippet": "expired_hit", "metadata": {"tier": "wm", "expires_at_s": 1.0}},
                        {"snippet": "fresh_hit", "metadata": {"tier": "wm", "expires_at_s": 9999999999.0}}
                    ]}}
                ]}}))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let byrag = amf_memory_core::ByragHttpBackend::new(
        reqwest::Client::new(),
        format!("http://{addr}"),
        None,
        Duration::from_secs(5),
        0,
        true,
        true,
    )
    .unwrap();

    let hits = byrag.search(search_req("x")).await.unwrap();
    assert_eq!(hits["hits"].as_array().unwrap().len(), 1);
    assert_eq!(hits["hits"][0]["snippet"], "fresh_sem");

    let retrieve_data = byrag
        .retrieve(amf_contract::RetrieveRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            timeout_ms: None,
            queries: vec![
                RetrieveQuery::new("wm", "read"),
                RetrieveQuery::new("semantic", "search"),
            ],
        })
        .await
        .expect("batch retrieve should succeed");
    assert_eq!(
        retrieve_data.results.len(),
        2,
        "expired hits must not drop the whole lane"
    );
    let pref = retrieve_data
        .results
        .iter()
        .find(|r| r.name == "wm")
        .unwrap();
    assert!(
        pref.ok && (pref.data.is_none() || pref.data.as_ref() == Some(&json!({}))),
        "expired preference payload must be filtered without failing the lane: {pref:?}"
    );
    let sem = retrieve_data
        .results
        .iter()
        .find(|r| r.name == "semantic")
        .unwrap();
    let sem_data = sem.data.as_ref().unwrap();
    assert_eq!(sem_data["hits"].as_array().unwrap().len(), 1);
    assert_eq!(sem_data["hits"][0]["snippet"], "fresh_hit");
}

#[test]
fn dual_profile_detection_warns_and_resolves_single_authority() {
    // Mutating process env is safe in this binary only (single test in this file touches env).
    std::env::set_var("AGENT_MEMORY_FILE_ROOT", "/tmp/amf_dual_local");
    std::env::set_var("AGENT_MEMORY_BYRAG_BASE_URL", "http://127.0.0.1:9999");
    assert!(dual_profile_configured());
    assert_eq!(
        ensure_single_authoritative_profile(Some("simple")).unwrap(),
        "simple"
    );
    std::env::remove_var("AGENT_MEMORY_FILE_ROOT");
    std::env::remove_var("AGENT_MEMORY_BYRAG_BASE_URL");
    assert!(!dual_profile_configured());
}

#[tokio::test(flavor = "multi_thread")]
async fn local_vectors_persist_in_sqlite_across_restart_and_rebuild() {
    let app = Router::new().route(
        "/v1/embeddings",
        post(|Json(body): Json<Value>| async move {
            let texts = body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let s = t.as_str().unwrap_or("");
                    // Orthogonal axes so vector similarity picks the intended doc
                    // even when lexical tokens do not overlap.
                    let vec = if s.contains("alpha_vec_marker") || s == "query_one" {
                        json!([1.0, 0.0, 0.0])
                    } else if s.contains("beta_vec_marker") || s == "query_two" {
                        json!([0.0, 1.0, 0.0])
                    } else {
                        json!([0.0, 0.0, 1.0])
                    };
                    json!({"index": i, "embedding": vec})
                })
                .collect();
            Json(json!({"data": data}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let make_backend =
        || {
            let base = format!("http://{addr}");
            new_local(dir.path()).with_embedder_for_test(Arc::new(
                amf_clients::JinaClient::from_urls(reqwest::Client::new(), &base, None, "m", "r"),
            ))
        };

    let first = make_backend();
    first
        .write(write_req(
            "semantic",
            "alpha_vec_marker",
            json!({}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    first
        .write(write_req(
            "semantic",
            "beta_vec_marker",
            json!({}),
            "svc",
            "service",
        ))
        .await
        .unwrap();

    // Vector-only query (no shared lexical tokens) must find beta_vec_marker.
    let mut q2 = search_req("query_two");
    q2.top_k = 1;
    let r1 = first.search(q2.clone()).await.unwrap();
    assert_eq!(r1["hits"][0]["snippet"], "beta_vec_marker", "{r1}");

    // Rebuild from Markdown (which stores no vectors) must preserve vectors in SQLite.
    let _env_guard = ENV_LOCK.lock().await;
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "1");
    first.rebuild_index("t", "w").await.unwrap();
    std::env::remove_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED");
    let r1_after_rebuild = first.search(q2.clone()).await.unwrap();
    assert_eq!(
        r1_after_rebuild["hits"][0]["snippet"], "beta_vec_marker",
        "rebuild must not wipe persisted vectors: {r1_after_rebuild}"
    );

    // Fresh LocalFileBackend instance loads vectors from SQLite on startup.
    drop(first);
    let second = make_backend();
    let r2 = second.search(q2.clone()).await.unwrap();
    assert_eq!(
        r2["hits"][0]["snippet"], "beta_vec_marker",
        "new backend instance must restore persisted vectors from SQLite: {r2}"
    );
    let r_alpha = second
        .search({
            let mut s = search_req("query_one");
            s.top_k = 1;
            s
        })
        .await
        .unwrap();
    assert_eq!(r_alpha["hits"][0]["snippet"], "alpha_vec_marker");

    // Delete removes the vector from SQLite so a new instance cannot hit it.
    let beta_path = r2["hits"][0]["path"].as_str().unwrap().to_string();
    second
        .delete(amf_contract::DeleteRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: beta_path,
            entry_id: None,
            key: None,
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
        })
        .await
        .unwrap();
    drop(second);
    let third = make_backend();
    let r_after_delete = third.search(q2).await.unwrap();
    assert!(
        r_after_delete["hits"]
            .as_array()
            .unwrap()
            .iter()
            .all(|h| h["snippet"] != "beta_vec_marker"),
        "deleted vector must not be resurrected from SQLite: {r_after_delete}"
    );
}

fn read_tier(
    tier: &str,
    conv: Option<&str>,
    task: Option<&str>,
    user: &str,
    role: &str,
    uid: &str,
) -> ReadRequest {
    ReadRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        tier: tier.into(),
        conversation_id: conv.map(str::to_string),
        task_id: task.map(str::to_string),
        user_id: Some(uid.to_string()),
        key: None,
        query: None,
        limit: Some(10),
        top_k: None,
        scopes: None,
        actor_user_id: Some(user.to_string()),
        actor_role: Some(role.to_string()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_stm_wm_paths_read_back_with_strict_owner_rbac() {
    let dir = tempfile::tempdir().unwrap();
    let backend = new_local(dir.path());
    // Seed canonical data first so the workspace directory + SQLite index exist.
    backend
        .write(write_req(
            "stm",
            "scoped checkpoint",
            json!({"conversation_id": "conv_scoped", "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap();

    let ws_root = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && e.file_name().to_string_lossy().starts_with("t_")
        })
        .unwrap()
        .path();

    // Legacy unhashed paths (`stm/{conversation_id}.md`, `wm/{task_id}.md`).
    std::fs::create_dir_all(ws_root.join("stm")).unwrap();
    std::fs::create_dir_all(ws_root.join("wm")).unwrap();
    std::fs::write(
        ws_root.join("stm/conv_legacy.md"),
        concat!(
            "<!-- am:entry {\"id\":\"s_legacy_a\",\"tier\":\"stm\",\"user_id\":\"alice\",\"stm_summary\":{\"final_answer\":\"legacy alice summary\"}} -->\n",
            "alice legacy checkpoint\n",
            "<!-- am:entry {\"id\":\"s_legacy_b\",\"tier\":\"stm\",\"user_id\":\"mallory\",\"stm_summary\":{\"final_answer\":\"mallory secret summary\"}} -->\n",
            "mallory legacy checkpoint\n"
        ),
    )
    .unwrap();
    std::fs::write(
        ws_root.join("wm/task_legacy.md"),
        concat!(
            "<!-- am:entry {\"id\":\"w_legacy_a\",\"tier\":\"wm\",\"user_id\":\"alice\",\"state\":{\"step\":7}} -->\n",
            "```json\n{\"step\":7}\n```\n"
        ),
    )
    .unwrap();
    std::fs::write(
        ws_root.join("wm/task_mallory.md"),
        concat!(
            "<!-- am:entry {\"id\":\"w_legacy_m\",\"tier\":\"wm\",\"user_id\":\"mallory\",\"state\":{\"secret\":true}} -->\n",
            "```json\n{\"secret\":true}\n```\n"
        ),
    )
    .unwrap();

    // Alice reads her legacy STM and WM state via fallback paths.
    let stm = backend
        .read(read_tier(
            "stm",
            Some("conv_legacy"),
            None,
            "alice",
            "user",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(
        stm,
        json!([{"final_answer": "legacy alice summary"}]),
        "{stm}"
    );

    let wm = backend
        .read(read_tier(
            "wm",
            None,
            Some("task_legacy"),
            "alice",
            "user",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(wm, json!({"step": 7}), "{wm}");

    // Bob (non-privileged) cannot request Alice's legacy WM or STM (403).
    let err_wm = backend
        .read(read_tier(
            "wm",
            None,
            Some("task_legacy"),
            "bob",
            "user",
            "alice",
        ))
        .await
        .unwrap_err();
    assert_eq!(err_wm.status, 403);
    let err_stm = backend
        .read(read_tier(
            "stm",
            Some("conv_legacy"),
            None,
            "bob",
            "user",
            "alice",
        ))
        .await
        .unwrap_err();
    assert_eq!(err_stm.status, 403);

    // Even a privileged actor reading as another user cannot read legacy WM owned by mallory
    // when requesting alice's namespace? Privileged owner resolves to requested `alice`, while
    // task_mallory.md is owned by mallory -> must return 403, never mallory's state.
    let cross_owner = backend
        .read(read_tier(
            "wm",
            None,
            Some("task_mallory"),
            "service",
            "service",
            "alice",
        ))
        .await;
    assert_eq!(cross_owner.unwrap_err().status, 403);
}

#[tokio::test(flavor = "multi_thread")]
async fn stats_index_stale_reflects_real_disk_drift() {
    let dir = tempfile::tempdir().unwrap();
    let backend = new_local(dir.path());
    backend
        .write(write_req(
            "semantic",
            "stale_stats_seed fact",
            json!({}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    backend
        .search(search_req("stale_stats_seed"))
        .await
        .unwrap();
    let st_clean = backend.stats("t", "w").await.unwrap();
    assert_eq!(
        st_clean["file_first"]["index"]["stale"], false,
        "{st_clean}"
    );

    // External Markdown append makes the derived index stale on disk.
    let ws_root = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .find(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .unwrap()
        .path();
    let p = ws_root.join("memory/external_stale.md");
    std::fs::write(
        &p,
        "<!-- am:entry {\"id\":\"stale_md_1\",\"tier\":\"semantic\"} -->\nnew external fact\n",
    )
    .unwrap();
    // Force mtime strictly later than SQLite/WAL mtime.
    let future = std::time::SystemTime::now() + Duration::from_secs(5);
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.set_modified(future).unwrap();

    // Cached stats must also reflect on-disk staleness without requiring a write.
    let st_cached_dirty = backend.stats("t", "w").await.unwrap();
    assert_eq!(
        st_cached_dirty["file_first"]["index"]["stale"], true,
        "{st_cached_dirty}"
    );
    let fresh = new_local(dir.path());
    let st_dirty = fresh.stats("t", "w").await.unwrap();
    assert_eq!(st_dirty["file_first"]["index"]["stale"], true, "{st_dirty}");
}

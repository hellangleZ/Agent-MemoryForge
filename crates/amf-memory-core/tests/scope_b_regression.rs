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
        scope: if matches!(tier, "preferences" | "stm") {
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
        ..Default::default()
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
        ..Default::default()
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
        ..Default::default()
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

    // Legacy wm/ and graph/ Markdown files on disk are NEVER surfaced by search or stats.
    std::fs::create_dir_all(ws_root.join("wm/alice")).unwrap();
    std::fs::write(
        ws_root.join("wm/alice/legacy_task.md"),
        "<!-- am:entry {\"id\":\"legacy_wm_1\",\"tier\":\"wm\",\"user_id\":\"alice\"} -->\nreconcile_wm_secret legacy task state\n",
    )
    .unwrap();
    std::fs::create_dir_all(ws_root.join("graph/relations")).unwrap();
    std::fs::write(
        ws_root.join("graph/relations/2027-01-01.md"),
        "<!-- am:entry {\"id\":\"legacy_g_1\",\"tier\":\"graph\",\"subject\":\"alpha\",\"relation\":\"uses\",\"obj\":\"rust\"} -->\nreconcile_graph_secret triple\n",
    )
    .unwrap();
    stale.reconcile_all_workspaces().unwrap();
    assert!(
        stale
            .search(search_req("reconcile_wm_secret"))
            .await
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty(),
        "legacy wm file must not be searchable"
    );
    assert!(
        stale
            .search(search_req("reconcile_graph_secret"))
            .await
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty(),
        "legacy graph file must not be searchable"
    );
    let st = stale.stats("t", "w").await.unwrap();
    assert!(
        st.get("wm").is_none() && st.get("knowledge_graph").is_none(),
        "stats must not expose wm or knowledge_graph: {st}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn ttl_expires_on_all_three_canonical_tiers() {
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
            "preferences",
            "",
            json!({"key": "fresh_theme", "value": "light", "user_id": "alice", "expires_at_s": future}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "stm",
            "ttl_stm_expired",
            json!({"conversation_id": "c_ttl_exp", "user_id": "alice", "expires_at_s": past}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    backend
        .write(write_req(
            "stm",
            "ttl_stm_fresh",
            json!({"conversation_id": "c_ttl_fresh", "user_id": "alice", "expires_at_s": future}),
            "alice",
            "user",
        ))
        .await
        .unwrap();

    let sem = backend
        .search(search_req("ttl_semantic_fresh"))
        .await
        .unwrap();
    assert_eq!(sem["hits"].as_array().unwrap().len(), 1);
    let sem_expired = backend
        .search(search_req("ttl_semantic_expired"))
        .await
        .unwrap();
    assert_eq!(
        sem_expired["hits"].as_array().unwrap().len(),
        0,
        "TTL-expired semantic must be excluded from search: {sem_expired}"
    );

    let pref_expired = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            key: Some("expired_theme".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        pref_expired,
        Value::Null,
        "expired preference must not be readable"
    );
    let pref_fresh = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            key: Some("fresh_theme".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(pref_fresh, json!("light"));

    let stm_exp = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "stm".into(),
            conversation_id: Some("c_ttl_exp".into()),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        stm_exp.as_array().map(Vec::is_empty).unwrap_or(false),
        "expired stm must be excluded: {stm_exp}"
    );
    let stm_fresh = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "stm".into(),
            conversation_id: Some("c_ttl_fresh".into()),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(stm_fresh.as_array().map(Vec::len), Some(1), "{stm_fresh}");

    let ctx = build_context_for(&backend, ctx_req()).await.unwrap();
    assert!(ctx.content.contains("## Relevant Semantic Facts"));
    assert!(ctx.content.contains("ttl_semantic_fresh unique_token_s2"));
    let mut ctx_exp = ctx_req();
    ctx_exp.query = "ttl_semantic_expired".into();
    let ctx_exp = build_context_for(&backend, ctx_exp).await.unwrap();
    assert!(
        !ctx_exp
            .content
            .contains("ttl_semantic_expired unique_token_s1"),
        "expired semantic must not appear in context: {}",
        ctx_exp.content
    );

    // Write with ttl_s=1 on stm expires via ttl_s -> expires_at_s metadata after 1.1s.
    backend
        .write(write_req(
            "stm",
            "ttl_short_lived_stm_token",
            json!({"conversation_id": "c_ttl_short", "user_id": "alice", "ttl_s": 1}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(1150)).await;
    let stm_after = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "stm".into(),
            conversation_id: Some("c_ttl_short".into()),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        stm_after.as_array().map(Vec::is_empty).unwrap_or(false),
        "ttl_s=1 stm must expire after 1.15s: {stm_after}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn wm_and_graph_rejected_and_legacy_context_flags_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let backend = new_local(dir.path());
    let wm_err = backend
        .write(write_req(
            "wm",
            "",
            json!({"task_id": "task_42", "state": {"progress": 87}, "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap_err();
    assert_eq!(wm_err.status, 422);
    let g_err = backend
        .write(write_req(
            "graph",
            "",
            json!({"subject": "a", "relation": "uses", "obj": "b", "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap_err();
    assert_eq!(g_err.status, 422);
    let wm_read_err = backend
        .read(ReadRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            tier: "wm".into(),
            task_id: Some("task_42".into()),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(wm_read_err.status, 422);
    // target: "wm" / "graph" on write also rejected.
    for bad_target in ["wm", "graph"] {
        let mut r = write_req(
            "stm",
            "hello",
            json!({"conversation_id": "c_t", "user_id": "alice"}),
            "alice",
            "user",
        );
        r.target = Some(bad_target.into());
        assert_eq!(backend.write(r).await.unwrap_err().status, 422);
    }
    // Explicit tiers: ["wm"] on search rejected with 422.
    let mut sreq = search_req("hello");
    sreq.tiers = Some(vec!["wm".into()]);
    assert_eq!(backend.search(sreq).await.unwrap_err().status, 422);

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

    // include_wm=true and include_graph=true with task_id are ignored (no wm/graph lane).
    let mut legacy_flags = ctx_req();
    legacy_flags.include_wm = true;
    legacy_flags.include_graph = true;
    legacy_flags.task_id = Some("task_42".into());
    let ctx = build_context_for(&backend, legacy_flags.clone())
        .await
        .unwrap();
    assert!(!ctx.content.contains("Working Memory"), "{ctx:?}");
    assert!(!ctx.content.contains("Knowledge Graph"), "{ctx:?}");
    assert!(ctx.content.contains("## User Preferences"));
    assert!(ctx.stable_prefix.contains("## User Preferences"));

    // When stm and semantic are disabled, content has only preferences -> prefix_stable = true.
    let mut stable_only = legacy_flags.clone();
    stable_only.include_stm = false;
    stable_only.include_semantic = false;
    let st_ctx = build_context_for(&backend, stable_only).await.unwrap();
    assert!(
        st_ctx.prefix_stable,
        "preferences-only content must be cache-stable: {st_ctx:?}"
    );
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
    // Plain-content STM (no stm_summary) now renders its body text rather than [{}] disappearing.
    assert!(ctx.content.contains("## User Preferences"));
    assert!(ctx.content.contains("## Recent Conversation Memory"));
    assert!(ctx.content.contains("VOLATILE_STM_BETA"));
    assert!(ctx.content.contains("## Relevant Semantic Facts"));
    assert!(ctx.content.contains("STABLE_FACT_ALPHA"));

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
                    {"tier": "semantic", "snippet": "duplicate fact", "path": "memory/a.md", "line": 1, "entry_id": "e1"},
                    {"tier": "semantic", "snippet": "duplicate fact", "path": "memory/a.md", "line": 1, "entry_id": "e1"}
                ]}}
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
                    {"tier": "semantic", "snippet": "expired_sem", "metadata": {"tier": "semantic", "text": "expired_sem", "expires_at_s": 1.0}},
                    {"tier": "semantic", "snippet": "fresh_sem", "metadata": {"tier": "semantic", "text": "fresh_sem", "expires_at_s": 9999999999.0}}
                ]}}))
            }),
        )
        .route(
            "/v1/memory/retrieve",
            post(|| async {
                Json(json!({"status": "success", "data": {"results": [
                    {"name": "preferences", "ok": true, "data": {"expired_key": "v"}},
                    {"name": "semantic", "ok": true, "data": {"hits": [
                        {"tier": "semantic", "snippet": "expired_hit", "metadata": {"tier": "semantic", "text": "expired_hit", "expires_at_s": 1.0}},
                        {"tier": "semantic", "snippet": "fresh_hit", "metadata": {"tier": "semantic", "text": "fresh_hit", "expires_at_s": 9999999999.0}}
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

    let mut pref_q = RetrieveQuery::new("preferences", "read");
    pref_q.tier = Some("preferences".into());
    let retrieve_data = byrag
        .retrieve(amf_contract::RetrieveRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            timeout_ms: None,
            queries: vec![pref_q, RetrieveQuery::new("semantic", "search")],
        })
        .await
        .expect("batch retrieve should succeed");
    assert_eq!(
        retrieve_data.results.len(),
        2,
        "expired hits must not drop the whole lane"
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
        ..Default::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_stm_paths_read_back_canonical_and_removed_wm_graph_hidden() {
    use amf_memory_core::canonical::STM_DATA_KEYS;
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

    // Legacy unhashed paths (`stm/{conversation_id}.md`) + removed `wm/`/`graph/` files.
    std::fs::create_dir_all(ws_root.join("stm")).unwrap();
    std::fs::create_dir_all(ws_root.join("wm")).unwrap();
    std::fs::create_dir_all(ws_root.join("graph/relations")).unwrap();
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
        "<!-- am:entry {\"id\":\"w_legacy_a\",\"tier\":\"wm\",\"user_id\":\"alice\"} -->\nlegacy wm secret step\n",
    )
    .unwrap();
    std::fs::write(
        ws_root.join("graph/relations/legacy.md"),
        "<!-- am:entry {\"id\":\"g_legacy_a\",\"tier\":\"graph\"} -->\nlegacy graph secret triple\n",
    )
    .unwrap();
    // Index search auto-reconciles stale workspace files; no explicit env-gated rebuild needed.

    // Alice reads her legacy STM via fallback path -> canonical 15-key item with summary from final_answer.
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
    let items = stm.as_array().unwrap();
    assert_eq!(
        items.len(),
        1,
        "mallory private STM must be filtered out: {stm}"
    );
    assert_eq!(items[0]["summary"], "legacy alice summary", "{items:?}");
    assert_eq!(items[0]["content"], "legacy alice summary");
    assert_eq!(items[0].as_object().unwrap().len(), STM_DATA_KEYS.len());
    assert_eq!(items[0]["entry_id"], "s_legacy_a");

    // Removed wm/ and graph/ files are NEVER surfaced via /read, /get or /search.
    for tier in ["wm", "graph"] {
        assert_eq!(
            backend
                .read(read_tier(
                    tier,
                    None,
                    Some("task_legacy"),
                    "alice",
                    "user",
                    "alice"
                ))
                .await
                .unwrap_err()
                .status,
            422
        );
    }
    let get_wm = backend
        .get(amf_contract::GetRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: "wm/task_legacy.md".into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await;
    assert!(get_wm.is_err(), "get on legacy wm path must be rejected");

    // Bob (non-privileged) cannot request Alice's legacy STM (403).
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

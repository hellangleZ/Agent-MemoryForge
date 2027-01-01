use amf_contract::{
    ContextRequest, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, SearchRequest,
    WriteRequest,
};
use amf_memory_core::{build_context_for, LocalConfig, LocalFileBackend};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use std::time::Duration;

fn test_backend() -> (tempfile::TempDir, Arc<LocalFileBackend>) {
    let dir = tempfile::tempdir().unwrap();
    let b = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    (dir, b)
}

fn write_req(
    tenant: &str,
    ws: &str,
    tier: &str,
    content: &str,
    meta: Value,
    actor: &str,
    role: &str,
) -> WriteRequest {
    WriteRequest {
        tenant_id: tenant.into(),
        workspace_id: ws.into(),
        tier: tier.into(),
        scope: "user".into(),
        content: content.into(),
        metadata: meta.as_object().cloned().unwrap_or(Map::new()),
        target: None,
        conversation_id: meta
            .get("conversation_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        task_id: meta
            .get("task_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        user_id: meta
            .get("user_id")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        key: None,
        value: None,
        subject: None,
        relation: None,
        obj: None,
        state: None,
        ttl_s: None,
        actor_user_id: Some(actor.into()),
        actor_role: Some(role.into()),
    }
}

fn read_pref_req(key: &str, actor: &str, role: &str) -> ReadRequest {
    ReadRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        tier: "preferences".into(),
        conversation_id: None,
        task_id: None,
        user_id: Some("alice".into()),
        key: Some(key.into()),
        query: None,
        limit: None,
        top_k: None,
        scopes: None,
        actor_user_id: Some(actor.into()),
        actor_role: Some(role.into()),
    }
}

fn delete_req(path: &str, entry_id: Option<&str>, actor: &str, role: &str) -> DeleteRequest {
    DeleteRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        path: path.into(),
        key: None,
        entry_id: entry_id.map(str::to_string),
        actor_user_id: Some(actor.into()),
        actor_role: Some(role.into()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn preference_cjk_key_write_read_and_upsert() {
    let (_dir, b) = test_backend();
    assert_eq!(amf_memory_core::normalize_pref_key("  语言  "), "语言");
    assert_eq!(amf_memory_core::normalize_pref_key("   "), "");

    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "",
        json!({"key": " 语言  ", "value": "中文"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    assert_eq!(
        b.read(read_pref_req("语言", "alice", "user"))
            .await
            .unwrap(),
        json!("中文")
    );

    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "",
        json!({"key": "语言", "value": "English"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    assert_eq!(
        b.read(read_pref_req(" 语言 ", "alice", "user"))
            .await
            .unwrap(),
        json!("English")
    );

    let all = b.read(read_pref_req("", "alice", "user")).await.unwrap();
    assert_eq!(all["语言"], json!("English"));
    assert_eq!(all.as_object().unwrap().len(), 1);

    let err = b
        .write(write_req(
            "t1",
            "w1",
            "preferences",
            "",
            json!({"key": " \t\n "}),
            "alice",
            "user",
        ))
        .await
        .unwrap_err();
    assert_eq!(err.status, 422);
}

#[tokio::test(flavor = "multi_thread")]
async fn preference_top_level_key_value_fallback_and_metadata_precedence() {
    let (_dir, b) = test_backend();
    let mut top_only = write_req(
        "t1",
        "w1",
        "preferences",
        "中文",
        json!({}),
        "alice",
        "user",
    );
    top_only.key = Some("语言".into());
    top_only.value = Some(json!("zh-CN"));
    b.write(top_only).await.unwrap();
    assert_eq!(
        b.read(read_pref_req("语言", "alice", "user"))
            .await
            .unwrap(),
        json!("zh-CN")
    );

    let mut both = write_req(
        "t1",
        "w1",
        "preferences",
        "",
        json!({"key": "theme", "value": "dark"}),
        "alice",
        "user",
    );
    both.key = Some("ignored_top_key".into());
    both.value = Some(json!("light"));
    b.write(both).await.unwrap();
    assert_eq!(
        b.read(read_pref_req("theme", "alice", "user"))
            .await
            .unwrap(),
        json!("dark")
    );
    assert_eq!(
        b.read(read_pref_req("ignored_top_key", "alice", "user"))
            .await
            .unwrap(),
        Value::Null
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_by_entry_id_with_empty_or_omitted_path() {
    let (_dir, b) = test_backend();
    let semantic = b
        .write(write_req(
            "t1",
            "w1",
            "semantic",
            "entry id lookup target",
            json!({}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    let entry_id = semantic["entry_id"].as_str().unwrap().to_string();

    // A non-privileged user cannot delete another user's private entry by id.
    let pref = b
        .write(write_req(
            "t1",
            "w1",
            "preferences",
            "",
            json!({"key": "语言", "value": "中文", "user_id": "bob"}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    let pref_id = pref["entry_id"].as_str().unwrap().to_string();
    let err = b
        .delete(delete_req("", Some(&pref_id), "alice", "user"))
        .await
        .unwrap_err();
    assert_eq!(err.status, 403);

    // Empty path + entry_id deletes the entry and removes it from the index.
    b.delete(delete_req("", Some(&entry_id), "alice", "user"))
        .await
        .unwrap();
    let err = b
        .delete(delete_req("", Some(&entry_id), "alice", "user"))
        .await
        .unwrap_err();
    assert_eq!(err.status, 404);

    // Rebuild-free workspace scan also finds unindexed/on-disk entries if index was stale.
    let sem2 = b
        .write(write_req(
            "t1",
            "w1",
            "semantic",
            "second semantic entry",
            json!({}),
            "alice",
            "user",
        ))
        .await
        .unwrap();
    let sem2_id = sem2["entry_id"].as_str().unwrap().to_string();
    let mut omitted_path = delete_req("", Some(&sem2_id), "alice", "user");
    omitted_path.path = String::new();
    b.delete(omitted_path).await.unwrap();

    // Missing selector is a 400, never a 422 "Invalid path".
    let err = b
        .delete(delete_req("", None, "alice", "user"))
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    let err = b
        .delete(delete_req("   ", Some("  "), "alice", "user"))
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
    // key alone without path is still rejected (path is required to scope a preference key).
    let err = b
        .delete(DeleteRequest {
            path: "".into(),
            key: Some("语言".into()),
            ..delete_req("", None, "alice", "user")
        })
        .await
        .unwrap_err();
    assert_eq!(err.status, 400);
}

#[tokio::test(flavor = "multi_thread")]
async fn preference_write_requires_key_and_user_for_non_privileged() {
    let (_dir, b) = test_backend();
    let no_key = b
        .write(write_req(
            "t1",
            "w1",
            "preferences",
            "x",
            json!({}),
            "alice",
            "user",
        ))
        .await;
    assert_eq!(no_key.unwrap_err().status, 422);
    // Missing actor_user_id for non-privileged private write fails closed with 403
    let no_actor = b
        .write(write_req(
            "t1",
            "w1",
            "preferences",
            "x",
            json!({"key": "theme"}),
            "",
            "user",
        ))
        .await;
    assert_eq!(no_actor.unwrap_err().status, 403);
    // Target mismatch returns 422
    let mut bad_target = write_req("t1", "w1", "semantic", "x", json!({}), "svc", "service");
    bad_target.target = Some("stm".into());
    assert_eq!(b.write(bad_target).await.unwrap_err().status, 422);
}

#[tokio::test(flavor = "multi_thread")]
async fn preference_upsert_no_stale_hits() {
    let (_dir, b) = test_backend();
    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "favorite editor is neovim",
        json!({"key": "editor_preference", "value": "neovim", "user_id": "alice"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "favorite editor is zed",
        json!({"key": "editor_preference", "value": "zed", "user_id": "alice"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();

    let one = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            key: Some("editor_preference".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            task_id: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert_eq!(one, json!("zed"));

    let list = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            key: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            task_id: None,
            query: None,
            limit: Some(10),
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert_eq!(list["editor"], json!("zed"));
    assert_eq!(list.as_object().unwrap().len(), 1);

    let stale = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "neovim".into(),
            top_k: 10,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(
        stale["hits"].as_array().unwrap().len(),
        0,
        "old preference value must not appear in search"
    );

    let fresh = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "zed".into(),
            top_k: 10,
            tiers: Some(vec!["preferences".into()]),
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert!(!fresh["hits"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn chinese_search_graph_and_semantic_search_only() {
    let (_dir, b) = test_backend();
    b.write(write_req(
        "t1",
        "w1",
        "semantic",
        "发票报销系统在周三下午两点自动结算人民币费用",
        json!({}),
        "svc",
        "service",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "graph",
        "",
        json!({"subject": "李四", "relation": "负责", "obj": "财务结算平台"}),
        "svc",
        "service",
    ))
    .await
    .unwrap();

    let hits = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "报销系统 结算".into(),
            top_k: 5,
            tiers: Some(vec!["semantic".into()]),
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    let arr = hits["hits"].as_array().unwrap();
    assert!(!arr.is_empty(), "Chinese query should match semantic entry");
    assert_eq!(arr[0]["tier"], "semantic");
    assert!(arr[0]["snippet"].as_str().unwrap().contains("报销"));
    assert!(arr[0].get("memory_kind").is_some());

    let graph = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "李四 财务".into(),
            top_k: 5,
            tiers: Some(vec!["graph".into()]),
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(graph["hits"][0]["snippet"], "李四 -[负责]-> 财务结算平台");

    // semantic read is explicitly rejected: semantic is search-only
    let sem_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "semantic".into(),
            query: Some("报销".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await;
    assert_eq!(sem_read.unwrap_err().status, 422);

    // graph read via search shape returns hits envelope
    let graph_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "graph".into(),
            query: Some("李四".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            limit: Some(3),
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert!(!graph_read["hits"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn tenant_workspace_and_actor_isolation_enforced() {
    let (_dir, b) = test_backend();
    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "secret_alice",
        json!({"key": "token", "value": "secret_alice"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t2",
        "w1",
        "preferences",
        "secret_t2",
        json!({"key": "token", "value": "secret_t2"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();

    // Cross-user read within same workspace must fail closed with 403
    let bob_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            key: Some("token".into()),
            actor_user_id: Some("bob".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            task_id: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await;
    assert_eq!(bob_read.unwrap_err().status, 403);

    // Cross-workspace / cross-tenant search never leaks private or other-scope entries
    let cross = b
        .search(SearchRequest {
            tenant_id: "t2".into(),
            workspace_id: "w1".into(),
            query: "secret_alice".into(),
            top_k: 10,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(cross["hits"].as_array().unwrap().len(), 0);

    // Search as bob (non-privileged, wrong actor) must not see alice's private preference
    let bob_search = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "secret_alice".into(),
            top_k: 10,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("bob".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert_eq!(bob_search["hits"].as_array().unwrap().len(), 0);

    // Unauthenticated non-privileged actor cannot read private tier at all
    let no_actor = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            actor_user_id: None,
            actor_role: None,
            conversation_id: None,
            task_id: None,
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await;
    assert_eq!(no_actor.unwrap_err().status, 403);

    // Admin can read across users within their tenant
    let admin_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            key: Some("token".into()),
            actor_user_id: Some("root".into()),
            actor_role: Some("admin".into()),
            conversation_id: None,
            task_id: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert_eq!(admin_read, json!("secret_alice"));
}

#[tokio::test(flavor = "multi_thread")]
async fn stm_wm_get_and_ttl_behave() {
    let (_dir, b) = test_backend();
    b.write(write_req(
        "t1",
        "w1",
        "stm",
        "第一轮回答",
        json!({"conversation_id": "c1", "stm_summary": {"final_answer": "第一轮回答"}}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "stm",
        "第二轮回答",
        json!({"conversation_id": "c1", "stm_summary": {"final_answer": "第二轮回答"}}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    let stm = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "stm".into(),
            conversation_id: Some("c1".into()),
            user_id: Some("alice".into()),
            limit: Some(1),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            task_id: None,
            key: None,
            query: None,
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert_eq!(stm, json!([{"final_answer": "第二轮回答"}]));

    b.write(write_req(
        "t1",
        "w1",
        "wm",
        "",
        json!({"task_id": "t_a", "state": {"progress": 1}}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "wm",
        "",
        json!({"task_id": "t_a", "state": {"progress": 2}}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    let wm = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "wm".into(),
            task_id: Some("t_a".into()),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert_eq!(wm, json!({"progress": 2}));

    // Path traversal rejected
    let bad_get = b
        .get(GetRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            path: "../../etc/passwd.md".into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await;
    assert_eq!(bad_get.unwrap_err().status, 422);
}

#[tokio::test(flavor = "multi_thread")]
async fn delete_and_expiry_remove_stale_index_entries() {
    let (_dir, b) = test_backend();
    let res = b
        .write(write_req(
            "t1",
            "w1",
            "semantic",
            "ephemeral_code_42 project fact",
            json!({}),
            "svc",
            "service",
        ))
        .await
        .unwrap();
    let path = res["path"].as_str().unwrap().to_string();
    let before = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "ephemeral_code_42".into(),
            top_k: 5,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
        })
        .await
        .unwrap();
    assert_eq!(before["hits"].as_array().unwrap().len(), 1);

    b.delete(DeleteRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        path: path.clone(),
        key: None,
        entry_id: Some(res["entry_id"].as_str().unwrap().to_string()),
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
    })
    .await
    .unwrap();
    let after = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "ephemeral_code_42".into(),
            top_k: 5,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
        })
        .await
        .unwrap();
    assert_eq!(after["hits"].as_array().unwrap().len(), 0);

    b.write(write_req(
        "t1",
        "w1",
        "wm",
        "",
        json!({"task_id": "t_ttl", "state": {"x": 1}, "ttl_s": 1}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let expired = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "wm".into(),
            task_id: Some("t_ttl".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            conversation_id: None,
            user_id: None,
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
        })
        .await
        .unwrap();
    assert_eq!(expired, Value::Null);
}

#[tokio::test(flavor = "multi_thread")]
async fn build_context_formats_sections_and_bounds_chars() {
    let (_dir, b) = test_backend();
    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "dark",
        json!({"key": "theme", "value": "dark"}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "stm",
        "上周讨论了架构重构",
        json!({"conversation_id": "c9", "stm_summary": {"final_answer": "上周讨论了架构重构"}}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "semantic",
        "架构重构迁移到 Rust 服务",
        json!({}),
        "svc",
        "service",
    ))
    .await
    .unwrap();
    b.write(write_req(
        "t1",
        "w1",
        "graph",
        "",
        json!({"subject": "架构重构", "relation": "使用", "obj": "Rust"}),
        "svc",
        "service",
    ))
    .await
    .unwrap();

    let ctx = build_context_for(
        b.as_ref(),
        ContextRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "架构重构".into(),
            user_id: Some("alice".into()),
            conversation_id: Some("c9".into()),
            task_id: None,
            system_prompt: Some("You are an assistant.".into()),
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
            include_sources: true,
            fail_open: true,
            max_chars: 6000,
            max_search_queries: 2,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        },
    )
    .await
    .unwrap();
    assert_eq!(ctx.backend_calls, 4);
    assert_eq!(ctx.messages.len(), 1);
    assert_eq!(ctx.messages[0]["role"], "system");
    let content = &ctx.content;
    assert!(
        content.starts_with("You are an assistant.\n\n## Memory Use Rules"),
        "stable system prefix: {content}"
    );
    assert!(content.contains("## User Preferences\n- theme: dark"));
    assert!(content.contains("## Recent Conversation Memory"));
    assert!(content.contains("## Relevant Semantic Facts"));
    assert!(content.contains("## Knowledge Graph"));
    assert!(
        content.find("## User Preferences").unwrap()
            < content.find("## Recent Conversation Memory").unwrap()
            && content.find("## Recent Conversation Memory").unwrap()
                < content.find("## Relevant Semantic Facts").unwrap()
            && content.find("## Relevant Semantic Facts").unwrap()
                < content.find("## Knowledge Graph").unwrap(),
        "Python canonical section order prefs -> stm -> semantic -> graph: {content}"
    );
    assert!(content.contains("架构重构 -[使用]-> Rust"));

    let small = build_context_for(
        b.as_ref(),
        ContextRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "架构重构".into(),
            user_id: Some("alice".into()),
            conversation_id: Some("c9".into()),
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
            max_chars: 120,
            max_search_queries: 2,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        },
    )
    .await
    .unwrap();
    assert!(small.content.ends_with("\n..."));
}

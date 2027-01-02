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
        ..Default::default()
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
        ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(!fresh["hits"].as_array().unwrap().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn chinese_semantic_search_and_removed_graph_tier_rejected() {
    use amf_memory_core::canonical::SEMANTIC_DATA_KEYS;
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

    // graph tier write/search/read are explicitly rejected with 422.
    let graph_write = b
        .write(write_req(
            "t1",
            "w1",
            "graph",
            "",
            json!({"subject": "李四", "relation": "负责", "obj": "财务结算平台"}),
            "svc",
            "service",
        ))
        .await
        .unwrap_err();
    assert_eq!(graph_write.status, 422);
    assert!(
        graph_write.detail.contains("Unsupported tier"),
        "{graph_write:?}"
    );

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
            ..Default::default()
        })
        .await
        .unwrap();
    let arr = hits["hits"].as_array().unwrap();
    assert!(!arr.is_empty(), "Chinese query should match semantic entry");
    assert_eq!(arr[0]["tier"], "semantic");
    assert!(arr[0]["snippet"].as_str().unwrap().contains("报销"));
    assert!(arr[0].get("memory_kind").is_some());
    let data_keys: Vec<&str> = arr[0]["data"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for k in SEMANTIC_DATA_KEYS {
        assert!(
            data_keys.contains(&k),
            "missing semantic data key {k}: {data_keys:?}"
        );
    }
    assert_eq!(data_keys.len(), SEMANTIC_DATA_KEYS.len());
    assert!(arr[0]["data"]["text"].as_str().unwrap().contains("报销"));

    let graph_search = b
        .search(SearchRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "李四 财务".into(),
            top_k: 5,
            tiers: Some(vec!["graph".into()]),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(graph_search.status, 422);

    // semantic read is explicitly rejected: semantic is search-only
    let sem_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "semantic".into(),
            query: Some("报销".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await;
    assert_eq!(sem_read.unwrap_err().status, 422);

    // graph read is explicitly rejected (422)
    let graph_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "graph".into(),
            query: Some("李四".into()),
            ..Default::default()
        })
        .await;
    assert_eq!(graph_read.unwrap_err().status, 422);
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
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
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(admin_read, json!("secret_alice"));
}

#[tokio::test(flavor = "multi_thread")]
async fn stm_canonical_read_task_id_legacy_and_removed_wm_rejected() {
    use amf_memory_core::canonical::STM_DATA_KEYS;
    let (_dir, b) = test_backend();
    b.write(write_req(
        "t1",
        "w1",
        "stm",
        "第一轮回答",
        json!({"conversation_id": "c1", "stm_summary": {"final_answer": "第一轮回答"}, "task_id": "legacy_tag"}),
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
        json!({"conversation_id": "c1", "stm_summary": {"final_answer": "第二轮回答"}, "task_id": "legacy_tag"}),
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
            ..Default::default()
        })
        .await
        .unwrap();
    let items = stm.as_array().expect("stm read returns array");
    assert_eq!(items.len(), 1, "{stm}");
    assert_eq!(items[0]["summary"], "第二轮回答");
    assert_eq!(items[0]["content"], "第二轮回答");
    assert_eq!(items[0]["conversation_id"], "c1");
    let keys: Vec<&str> = items[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    for k in STM_DATA_KEYS {
        assert!(keys.contains(&k), "missing stm key {k} in {keys:?}");
    }
    assert_eq!(keys.len(), STM_DATA_KEYS.len());

    // wm write and read both return 422.
    let wm_write = b
        .write(write_req(
            "t1",
            "w1",
            "wm",
            "",
            json!({"task_id": "t_a", "state": {"progress": 1}, "user_id": "alice"}),
            "alice",
            "user",
        ))
        .await
        .unwrap_err();
    assert_eq!(wm_write.status, 422);
    let wm_read = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "wm".into(),
            task_id: Some("t_a".into()),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(wm_read.status, 422);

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
            ..Default::default()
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
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(after["hits"].as_array().unwrap().len(), 0);

    // TTL now applies to all 3 canonical tiers: preferences entry with ttl_s=1 expires on read.
    b.write(write_req(
        "t1",
        "w1",
        "preferences",
        "",
        json!({"key": "ttl_pref_theme", "value": "dark", "user_id": "alice", "ttl_s": 1}),
        "alice",
        "user",
    ))
    .await
    .unwrap();
    let before_exp = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            key: Some("ttl_pref_theme".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            user_id: Some("alice".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(before_exp, json!("dark"));
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let expired = b
        .read(ReadRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            tier: "preferences".into(),
            key: Some("ttl_pref_theme".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            user_id: Some("alice".into()),
            ..Default::default()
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

    // Legacy include_graph/include_wm flags and task_id are accepted and IGNORED.
    let ctx = build_context_for(
        b.as_ref(),
        ContextRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "架构重构".into(),
            user_id: Some("alice".into()),
            conversation_id: Some("c9".into()),
            task_id: Some("legacy_task".into()),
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
            include_wm: true,
            include_sources: true,
            fail_open: true,
            max_chars: 6000,
            max_search_queries: 2,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ctx.backend_calls, 3,
        "only 3 canonical lanes planned: {ctx:?}"
    );
    assert_eq!(ctx.messages.len(), 1);
    assert_eq!(ctx.messages[0]["role"], "system");
    let content = &ctx.content;
    assert!(
        content.starts_with("You are an assistant.\n\n## Memory Use Rules"),
        "stable system prefix: {content}"
    );
    assert!(content.contains("## User Preferences"));
    assert!(content.contains("theme"));
    assert!(content.contains("dark"));
    assert!(content.contains("## Recent Conversation Memory"));
    assert!(content.contains("## Relevant Semantic Facts"));
    assert!(
        !content.contains("Knowledge Graph"),
        "graph lane must be removed: {content}"
    );
    assert!(
        !content.contains("Working Memory"),
        "wm lane must be removed: {content}"
    );
    assert!(ctx.stable_prefix.contains("## User Preferences"));
    assert!(!ctx.stable_prefix.contains("Relevant Semantic Facts"));
    assert!(!ctx.stable_prefix.contains("Recent Conversation Memory"));
    assert!(ctx.dynamic_context.contains("## Relevant Semantic Facts"));
    assert!(
        content.find("## User Preferences").unwrap()
            < content.find("## Relevant Semantic Facts").unwrap()
            && content.find("## Relevant Semantic Facts").unwrap()
                < content.find("## Recent Conversation Memory").unwrap(),
        "section order prefs -> dynamic(semantic -> stm): {content}"
    );
    assert!(!ctx.prefix_stable);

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
            include_graph: false,
            include_wm: false,
            include_sources: false,
            fail_open: true,
            max_chars: 120,
            max_search_queries: 2,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert!(small.content.ends_with("\n..."));
}

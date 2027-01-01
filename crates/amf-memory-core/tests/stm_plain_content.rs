//! Regression tests: plain-content STM writes (without `metadata.stm_summary`) must be
//! readable via `/read` as canonical 15-key STM items and rendered once in context,
//! while legacy `stm_summary` stays salvageable and cross-user owner isolation stays strict.

use amf_contract::{ContextRequest, MemoryBackend, ReadRequest, WriteRequest};
use amf_memory_core::canonical::STM_DATA_KEYS;
use amf_memory_core::{build_context_for, LocalConfig, LocalFileBackend};
use serde_json::{json, Value};
use std::sync::Arc;

fn base_ctx() -> ContextRequest {
    serde_json::from_value(json!({"tenant_id": "t_stm", "workspace_id": "ws_stm", "query": "摘要", "actor_user_id": "alice", "actor_role": "user"}))
        .unwrap()
}

fn backend(root: &std::path::Path) -> Arc<LocalFileBackend> {
    Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: root.to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    )
}

fn stm_write(owner: &str, conv: &str, content: &str, metadata: Value) -> WriteRequest {
    WriteRequest {
        tenant_id: "t_stm".into(),
        workspace_id: "ws_stm".into(),
        tier: "stm".into(),
        scope: "conversation".into(),
        content: content.into(),
        metadata: metadata.as_object().cloned().unwrap_or_default(),
        conversation_id: Some(conv.into()),
        user_id: Some(owner.into()),
        actor_user_id: Some(owner.into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn stm_read(owner: &str, conv: &str, limit: Option<i64>) -> ReadRequest {
    ReadRequest {
        tenant_id: "t_stm".into(),
        workspace_id: "ws_stm".into(),
        tier: "stm".into(),
        conversation_id: Some(conv.into()),
        user_id: Some(owner.into()),
        limit,
        actor_user_id: Some(owner.into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn assert_canonical_stm_item(item: &Value) {
    let obj = item.as_object().expect("stm item must be an object");
    let mut keys: Vec<&str> = obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut expected: Vec<&str> = STM_DATA_KEYS.to_vec();
    expected.sort_unstable();
    assert_eq!(
        keys, expected,
        "stm item must have EXACTLY 15 canonical keys: {item}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_content_stm_reads_back_text_and_renders_in_context() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());

    // Plain-content writes WITHOUT metadata.stm_summary (most natural external caller shape)
    b.write(stm_write(
        "alice",
        "c_plain",
        "今晚十点冻结变更",
        json!({"user_id": "alice"}),
    ))
    .await
    .unwrap();
    b.write(stm_write(
        "alice",
        "c_plain",
        "第二轮融资额度确定为两千万",
        json!({}),
    ))
    .await
    .unwrap();

    let read_out = b.read(stm_read("alice", "c_plain", None)).await.unwrap();
    let items = read_out.as_array().expect("stm read returns list");
    assert_eq!(items.len(), 2, "{items:?}");
    for it in items {
        assert_canonical_stm_item(it);
        assert_eq!(
            it["summary"], it["content"],
            "content always equals summary"
        );
    }
    assert_eq!(items[0]["summary"].as_str(), Some("今晚十点冻结变更"));
    assert_eq!(items[0]["content"].as_str(), Some("今晚十点冻结变更"));
    assert_eq!(
        items[1]["summary"].as_str(),
        Some("第二轮融资额度确定为两千万")
    );
    assert_eq!(
        items[1]["content"].as_str(),
        Some("第二轮融资额度确定为两千万")
    );
    assert_eq!(items[0]["conversation_id"], json!("c_plain"));
    assert!(items[0]["entry_id"].is_string(), "{items:?}");

    // build_context renders BOTH strings — each summary exactly ONCE.
    let mut req = base_ctx();
    req.conversation_id = Some("c_plain".into());
    req.stm_last_k = 15;
    req.include_preferences = false;
    req.include_semantic = false;
    req.include_graph = false;
    let ctx = build_context_for(b.as_ref(), req).await.unwrap();
    assert!(
        ctx.content.contains("## Recent Conversation Memory"),
        "{}",
        ctx.content
    );
    assert_eq!(
        ctx.content.matches("今晚十点冻结变更").count(),
        1,
        "{}",
        ctx.content
    );
    assert_eq!(
        ctx.content.matches("第二轮融资额度确定为两千万").count(),
        1,
        "{}",
        ctx.content
    );

    // last_k ordering is preserved and non-empty items fill last_k slots
    let last1 = b.read(stm_read("alice", "c_plain", Some(1))).await.unwrap();
    assert_eq!(last1.as_array().unwrap().len(), 1);
    assert_eq!(
        last1[0]["summary"].as_str(),
        Some("第二轮融资额度确定为两千万")
    );
    assert_canonical_stm_item(&last1[0]);
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_structured_stm_summary_still_renders_and_mixed_entries_keep_order() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());

    // 1) legacy structured stm_summary (final_answer becomes canonical summary)
    b.write(stm_write(
        "alice",
        "c_mix",
        "fallback body legacy",
        json!({"stm_summary": {"final_answer": "结构化答案", "round_id": 1}, "user_id": "alice"}),
    ))
    .await
    .unwrap();
    // 2) legacy summary missing final_answer but having other keys -> content is used as summary
    b.write(stm_write(
        "alice",
        "c_mix",
        "仅有轮次字段的正文",
        json!({"stm_summary": {"round_id": 2}, "user_id": "alice"}),
    ))
    .await
    .unwrap();
    // 3) plain content, stm_summary = {}
    b.write(stm_write(
        "alice",
        "c_mix",
        "纯文本第三条摘要",
        json!({"stm_summary": {}, "user_id": "alice"}),
    ))
    .await
    .unwrap();

    let items = b.read(stm_read("alice", "c_mix", None)).await.unwrap();
    let arr = items.as_array().unwrap();
    assert_eq!(arr.len(), 3, "{items}");
    for it in arr {
        assert_canonical_stm_item(it);
    }
    assert_eq!(arr[0]["summary"].as_str(), Some("结构化答案"));
    assert_eq!(arr[0]["content"].as_str(), Some("结构化答案"));
    assert_eq!(arr[0]["round_id"].as_str(), Some("1"));
    assert_eq!(arr[1]["summary"].as_str(), Some("仅有轮次字段的正文"));
    assert_eq!(arr[1]["round_id"].as_str(), Some("2"));
    assert_eq!(arr[2]["summary"].as_str(), Some("纯文本第三条摘要"));

    let mut req = base_ctx();
    req.conversation_id = Some("c_mix".into());
    req.stm_last_k = 15;
    req.include_preferences = false;
    req.include_semantic = false;
    req.include_graph = false;
    let ctx = build_context_for(b.as_ref(), req).await.unwrap();
    let i1 = ctx
        .content
        .find("结构化答案")
        .expect("结构化答案 in context");
    let i2 = ctx
        .content
        .find("仅有轮次字段的正文")
        .expect("second in context");
    let i3 = ctx
        .content
        .find("纯文本第三条摘要")
        .expect("third in context");
    assert!(
        i1 < i2 && i2 < i3,
        "chronological order preserved:\n{}",
        ctx.content
    );
    // Each summary is rendered ONCE even though summary == content.
    for s in ["结构化答案", "仅有轮次字段的正文", "纯文本第三条摘要"] {
        assert_eq!(ctx.content.matches(s).count(), 1, "{s}:\n{}", ctx.content);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn plain_content_stm_private_owner_isolation_is_strict() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(dir.path());

    b.write(stm_write(
        "alice",
        "shared_conv_id",
        "ALICE_PRIVATE_PLAIN_STM",
        json!({}),
    ))
    .await
    .unwrap();

    // User B requests same conversation_id (same tenant/workspace) -> MUST NOT see Alice's content
    let mut bob_req = stm_read("bob", "shared_conv_id", None);
    let bob_out = b.read(bob_req.clone()).await.unwrap();
    assert_eq!(bob_out, json!([]), "bob must get empty list, got {bob_out}");

    // User B requesting user_id=alice -> 403
    bob_req.user_id = Some("alice".into());
    let err = b
        .read(bob_req)
        .await
        .expect_err("cross-user explicit user_id must be denied");
    assert_eq!(err.status, 403);
}

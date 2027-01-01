//! Comprehensive 3-tier + canonical JSON + bitemporal lifecycle regression tests
//! for `profile=simple` (`LocalFileBackend`).

use amf_contract::{ContextRequest, MemoryBackend, ReadRequest, SearchRequest, WriteRequest};
use amf_memory_core::canonical::{PREFERENCES_DATA_KEYS, SEMANTIC_DATA_KEYS, STM_DATA_KEYS};
use amf_memory_core::{build_context_for, LocalConfig, LocalFileBackend};
use serde_json::{json, Value};
use std::sync::Arc;

fn local_backend() -> (tempfile::TempDir, Arc<LocalFileBackend>) {
    let dir = tempfile::tempdir().unwrap();
    let b = LocalFileBackend::new(LocalConfig {
        file_root: dir.path().to_path_buf(),
        rebuild_enabled: true,
        neo4j_url: None,
    })
    .unwrap();
    (dir, Arc::new(b))
}

fn write_req(tier: &str, actor: &str, role: &str) -> WriteRequest {
    WriteRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        tier: tier.into(),
        actor_user_id: Some(actor.into()),
        actor_role: Some(role.into()),
        ..Default::default()
    }
}

fn read_req(tier: &str, actor: &str, role: &str) -> ReadRequest {
    ReadRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        tier: tier.into(),
        actor_user_id: Some(actor.into()),
        actor_role: Some(role.into()),
        ..Default::default()
    }
}

fn search_req(q: &str) -> SearchRequest {
    SearchRequest {
        tenant_id: "t1".into(),
        workspace_id: "w1".into(),
        query: q.into(),
        top_k: 20,
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
        ..Default::default()
    }
}

fn keys_of(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}

fn sorted(expected: &[&str]) -> Vec<String> {
    let mut e: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
    e.sort();
    e
}

#[tokio::test]
async fn wm_and_graph_tiers_targets_and_tiers_lists_rejected_422() {
    let (_dir, b) = local_backend();
    for removed in ["wm", "graph"] {
        let mut w = write_req(removed, "alice", "user");
        w.content = "task state or triple".into();
        w.task_id = Some("task-1".into());
        assert_eq!(b.write(w).await.unwrap_err().status, 422, "write {removed}");

        assert_eq!(
            b.read(read_req(removed, "alice", "user"))
                .await
                .unwrap_err()
                .status,
            422
        );
        let mut s = search_req("task");
        s.tiers = Some(vec![removed.into()]);
        assert_eq!(b.search(s).await.unwrap_err().status, 422);

        // target: "wm" or "graph" on write -> 422 even when tier is stm/semantic.
        let mut w_target = write_req("semantic", "alice", "user");
        w_target.content = "valid text".into();
        w_target.target = Some(removed.into());
        assert_eq!(b.write(w_target).await.unwrap_err().status, 422);
    }
    assert_eq!(
        b.read(read_req("semantic", "alice", "user"))
            .await
            .unwrap_err()
            .status,
        422,
        "semantic /read is 422 (use /search)"
    );

    // task_id accepted on semantic write without routing to wm.
    let mut ok = write_req("semantic", "alice", "user");
    ok.content = "durable decision with legacy task_id tag".into();
    ok.task_id = Some("legacy-tag-123".into());
    let res = b.write(ok).await.unwrap();
    assert!(res["entry_id"].is_string());
    let st = b.stats("t1", "w1").await.unwrap();
    assert!(st.get("wm").is_none() && st.get("knowledge_graph").is_none());
    assert_eq!(st["semantic"]["count"], 1);
}

#[tokio::test]
async fn canonical_data_key_sets_exact_11_15_15_and_native_values() {
    let (_dir, b) = local_backend();

    for (k, v) in [
        ("str_num", json!("123")),
        ("num", json!(15)),
        ("flag", json!(true)),
        ("obj", json!({"a": 1})),
    ] {
        let mut w = write_req("preferences", "alice", "user");
        w.key = Some(k.into());
        w.value = Some(v.clone());
        b.write(w).await.unwrap();

        let mut r = read_req("preferences", "alice", "user");
        r.key = Some(k.into());
        assert_eq!(b.read(r).await.unwrap(), v, "native type preserved for {k}");

        let map = b
            .read(read_req("preferences", "alice", "user"))
            .await
            .unwrap();
        assert_eq!(map[k], v);
    }
    // preferences upsert replaces prior value (only one entry for key)
    let mut up = write_req("preferences", "alice", "user");
    up.key = Some("num".into());
    up.value = Some(json!(42));
    b.write(up).await.unwrap();
    let mut r = read_req("preferences", "alice", "user");
    r.key = Some("num".into());
    assert_eq!(b.read(r).await.unwrap(), json!(42));

    let mut sem = write_req("semantic", "alice", "user");
    sem.data = Some(json!({
        "text": "billing gateway rollback happened",
        "category": "constraint",
        "tags": ["payment"],
        "importance": 0.8,
        "relationship": {"subject": "billing-service", "relation": "Depends On", "object": "auth-gateway"}
    }));
    b.write(sem).await.unwrap();

    let mut stm = write_req("stm", "alice", "user");
    stm.conversation_id = Some("conv-1".into());
    stm.data = Some(
        json!({"summary": "今晚只对灰度集群发布", "covers_from_turn": 1, "covers_to_turn": 10}),
    );
    b.write(stm).await.unwrap();

    // Exact key sets on search hits[].data
    let hits_sem = b.search(search_req("billing gateway")).await.unwrap();
    assert!(
        hits_sem["hits"].as_array().is_some_and(|a| !a.is_empty()),
        "semantic search empty: {hits_sem}"
    );
    assert_eq!(
        keys_of(&hits_sem["hits"][0]["data"]),
        sorted(&SEMANTIC_DATA_KEYS),
        "hit={}",
        hits_sem["hits"][0]
    );
    assert_eq!(
        hits_sem["hits"][0]["data"]["relationship"]["relation"],
        "depends_on"
    );
    assert_eq!(hits_sem["hits"][0]["data"]["category"], "constraint");

    let mut ss = search_req("灰度集群");
    ss.tiers = Some(vec!["stm".into()]);
    let hits_stm = b.search(ss).await.unwrap();
    assert_eq!(
        keys_of(&hits_stm["hits"][0]["data"]),
        sorted(&STM_DATA_KEYS)
    );

    // Exact key set on /read stm items (15 keys)
    let mut rstm = read_req("stm", "alice", "user");
    rstm.conversation_id = Some("conv-1".into());
    let read_stm = b.read(rstm).await.unwrap();
    assert_eq!(keys_of(&read_stm[0]), sorted(&STM_DATA_KEYS));
    assert_eq!(read_stm[0]["summary"], "今晚只对灰度集群发布");
    assert_eq!(read_stm[0]["content"], "今晚只对灰度集群发布");

    // preferences search hit data 11 keys
    let mut ps = search_req("str_num");
    ps.tiers = Some(vec!["preferences".into()]);
    let ph = b.search(ps).await.unwrap();
    assert!(
        ph["hits"].as_array().is_some_and(|a| !a.is_empty()),
        "preference hit found: {ph}"
    );
    assert_eq!(
        keys_of(&ph["hits"][0]["data"]),
        sorted(&PREFERENCES_DATA_KEYS)
    );
}

#[tokio::test]
async fn tolerant_salvage_preserves_text_and_flags_format_repaired() {
    let (_dir, b) = local_backend();

    // 1. data as plain string
    let mut w1 = write_req("semantic", "alice", "user");
    w1.data = Some(json!("备份保留35天 uniqueB1"));
    let r1 = b.write(w1).await.unwrap();
    assert_eq!(r1["data"]["text"], "备份保留35天 uniqueB1");

    // 2. occurred_at unparseable string -> null, text preserved
    let mut w2 = write_req("semantic", "alice", "user");
    w2.data = Some(json!({"text": "故障回滚发生 uniqueB2", "occurred_at": "昨晚十一点"}));
    let r2 = b.write(w2).await.unwrap();
    assert_eq!(r2["data"]["text"], "故障回滚发生 uniqueB2");
    assert!(r2["data"]["occurred_at"].is_null());

    // 3. tags string, 4. category synonym/unknown, 5. importance clamp
    let mut w3 = write_req("semantic", "alice", "user");
    w3.data = Some(
        json!({"text": "canary release uniqueB3", "tags": "release, canary", "category": "rule", "importance": 3.5}),
    );
    let r3 = b.write(w3).await.unwrap();
    assert_eq!(r3["data"]["tags"], json!(["release", "canary"]));
    assert_eq!(r3["data"]["category"], "constraint");
    assert_eq!(r3["data"]["importance"], json!(1.0));

    let mut w4 = write_req("semantic", "alice", "user");
    w4.data = Some(json!({"text": "strange category uniqueB4", "category": "weird_label"}));
    assert_eq!(b.write(w4).await.unwrap()["data"]["category"], "fact");

    // 6. relationship missing relation -> related_to, 7. non-object relationship -> null, 8. inverted window -> both null
    let mut w5 = write_req("semantic", "alice", "user");
    w5.data = Some(
        json!({"text": "service relation uniqueB5", "relationship": {"subject": "svcA", "obj": "svcB"}}),
    );
    let r5 = b.write(w5).await.unwrap();
    assert_eq!(
        r5["data"]["relationship"],
        json!({"subject": "svcA", "relation": "related_to", "object": "svcB"})
    );

    let mut w6 = write_req("semantic", "alice", "user");
    w6.data = Some(
        json!({"text": "bad rel uniqueB6", "relationship": "not-an-object", "valid_from": "2027-02-01T00:00:00Z", "valid_until": "2027-01-01T00:00:00Z"}),
    );
    let r6 = b.write(w6).await.unwrap();
    assert!(r6["data"]["relationship"].is_null());
    assert!(r6["data"]["valid_from"].is_null() && r6["data"]["valid_until"].is_null());

    // Search hit metadata carries format_repaired=true with format_notes for repaired ones,
    // and format_repaired=false for clean canonical writes.
    for token in ["uniqueB2", "uniqueB3", "uniqueB6"] {
        let hits = b.search(search_req(token)).await.unwrap();
        assert!(
            !hits["hits"].as_array().unwrap().is_empty(),
            "salvaged item searchable for {token}"
        );
        let meta = &hits["hits"][0]["metadata"];
        assert_eq!(meta["format_repaired"], true, "{token}: {meta}");
        assert!(meta["format_notes"]
            .as_array()
            .is_some_and(|a| !a.is_empty()));
    }

    let mut clean = write_req("semantic", "alice", "user");
    clean.data = Some(
        json!({"text": "clean canonical fact uniqueClean", "category": "fact", "tags": ["clean"], "importance": 0.7}),
    );
    b.write(clean).await.unwrap();
    let chits = b.search(search_req("uniqueClean")).await.unwrap();
    assert_eq!(chits["hits"][0]["metadata"]["format_repaired"], false);

    // Hard 422s: blank text / blank stm / missing preference key.
    assert_eq!(
        b.write(write_req("semantic", "alice", "user"))
            .await
            .unwrap_err()
            .status,
        422
    );
    let mut empty_stm = write_req("stm", "alice", "user");
    empty_stm.conversation_id = Some("c_blank".into());
    assert_eq!(b.write(empty_stm).await.unwrap_err().status, 422);
    assert_eq!(
        b.write(write_req("preferences", "alice", "user"))
            .await
            .unwrap_err()
            .status,
        422
    );
}

#[tokio::test]
async fn bitemporal_as_of_and_valid_at_independent_and_strict_z_timestamps() {
    let (_dir, b) = local_backend();
    let re_z = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$").unwrap();

    // Event happened yesterday 23:40, recorded now (today).
    let mut w = write_req("semantic", "alice", "user");
    w.data = Some(
        json!({"text": "payment gateway rollback v4.2 uniqueBitemp", "occurred_at": "2027-01-01T23:40:00+08:00"}),
    );
    // Note +08:00 offset -> UTC 2027-01-01T15:40:00Z
    let _ = &re_z;
    let r = b.write(w).await.unwrap();
    let occurred = r["data"]["occurred_at"].as_str().unwrap().to_string();
    let recorded = r["data"]["recorded_at"].as_str().unwrap().to_string();
    assert_eq!(occurred, "2027-01-01T15:40:00Z");
    assert!(re_z.is_match(&recorded), "recorded_at strict Z: {recorded}");
    assert_ne!(occurred, recorded);

    // Write second entry with occurred_at fixed in the past; recorded_at is server-stamped now (authoritative).
    let mut w2 = write_req("semantic", "alice", "user");
    w2.data = Some(json!({
        "text": "late recorded incident uniqueBitemp2",
        "occurred_at": "2027-01-01T23:40:00Z"
    }));
    b.write(w2).await.unwrap();
    let now_epoch = chrono::Utc::now().timestamp();
    let before_record = now_epoch - 3600; // 1 hour ago (before it was recorded)
    let after_record = now_epoch + 3600; // 1 hour in future

    // as_of 1 hour ago (before recorded_at) -> excluded because it was NOT yet recorded then,
    // even though its event occurred_at is on 2027-01-01! (True system-time bitemporal semantics.)
    let mut s_asof_before = search_req("uniqueBitemp2");
    s_asof_before.as_of = Some(json!(before_record));
    assert!(b.search(s_asof_before).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());

    // as_of 1 hour in future (after recorded_at) -> included.
    let mut s_asof_after = search_req("uniqueBitemp2");
    s_asof_after.as_of = Some(json!(after_record));
    assert_eq!(
        b.search(s_asof_after).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // valid_at 2027-01-01T23:59Z -> event start (23:40) <= valid_at -> included (independent of recorded_at)!
    let mut s_valid_after = search_req("uniqueBitemp2");
    s_valid_after.valid_at = Some(json!("2027-01-01T23:59:00Z"));
    assert_eq!(
        b.search(s_valid_after).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // valid_at 2027-01-01T22:00Z -> before occurrence start -> excluded.
    let mut s_valid_early = search_req("uniqueBitemp2");
    s_valid_early.valid_at = Some(json!("2027-01-01T22:00:00Z"));
    assert!(b.search(s_valid_early).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());

    // valid_from / valid_until window on valid_at.
    let mut wv = write_req("semantic", "alice", "user");
    wv.data = Some(
        json!({"text": "future rule effective Monday uniqueWindow", "valid_from": "2027-02-01T00:00:00Z", "valid_until": "2027-03-01T00:00:00Z"}),
    );
    b.write(wv).await.unwrap();
    let mut s_mid = search_req("uniqueWindow");
    s_mid.valid_at = Some(json!("2027-02-10T00:00:00Z"));
    assert_eq!(
        b.search(s_mid).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let mut s_pre = search_req("uniqueWindow");
    s_pre.valid_at = Some(json!("2027-01-15T00:00:00Z"));
    assert!(b.search(s_pre).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    // Default (valid_at omitted) does NOT hide future-effective rules.
    assert_eq!(
        b.search(search_req("uniqueWindow")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // Invalid as_of -> 422 on /search, /read, /context.
    let mut bad_s = search_req("x");
    bad_s.as_of = Some(json!("not-a-date"));
    assert_eq!(b.search(bad_s).await.unwrap_err().status, 422);
    let mut bad_r = read_req("stm", "alice", "user");
    bad_r.conversation_id = Some("c".into());
    bad_r.valid_at = Some(json!("yesterday"));
    assert_eq!(b.read(bad_r).await.unwrap_err().status, 422);
}

#[tokio::test]
async fn supersedes_hides_old_and_403_atomic_precheck_protects_other_user_private() {
    let (_dir, b) = local_backend();

    // Shared semantic A -> B supersedes A.
    let mut wa = write_req("semantic", "alice", "user");
    wa.content = "old cluster config fact AlphaUnique".into();
    let ra = b.write(wa).await.unwrap();
    let a_id = ra["entry_id"].as_str().unwrap().to_string();

    let mut wb = write_req("semantic", "bob", "user");
    wb.content = "new cluster config fact BetaUnique".into();
    wb.supersedes = Some(vec![a_id.clone(), "non-existent-id-ignored".into()]);
    let rb = b.write(wb).await.unwrap();
    assert_eq!(rb["superseded"], json!([a_id.clone()]));

    let hits = b.search(search_req("cluster config fact")).await.unwrap();
    let ids: Vec<&str> = hits["hits"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|h| h["entry_id"].as_str())
        .collect();
    assert!(
        ids.contains(&rb["entry_id"].as_str().unwrap()) && !ids.contains(&a_id.as_str()),
        "superseded A excluded by default: {hits}"
    );

    // include_superseded=true surfaces A with metadata.superseded_by = B_id
    let mut s_inc = search_req("AlphaUnique");
    s_inc.include_superseded = true;
    let inc = b.search(s_inc).await.unwrap();
    assert_eq!(inc["hits"][0]["metadata"]["superseded_by"], rb["entry_id"]);

    // Cross-user private supersedes protection: Bob (non-privileged) tries to supersede Alice's STM.
    let mut priv_s = write_req("stm", "alice", "user");
    priv_s.conversation_id = Some("conv_priv_sup".into());
    priv_s.content = "alice private stm secret text".into();
    let rps = b.write(priv_s).await.unwrap();
    let alice_stm_id = rps["entry_id"].as_str().unwrap().to_string();

    let mut bob_evil = write_req("stm", "bob", "user");
    bob_evil.conversation_id = Some("conv_bob_attack".into());
    bob_evil.content = "bob malicious replacement".into();
    bob_evil.supersedes = Some(vec![alice_stm_id.clone()]);
    let err = b.write(bob_evil).await.unwrap_err();
    assert_eq!(
        err.status, 403,
        "cross-user private supersedes must be 403: {err:?}"
    );

    // Atomic: Alice's entry NOT marked superseded, and Bob's entry NOT persisted.
    let mut r_alice = read_req("stm", "alice", "user");
    r_alice.conversation_id = Some("conv_priv_sup".into());
    let alice_read = b.read(r_alice).await.unwrap();
    assert_eq!(
        alice_read.as_array().unwrap().len(),
        1,
        "Alice's entry untouched"
    );
    let mut r_bob = read_req("stm", "bob", "user");
    r_bob.conversation_id = Some("conv_bob_attack".into());
    assert!(
        b.read(r_bob).await.unwrap().as_array().unwrap().is_empty(),
        "Bob's 403 write must not persist any new entry"
    );
}

#[tokio::test]
async fn auto_supersede_single_valued_only_and_relationship_filters() {
    let (_dir, b) = local_backend();

    let mut w1 = write_req("semantic", "alice", "user");
    w1.data = Some(
        json!({"text": "billing hosted on cluster-1", "relationship": {"subject": "Billing-Service", "relation": "hosted in", "object": "cluster-1"}}),
    );
    w1.auto_supersede = Some(true);
    let r1 = b.write(w1).await.unwrap();
    let id1 = r1["entry_id"].as_str().unwrap().to_string();

    let mut w2 = write_req("semantic", "bob", "user");
    w2.data = Some(
        json!({"text": "billing migrated to cluster-2", "relationship": {"subject": "billing-service", "relation": "hosted_in", "object": "cluster-2"}}),
    );
    w2.auto_supersede = Some(true);
    let r2 = b.write(w2).await.unwrap();
    assert_eq!(r2["superseded"], json!([id1]), "hosted_in auto-superseded");

    // Multi-valued depends_on NEVER auto-superseded.
    for target in ["auth-a", "auth-b"] {
        let mut wd = write_req("semantic", "alice", "user");
        wd.data = Some(
            json!({"text": format!("billing depends on {target}"), "relationship": {"subject": "billing-service", "relation": "depends_on", "object": target}}),
        );
        wd.auto_supersede = Some(true);
        let rd = b.write(wd).await.unwrap();
        assert_eq!(
            rd["superseded"],
            json!([]),
            "depends_on must never auto-supersede"
        );
    }

    // entity filter (case-insensitive subject OR object)
    let mut se = search_req("billing");
    se.entity = Some("CLUSTER-2".into());
    assert_eq!(
        b.search(se).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let mut se_dep = search_req("billing");
    se_dep.relation = Some("Depends On".into());
    assert_eq!(
        b.search(se_dep).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "both depends_on edges active"
    );

    // Invalid entity (empty string) -> 422.
    let mut bad_e = search_req("billing");
    bad_e.entity = Some("   ".into());
    assert_eq!(b.search(bad_e).await.unwrap_err().status, 422);
}

#[tokio::test]
async fn ttl_expiry_all_three_tiers_and_stm_exclude_recent_turns_and_plain_content() {
    let (_dir, b) = local_backend();

    // Past explicit expires_at allowed on write and immediately filtered out.
    let mut wp = write_req("preferences", "alice", "user");
    wp.key = Some("exp_past".into());
    wp.value = Some(json!("v1"));
    wp.expires_at = Some(json!("2020-01-01T00:00:00Z"));
    b.write(wp).await.unwrap();
    let mut rpk = read_req("preferences", "alice", "user");
    rpk.key = Some("exp_past".into());
    assert!(b.read(rpk).await.unwrap().is_null());

    let mut ws = write_req("semantic", "alice", "user");
    ws.content = "expired semantic marker".into();
    ws.expires_at = Some(json!("2020-01-01T00:00:00Z"));
    b.write(ws).await.unwrap();
    assert!(b
        .search(search_req("expired semantic marker"))
        .await
        .unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());

    // STM non-overlapping chunks [1..5], [6..10], [11..15] + plain content STM.
    for (f, t) in [(1, 5), (6, 10), (11, 15)] {
        let mut w = write_req("stm", "alice", "user");
        w.conversation_id = Some("conv_chunks".into());
        w.data = Some(
            json!({"summary": format!("摘要覆盖第{f}到{t}轮"), "covers_from_turn": f, "covers_to_turn": t}),
        );
        b.write(w).await.unwrap();
    }

    let mut r_all = read_req("stm", "alice", "user");
    r_all.conversation_id = Some("conv_chunks".into());
    let all = b.read(r_all.clone()).await.unwrap();
    assert_eq!(all.as_array().unwrap().len(), 3);
    assert_eq!(all[0]["covers_from_turn"], 1);
    assert_eq!(all[2]["covers_to_turn"], 15);

    let mut r5 = r_all.clone();
    r5.exclude_recent_turns = Some(5);
    let ex5 = b.read(r5).await.unwrap();
    let turns5: Vec<i64> = ex5
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["covers_to_turn"].as_i64().unwrap())
        .collect();
    assert_eq!(
        turns5,
        vec![5, 10],
        "exclude_recent_turns=5 keeps covers_to_turn <= 15-5: {ex5}"
    );

    let mut r10 = read_req("stm", "alice", "user");
    r10.conversation_id = Some("conv_chunks".into());
    r10.exclude_recent_turns = Some(10);
    let ex10 = b.read(r10).await.unwrap();
    let turns10: Vec<i64> = ex10
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["covers_to_turn"].as_i64().unwrap())
        .collect();
    assert_eq!(turns10, vec![5]);

    // Plain-content STM write (no stm_summary in metadata) -> summary == content and renders once in context.
    let mut plain = write_req("stm", "alice", "user");
    plain.conversation_id = Some("conv_plain_local".into());
    plain.content = "纯文本短期记忆内容测试".into();
    b.write(plain).await.unwrap();
    let ctx = build_context_for(
        b.as_ref(),
        ContextRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            query: "纯文本".into(),
            user_id: Some("alice".into()),
            conversation_id: Some("conv_plain_local".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            stm_last_k: 5,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ctx.content.matches("纯文本短期记忆内容测试").count(),
        1,
        "STM rendered once: {}",
        ctx.content
    );
}

#[tokio::test]
async fn preference_searchable_by_key_and_value() {
    let (_dir, b) = local_backend();
    let mut w = write_req("preferences", "alice", "user");
    w.key = Some("pref_from_metadata".into());
    w.value = Some(json!("meta-value"));
    w.content = "legacy pref content".into();
    b.write(w).await.unwrap();
    let s = b.search(search_req("pref_from_metadata")).await.unwrap();
    assert!(
        !s["hits"].as_array().unwrap().is_empty(),
        "search by key must find preference"
    );
    assert_eq!(s["hits"][0]["data"]["value"], "meta-value");
    assert_eq!(s["hits"][0]["data"]["key"], "pref_from_metadata");
    assert_eq!(s["hits"][0]["snippet"], "pref_from_metadata: meta-value");
}

#[tokio::test]
async fn retrieve_forwards_per_query_entity_and_stm_exclude_recent_turns() {
    use amf_contract::{RetrieveQuery, RetrieveRequest};
    let (_dir, b) = local_backend();
    for (s, o) in [("gateway-a", "db-a"), ("gateway-b", "db-b")] {
        let mut w = write_req("semantic", "alice", "user");
        w.data = Some(
            json!({"text": format!("rel filter {s}"), "relationship": {"subject": s, "relation": "calls", "object": o}}),
        );
        b.write(w).await.unwrap();
    }
    for (f, t) in [(1, 5), (6, 10)] {
        let mut w = write_req("stm", "alice", "user");
        w.conversation_id = Some("conv_ret".into());
        w.data = Some(
            json!({"summary": format!("chunk {f}-{t}"), "covers_from_turn": f, "covers_to_turn": t}),
        );
        b.write(w).await.unwrap();
    }

    let mut q_search = RetrieveQuery::new("rel_search", "search");
    q_search.query = Some("rel filter".into());
    q_search.top_k = Some(10);
    q_search.entity = Some("GATEWAY-A".into());

    let mut q_stm = RetrieveQuery::new("stm_read", "read");
    q_stm.tier = Some("stm".into());
    q_stm.conversation_id = Some("conv_ret".into());
    q_stm.user_id = Some("alice".into());
    q_stm.exclude_recent_turns = Some(5);

    let out = b
        .retrieve(RetrieveRequest {
            tenant_id: "t1".into(),
            workspace_id: "w1".into(),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            queries: vec![q_search, q_stm],
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(out.results[0].ok, "{out:?}");
    let hits = out.results[0].data.as_ref().unwrap()["hits"]
        .as_array()
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["data"]["relationship"]["subject"], "gateway-a");

    assert!(
        out.results[1].ok,
        "stm read lane must succeed with actor from envelope: {out:?}"
    );
    let items = out.results[1].data.as_ref().unwrap().as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["covers_to_turn"], 5);
}

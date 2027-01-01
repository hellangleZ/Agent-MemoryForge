use amf_contract::{DeleteRequest, MemoryBackend, ReadRequest, SearchRequest, WriteRequest};
use amf_memory_core::{LocalConfig, LocalFileBackend};
use axum::{routing::post, Json, Router};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

#[path = "../src/pgvector.rs"]
mod pgvector;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn clean() -> Self {
        let keys = [
            "AGENT_MEMORY_INDEX_REBUILD_ENABLED",
            "AGENT_MEMORY_INDEX_AUTO_REBUILD",
            "AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_FAILURE",
            "AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_STALE",
            "AGENT_MEMORY_INDEX_AUTO_REBUILD_FAILURE_BACKOFF_S",
            "AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_COOLDOWN_S",
            "AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_CHECK_INTERVAL_S",
            "AGENT_MEMORY_GRAPH_ENABLED",
            "EMBEDDING_PROVIDER",
            "AGENT_MEMORY_VECTOR_ENABLED",
            "AGENT_MEMORY_VECTOR_BACKEND",
            "AGENT_MEMORY_PGVECTOR_DSN",
            "AGENT_MEMORY_POSTGRES_DSN",
            "AGENT_MEMORY_PGVECTOR_TABLE",
            "AGENT_MEMORY_PGVECTOR_DIM",
            "AZURE_EMBEDDING_BASE_URL",
            "AZURE_EMBEDDING_API_KEY",
            "AZURE_EMBEDDING_DEPLOYMENT",
            "NEO4J_HTTP_BASE_URL",
            "NEO4J_URI",
        ];
        let mut saved = Vec::new();
        for k in keys {
            saved.push((k, std::env::var(k).ok()));
            std::env::remove_var(k);
        }
        Self { saved }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, prev) in self.saved.drain(..).rev() {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

fn new_backend(root: &Path) -> LocalFileBackend {
    LocalFileBackend::new(LocalConfig {
        file_root: root.to_path_buf(),
        rebuild_enabled: false,
        neo4j_url: None,
    })
    .unwrap()
}

fn write_req(tier: &str, content: &str, meta: Value) -> WriteRequest {
    let obj = meta.as_object().cloned().unwrap_or_default();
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
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn search_req(query: &str) -> SearchRequest {
    SearchRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        query: query.into(),
        top_k: 5,
        tiers: None,
        scopes: None,
        memory_kinds: None,
        path_prefixes: None,
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
        ..Default::default()
    }
}

fn read_req(tier: &str) -> ReadRequest {
    ReadRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        tier: tier.into(),
        conversation_id: None,
        task_id: None,
        user_id: None,
        key: None,
        query: None,
        limit: None,
        top_k: None,
        scopes: None,
        actor_user_id: None,
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn format_md_entry(meta: &Value, content: &str) -> String {
    format!("<!-- am:entry {meta} -->\n{content}\n")
}

fn find_ws_dir(root: &Path) -> PathBuf {
    std::fs::read_dir(root)
        .unwrap()
        .flatten()
        .find(|e| {
            e.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && e.file_name().to_string_lossy().starts_with("t_")
        })
        .unwrap()
        .path()
}

fn list_md_contains(dir: &Path, needle: &str) -> bool {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && e.file_name().to_string_lossy() != ".index" {
                if list_md_contains(&p, needle) {
                    return true;
                }
            } else if p.extension().map(|x| x == "md").unwrap_or(false)
                && std::fs::read_to_string(&p)
                    .map(|t| t.contains(needle))
                    .unwrap_or(false)
            {
                return true;
            }
        }
    }
    false
}

#[tokio::test(flavor = "multi_thread")]
async fn preferences_read_rbac_matches_python_testclient() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());

    let err = b.read(read_req("preferences")).await.unwrap_err();
    assert_eq!(err.status, 403);
    assert_eq!(err.detail, "memory user scope denied");

    let mut r_alice_req = read_req("preferences");
    r_alice_req.user_id = Some("alice".into());
    assert_eq!(b.read(r_alice_req).await.unwrap_err().status, 403);

    let mut w = write_req("preferences", "", json!({"key": "color", "value": "blue"}));
    w.actor_user_id = None;
    w.actor_role = Some("service".into());
    assert_eq!(b.write(w).await.unwrap_err().status, 422);

    b.write(write_req(
        "preferences",
        "",
        json!({"key": "color", "value": "blue"}),
    ))
    .await
    .unwrap();

    let mut r = read_req("preferences");
    r.actor_user_id = Some("alice".into());
    assert_eq!(b.read(r).await.unwrap(), json!({"color": "blue"}));

    let mut rp = read_req("preferences");
    rp.actor_role = Some("service".into());
    assert_eq!(b.read(rp).await.unwrap(), json!({"color": "blue"}));
}

#[tokio::test(flavor = "multi_thread")]
async fn negative_cache_key_distinguishes_filters() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    b.write(write_req(
        "semantic",
        "uniquewordone fact",
        json!({"scope": "project"}),
    ))
    .await
    .unwrap();

    let mut q_scope = search_req("uniquewordone");
    q_scope.scopes = Some(vec!["nonexistent_scope".into()]);
    assert!(b.search(q_scope).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    let mut q_project = search_req("uniquewordone");
    q_project.scopes = Some(vec!["project".into()]);
    assert_eq!(
        b.search(q_project).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let mut q_kind = search_req("uniquewordone");
    q_kind.memory_kinds = Some(vec!["nonexistent_kind".into()]);
    assert!(b.search(q_kind).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    let mut q_kind_ok = search_req("uniquewordone");
    q_kind_ok.memory_kinds = Some(vec!["semantic_fact".into()]);
    assert_eq!(
        b.search(q_kind_ok).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let mut q_path = search_req("uniquewordone");
    q_path.path_prefixes = Some(vec!["other/".into()]);
    assert!(b.search(q_path).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    let mut q_path_ok = search_req("uniquewordone");
    q_path_ok.path_prefixes = Some(vec!["memory".into()]);
    assert_eq!(
        b.search(q_path_ok).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn corrupt_index_startup_write_and_auto_rebuild() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b1 = new_backend(dir.path());
    b1.write(write_req("semantic", "hello world durable fact", json!({})))
        .await
        .unwrap();
    assert_eq!(
        b1.search(search_req("hello")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // Seed a second healthy workspace with its real hashed workspace root.
    b1.write(WriteRequest {
        workspace_id: "other".into(),
        ..write_req("semantic", "healthy second workspace fact", json!({}))
    })
    .await
    .unwrap();
    assert_eq!(
        b1.search(SearchRequest {
            workspace_id: "other".into(),
            ..search_req("healthy")
        })
        .await
        .unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    drop(b1);

    let ws_dirs: Vec<PathBuf> = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(ws_dirs.len(), 2);
    let ws2 = ws_dirs
        .iter()
        .find(|p| {
            !p.join(".index/index.sqlite").as_os_str().is_empty() && {
                // Find which workspace holds the hello file.
                !list_md_contains(p, "hello world durable fact")
            }
        })
        .unwrap()
        .clone();
    let ws1 = ws_dirs.iter().find(|p| **p != ws2).unwrap().clone();
    // Remove ws2's derived SQLite so only startup reconciliation can make it searchable.
    std::fs::remove_file(ws2.join(".index/index.sqlite")).unwrap();
    for suf in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!(
            "{}{}",
            ws2.join(".index/index.sqlite").display(),
            suf
        ));
    }

    let sqlite_path = ws1.join(".index/index.sqlite");
    std::fs::write(&sqlite_path, b"not a sqlite database").unwrap();
    for suf in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(PathBuf::from(format!("{}{}", sqlite_path.display(), suf)));
    }

    let b2 = new_backend(dir.path());
    let reconciled = b2
        .reconcile_all_workspaces()
        .expect("startup reconcile must not fail");
    assert!(reconciled >= 1);
    assert_eq!(
        b2.search(SearchRequest {
            workspace_id: "other".into(),
            ..search_req("healthy")
        })
        .await
        .unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let err = b2.search(search_req("hello")).await.unwrap_err();
    assert_eq!(
        err.status, 503,
        "expected 503 on corrupt search, got {err:?}"
    );
    let w_res = b2
        .write(write_req("semantic", "write during corrupt ok", json!({})))
        .await
        .expect("write must succeed while index corrupt");
    assert!(w_res["path"].as_str().unwrap().ends_with(".md"));
    assert_eq!(
        std::fs::read(&sqlite_path).unwrap(),
        b"not a sqlite database"
    );
    assert_eq!(
        b2.search(search_req("hello")).await.unwrap_err().status,
        503
    );

    std::env::set_var("AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_FAILURE", "1");
    std::env::set_var("AGENT_MEMORY_INDEX_AUTO_REBUILD_FAILURE_BACKOFF_S", "0");
    let res = b2.search(search_req("hello")).await.unwrap();
    assert!(!res["hits"].as_array().unwrap().is_empty());
    assert_eq!(
        &std::fs::read(&sqlite_path).unwrap()[..15],
        b"SQLite format 3"
    );
    assert!(!b2.search(search_req("corrupt ok")).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn auto_rebuild_master_flag_and_stale_flag() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    b.write(write_req(
        "semantic",
        "stale_marker alpha content",
        json!({}),
    ))
    .await
    .unwrap();
    b.search(search_req("stale_marker")).await.unwrap();
    let ws = find_ws_dir(dir.path());
    let sqlite_path = ws.join(".index/index.sqlite");

    std::fs::write(&sqlite_path, b"corrupt database").unwrap();
    for suf in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{}", sqlite_path.display(), suf));
    }
    std::env::set_var("AGENT_MEMORY_INDEX_AUTO_REBUILD", "1");
    std::env::set_var("AGENT_MEMORY_INDEX_AUTO_REBUILD_FAILURE_BACKOFF_S", "0");
    assert_eq!(
        b.search(search_req("stale_marker")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    std::env::remove_var("AGENT_MEMORY_INDEX_AUTO_REBUILD");
    std::env::set_var("AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_STALE", "1");
    std::env::set_var("AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_COOLDOWN_S", "0");
    std::env::set_var(
        "AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_CHECK_INTERVAL_S",
        "0",
    );
    let p = ws.join("memory/external.md");
    std::fs::write(
        &p,
        format_md_entry(
            &json!({"id":"ext_stale","tier":"semantic","scope":"project"}),
            "external_beta_marker",
        ),
    )
    .unwrap();
    let future = std::time::SystemTime::now() + Duration::from_secs(10);
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.set_modified(future).unwrap();
    assert_eq!(
        b.search(search_req("external_beta_marker")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn rebuild_flag_is_dynamic_and_status_has_no_removed_graph_flag() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = LocalFileBackend::new(LocalConfig {
        file_root: dir.path().to_path_buf(),
        rebuild_enabled: true,
        neo4j_url: None,
    })
    .unwrap();
    b.write(write_req("semantic", "rebuild test fact", json!({})))
        .await
        .unwrap();

    assert_eq!(b.rebuild_index("t", "w").await.unwrap_err().status, 403);
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "1");
    let r = b.rebuild_index("t", "w").await.unwrap();
    assert_eq!(r["status"], "success");
    assert!(r["indexed_entries"].as_i64().unwrap() >= 1);
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "0");
    let err = b.rebuild_index("t", "w").await.unwrap_err();
    assert_eq!(err.status, 403);
    assert_eq!(err.detail, "Index rebuild disabled");
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "yes");
    assert!(b.rebuild_index("t", "w").await.is_ok());

    // The graph tier was removed: status no longer exposes a graph_enabled flag.
    std::env::set_var("AGENT_MEMORY_GRAPH_ENABLED", "true");
    let st = b.status().await;
    assert!(st.get("graph_enabled").is_none(), "status: {st}");
    assert_eq!(st["backend"], json!("file_first"));
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_preferences_merge_cleanup_and_limit_match_python() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());

    b.write(write_req(
        "preferences",
        "",
        json!({"key": "aaa_first", "value": 10}),
    ))
    .await
    .unwrap();
    let ws = find_ws_dir(dir.path());
    let legacy_dir = ws.join("preferences/alice");
    std::fs::create_dir_all(&legacy_dir).unwrap();
    std::fs::write(
        legacy_dir.join("alpha.md"),
        format_md_entry(
            &json!({"tier":"preferences","key":"shared_key","value":"from_legacy","user_id":"alice"}),
            "- shared_key",
        ),
    )
    .unwrap();
    std::fs::write(
        legacy_dir.join("legacy_only.md"),
        format_md_entry(
            &json!({"tier":"preferences","key":"legacy_only","value":"lv1","user_id":"alice"}),
            "- legacy_only",
        ),
    )
    .unwrap();
    std::fs::write(
        legacy_dir.join("other_owner.md"),
        format_md_entry(
            &json!({"tier":"preferences","key":"bob_secret","value":"secret","user_id":"bob"}),
            "- bob_secret",
        ),
    )
    .unwrap();
    b.write(write_req(
        "preferences",
        "",
        json!({"key": "shared_key", "value": "from_hashed"}),
    ))
    .await
    .unwrap();
    b.write(write_req(
        "preferences",
        "",
        json!({"key": "zzz_last", "value": 30}),
    ))
    .await
    .unwrap();

    let alice_list = |limit: Option<i64>| {
        let mut r = read_req("preferences");
        r.actor_user_id = Some("alice".into());
        r.limit = limit;
        r
    };
    assert_eq!(
        b.read(alice_list(None)).await.unwrap(),
        json!({"aaa_first": 10, "shared_key": "from_legacy", "zzz_last": 30, "legacy_only": "lv1"})
    );
    assert_eq!(
        b.read(alice_list(Some(1))).await.unwrap(),
        json!({"legacy_only": "lv1"})
    );
    assert_eq!(
        b.read(alice_list(Some(2))).await.unwrap(),
        json!({"zzz_last": 30, "legacy_only": "lv1"})
    );
    assert_eq!(
        b.read(alice_list(Some(0))).await.unwrap(),
        b.read(alice_list(None)).await.unwrap()
    );

    let mut key_read = alice_list(None);
    key_read.key = Some("shared_key".into());
    assert_eq!(b.read(key_read).await.unwrap(), json!("from_hashed"));

    let mut priv_read = read_req("preferences");
    priv_read.actor_role = Some("service".into());
    priv_read.limit = Some(2);
    assert_eq!(
        b.read(priv_read).await.unwrap(),
        json!({"aaa_first": 10, "zzz_last": 30})
    );

    b.write(write_req(
        "preferences",
        "",
        json!({"key": "legacy_only", "value": "lv2"}),
    ))
    .await
    .unwrap();
    assert!(!legacy_dir.join("legacy_only.md").exists());
    assert!(legacy_dir.join("other_owner.md").exists());
    assert_eq!(
        b.read(alice_list(Some(2))).await.unwrap(),
        json!({"shared_key": "from_legacy", "zzz_last": 30})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_stm_append_and_read_match_python() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    b.write(write_req(
        "preferences",
        "",
        json!({"key":"seed","value":1}),
    ))
    .await
    .unwrap();
    let ws = find_ws_dir(dir.path());
    std::fs::create_dir_all(ws.join("stm")).unwrap();
    std::fs::write(
        ws.join("stm/c_legacy.md"),
        format_md_entry(
            &json!({"id":"legacy_stm_1","user_id":"alice","stm_summary":{"final_answer":"legacy summary 1"},"tier":"stm","conversation_id":"c_legacy"}),
            "legacy summary 1",
        ),
    )
    .unwrap();
    let mut w = write_req(
        "stm",
        "new summary 2",
        json!({"conversation_id": "c_legacy", "stm_summary": {"final_answer": "new summary 2"}}),
    );
    w.conversation_id = Some("c_legacy".into());
    let out = b.write(w).await.unwrap();
    assert_eq!(out["path"], json!("stm/c_legacy.md"));
    assert_eq!(out["line_start"], json!(3));

    let mut r = read_req("stm");
    r.actor_user_id = Some("alice".into());
    r.conversation_id = Some("c_legacy".into());
    let got = b.read(r).await.unwrap();
    let items = got.as_array().expect("stm read returns canonical 15-key list");
    assert_eq!(items.len(), 2, "{got}");
    for it in items {
        assert_eq!(
            it.as_object().unwrap().len(),
            amf_memory_core::canonical::STM_DATA_KEYS.len(),
            "{it}"
        );
    }
    assert_eq!(items[0]["summary"], "legacy summary 1");
    assert_eq!(items[0]["content"], "legacy summary 1");
    assert_eq!(items[0]["entry_id"], "legacy_stm_1");
    assert_eq!(items[1]["summary"], "new summary 2");
    assert_eq!(items[1]["content"], "new summary 2");
    assert_eq!(items[1]["conversation_id"], "c_legacy");

    std::fs::write(
        ws.join("stm/c_mixed.md"),
        format!(
            "{}{}",
            format_md_entry(
                &json!({"user_id":"alice","stm_summary":{"final_answer":"A"}}),
                "A"
            ),
            format_md_entry(
                &json!({"user_id":"bob","stm_summary":{"final_answer":"B"}}),
                "B"
            )
        ),
    )
    .unwrap();
    let mut r_alice = read_req("stm");
    r_alice.actor_user_id = Some("alice".into());
    r_alice.conversation_id = Some("c_mixed".into());
    let alice_items = b.read(r_alice).await.unwrap();
    assert_eq!(alice_items.as_array().unwrap().len(), 1);
    assert_eq!(alice_items[0]["summary"], "A");
    let mut r_bob = read_req("stm");
    r_bob.actor_user_id = Some("bob".into());
    r_bob.conversation_id = Some("c_mixed".into());
    let bob_items = b.read(r_bob).await.unwrap();
    assert_eq!(bob_items.as_array().unwrap().len(), 1);
    assert_eq!(bob_items[0]["summary"], "B");
}

#[tokio::test(flavor = "multi_thread")]
async fn preference_metadata_canonical_keys_and_stm_summary_truthiness() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());

    let out = b
        .write(write_req(
            "preferences",
            "",
            json!({"key":"meta_k","value":"v","confidence":0.5,"source":"caller","ttl_s":0}),
        ))
        .await
        .unwrap();
    // Write response carries canonical preference data (11 keys).
    let wdata = out["data"].as_object().expect("write response data object");
    assert_eq!(wdata.len(), amf_memory_core::canonical::PREFERENCES_DATA_KEYS.len());
    assert_eq!(out["superseded"], json!([]));
    for k in ["key", "value", "type", "user_id", "entry_id"] {
        assert!(wdata.contains_key(k), "missing canonical key {k}: {wdata:?}");
    }
    assert_eq!(wdata["value"], json!("v"));
    assert_eq!(wdata["type"], json!("string"));
    let got = b
        .get(amf_contract::GetRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: out["path"].as_str().unwrap().into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    let text = got["content"].as_str().unwrap();
    let header = text
        .lines()
        .find(|l| l.starts_with("<!-- am:entry "))
        .unwrap();
    let meta: Map<String, Value> =
        serde_json::from_str(&header["<!-- am:entry ".len()..header.len() - 4]).unwrap();
    // Canonical mirrored fields + caller's custom business metadata are all preserved.
    for k in [
        "key", "value", "type", "user_id", "valid_from", "valid_until", "recorded_at",
        "created_at", "updated_at", "expires_at", "id", "confidence", "source",
    ] {
        assert!(meta.contains_key(k), "missing metadata key {k}: {meta:?}");
    }
    assert_eq!(meta["value"], json!("v"));
    assert_eq!(meta["confidence"], json!(0.5));
    assert_eq!(meta["user_id"], json!("alice"));
    // ttl_s <= 0 on supported tiers is salvaged (ignored) and no expiry is derived.
    assert!(meta["expires_at"].is_null());
    assert_eq!(meta["format_repaired"], json!(true), "ttl_s=0 must be repaired with a note");

    for (content, summary) in [
        ("plain1", Value::Null),
        ("str2", json!("not_a_dict")),
        ("dict3", json!({"final_answer": "third"})),
    ] {
        let mut meta = Map::new();
        meta.insert("conversation_id".into(), json!("conv_mix"));
        if !summary.is_null() {
            meta.insert("stm_summary".into(), summary);
        }
        b.write(write_req("stm", content, Value::Object(meta)))
            .await
            .unwrap();
    }
    let mut r = read_req("stm");
    r.actor_user_id = Some("alice".into());
    r.conversation_id = Some("conv_mix".into());
    let got = b.read(r.clone()).await.unwrap();
    let items = got.as_array().unwrap();
    assert_eq!(items.len(), 3, "{got}");
    let summaries: Vec<&str> = items
        .iter()
        .map(|it| it["summary"].as_str().unwrap_or(""))
        .collect();
    assert_eq!(summaries, vec!["plain1", "str2", "third"], "{got}");
    for it in items {
        assert_eq!(it["summary"], it["content"]);
        assert_eq!(it["conversation_id"], "conv_mix");
        assert_eq!(
            it.as_object().unwrap().len(),
            amf_memory_core::canonical::STM_DATA_KEYS.len(),
            "{it}"
        );
    }
    r.limit = Some(0);
    let got2 = b.read(r).await.unwrap();
    assert_eq!(got2.as_array().unwrap().len(), 3, "limit=0 falls back to default");
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_wm_graph_tiers_are_rejected_and_ttl_zero_salvaged() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());

    // wm / graph writes are rejected with 422 and never rerouted to canonical tiers.
    for removed in ["wm", "graph"] {
        let err = b
            .write(write_req(removed, "state content", json!({})))
            .await
            .unwrap_err();
        assert_eq!(err.status, 422, "{removed}");
        assert!(
            err.detail.contains("Unsupported tier"),
            "detail: {}",
            err.detail
        );
    }
    // No canonical files were created by rejected writes.
    let st = b.stats("t", "w").await.unwrap();
    assert_eq!(st["entries"], json!(0));
    assert!(st.get("wm").is_none());
    assert!(st.get("knowledge_graph").is_none());
    assert!(st.get("graph_enabled").is_none());

    // ttl_s <= 0 on supported tiers is tolerated (salvaged, not an error).
    for (tier, meta) in [
        ("preferences", json!({"key": "p_ttl0", "value": "v", "ttl_s": 0})),
        ("semantic", json!({"ttl_s": -3})),
        (
            "stm",
            json!({"conversation_id": "c_ttl0", "ttl_s": -1, "summary": "stm zero ttl"}),
        ),
    ] {
        let out = b
            .write(write_req(tier, if tier == "preferences" { "" } else { "zero ttl fact" }, meta))
            .await
            .unwrap_or_else(|e| panic!("{tier} ttl<=0 should be salvaged: {e:?}"));
        assert!(out["data"].is_object(), "{tier}: {out}");
        assert!(out["data"]["expires_at"].is_null(), "{tier}: no expiry derived: {out}");
    }

    // Explicit expires_at_s in the past is accepted on write and immediately filtered out.
    let sem = b
        .write(write_req(
            "semantic",
            "past_expiry_token fact",
            json!({"expires_at_s": 1.0}),
        ))
        .await
        .unwrap();
    assert_eq!(sem["data"]["expires_at"], json!("1970-01-01T00:00:01Z"));
    assert!(
        b.search(search_req("past_expiry_token"))
            .await
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty(),
        "past-expired semantic must be filtered from search"
    );
    let g = b
        .get(amf_contract::GetRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: sem["path"].as_str().unwrap().into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
        })
        .await
        .unwrap();
    assert!(g["content"]
        .as_str()
        .unwrap()
        .contains("past_expiry_token"));
}

#[tokio::test(flavor = "multi_thread")]
async fn ttl_metadata_salvage_on_canonical_tiers() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    // Positive integer ttl_s on each canonical tier derives canonical expires_at + expires_at_s.
    for (tier, content, meta) in [
        ("preferences", "", json!({"key": "p_ttl", "value": "v", "ttl_s": 60})),
        ("semantic", "ttl_semantic_token fact", json!({"ttl_s": 60})),
        (
            "stm",
            "ttl stm summary",
            json!({"conversation_id": "c_ttl_meta", "ttl_s": 60}),
        ),
    ] {
        let out = b
            .write(write_req(tier, content, meta))
            .await
            .unwrap_or_else(|e| panic!("{tier} ttl_s=60 failed: {e:?}"));
        let d = out["data"].as_object().expect("write data");
        let exp = d.get("expires_at").and_then(Value::as_str);
        assert!(exp.is_some(), "{tier}: expires_at missing: {out}");
        assert!(exp.unwrap().ends_with('Z'), "{tier}: strict Z: {out}");
        let got = b
            .get(amf_contract::GetRequest {
                tenant_id: "t".into(),
                workspace_id: "w".into(),
                path: out["path"].as_str().unwrap().into(),
                start_line: None,
                max_lines: None,
                actor_user_id: Some("alice".into()),
                actor_role: Some("user".into()),
            })
            .await
            .unwrap();
        let text = got["content"].as_str().unwrap().to_string();
        let line = text
            .lines()
            .find(|l| l.starts_with("<!-- am:entry "))
            .unwrap();
        let meta: Value =
            serde_json::from_str(&line["<!-- am:entry ".len()..line.len() - 4]).unwrap();
        assert_eq!(meta["ttl_s"], json!(60), "{tier}: {meta}");
        assert!(meta["expires_at_s"].as_i64().unwrap() > 0, "{tier}: {meta}");
        assert!(meta["expires_at"].as_str().unwrap().ends_with('Z'), "{tier}: {meta}");
        assert_eq!(meta["format_repaired"], json!(false), "{tier}: {meta}");
    }

    // Non-positive or non-integer ttl_s on supported tiers is ignored (salvaged) with a repair note.
    for (idx, bad_ttl) in [
        json!(true),
        json!(false),
        json!(0),
        json!(-5),
        json!("abc"),
        json!("10.2"),
        json!("-5"),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    {
        let out = b
            .write(write_req(
                "semantic",
                &format!("salvaged_ttl_token_{idx} info"),
                json!({"ttl_s": bad_ttl}),
            ))
            .await
            .unwrap_or_else(|e| panic!("ttl {bad_ttl} should be salvaged, got {e:?}"));
        assert!(out["data"]["expires_at"].is_null(), "ttl {bad_ttl}: {out}");
        if bad_ttl != Value::Null {
            let got = b
                .get(amf_contract::GetRequest {
                    tenant_id: "t".into(),
                    workspace_id: "w".into(),
                    path: out["path"].as_str().unwrap().into(),
                    start_line: None,
                    max_lines: None,
                    actor_user_id: Some("svc".into()),
                    actor_role: Some("service".into()),
                })
                .await
                .unwrap();
            let text = got["content"].as_str().unwrap();
            let last_line = text
                .lines()
                .filter(|l| l.starts_with("<!-- am:entry "))
                .last()
                .unwrap();
            let meta: Value =
                serde_json::from_str(&last_line["<!-- am:entry ".len()..last_line.len() - 4])
                    .unwrap();
            assert_eq!(meta["format_repaired"], json!(true), "ttl {bad_ttl}: {meta}");
            assert!(meta.get("ttl_s").is_none(), "ttl {bad_ttl} must be dropped: {meta}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn partial_delete_uses_entry_start_line_and_and_logic() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    let w1 = b
        .write(write_req("semantic", "firstentryalphaonly", json!({})))
        .await
        .unwrap();
    let w2 = b
        .write(write_req("semantic", "secondentrybetaonly", json!({})))
        .await
        .unwrap();
    assert_eq!(w1["path"], w2["path"]);
    let path = w1["path"].as_str().unwrap().to_string();
    b.delete(DeleteRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        path,
        key: None,
        entry_id: Some(w1["entry_id"].as_str().unwrap().to_string()),
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
    })
    .await
    .unwrap();
    assert!(
        b.search(search_req("firstentryalphaonly")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        b.search(search_req("secondentrybetaonly")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let got = b
        .get(amf_contract::GetRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: w2["path"].as_str().unwrap().into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
        })
        .await
        .unwrap();
    assert!(got["content"]
        .as_str()
        .unwrap()
        .contains("secondentrybetaonly"));
    assert!(!got["content"]
        .as_str()
        .unwrap()
        .contains("firstentryalphaonly"));
    let full = got["content"].as_str().unwrap();
    let expected_line = full
        .lines()
        .position(|l| l.starts_with("<!-- am:entry"))
        .unwrap() as i64
        + 1;
    let hits = b.search(search_req("secondentrybetaonly")).await.unwrap();
    assert_eq!(hits["hits"][0]["line"], json!(expected_line), "{full}");
}

#[tokio::test(flavor = "multi_thread")]
async fn workspace_cache_invalidation_evicts_stats_and_negative_cache() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());

    // Warm stats cache (count 0) and negative search cache (0 hits).
    let st0 = b.stats("t", "w").await.unwrap();
    assert_eq!(st0["file_first"]["files"], json!(0));
    assert!(b
        .search(search_req("cache_invalidation_marker"))
        .await
        .unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    let st0_again = b.stats("t", "w").await.unwrap();
    assert_eq!(st0_again["file_first"]["files"], json!(0));

    // Write immediately: without real invalidation, both negative_cache (500ms TTL)
    // and stats_cache would serve stale values.
    b.write(write_req(
        "semantic",
        "cache_invalidation_marker fact",
        json!({}),
    ))
    .await
    .unwrap();
    assert_eq!(
        b.search(search_req("cache_invalidation_marker"))
            .await
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "negative cache must be evicted immediately after write"
    );
    let st1 = b.stats("t", "w").await.unwrap();
    assert_eq!(
        st1["file_first"]["files"],
        json!(1),
        "stats cache must be evicted immediately after write"
    );

    // Warm negative cache for a second token, then rebuild index with flag on.
    assert!(b
        .search(search_req("rebuilt_external_token"))
        .await
        .unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "1");
    let ws = find_ws_dir(dir.path());
    std::fs::write(
        ws.join("memory/external_rebuild.md"),
        format_md_entry(
            &json!({"id":"ext_rb_1","tier":"semantic","scope":"project"}),
            "rebuilt_external_token from disk",
        ),
    )
    .unwrap();
    b.rebuild_index("t", "w").await.unwrap();
    assert_eq!(
        b.search(search_req("rebuilt_external_token"))
            .await
            .unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "negative cache must be evicted on rebuild_index"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn retrieve_runs_concurrently_preserving_order_and_error_isolation() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    for (key, val) in [("q0", "v0"), ("q1", "v1"), ("q2", "v2"), ("q3", "v3")] {
        b.write(write_req(
            "preferences",
            "",
            json!({"key": key, "value": val}),
        ))
        .await
        .unwrap();
    }

    let mut q_bad = amf_contract::RetrieveQuery::new("bad_kind", "unsupported_kind");
    q_bad.query = Some("x".into());
    let mut q0 = amf_contract::RetrieveQuery::new("first", "read");
    q0.tier = Some("preferences".into());
    q0.key = Some("q0".into());
    let mut q3 = amf_contract::RetrieveQuery::new("fourth", "read");
    q3.tier = Some("preferences".into());
    q3.key = Some("q3".into());
    let mut q_search = amf_contract::RetrieveQuery::new("search_pref", "read");
    q_search.tier = Some("preferences".into());
    q_search.key = Some("q1".into());

    let out = b
        .retrieve(amf_contract::RetrieveRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            queries: vec![q0, q_bad, q3, q_search],
            timeout_ms: Some(5000),
        })
        .await
        .unwrap();
    assert_eq!(out.results.len(), 4);
    assert_eq!(out.results[0].name, "first");
    assert!(out.results[0].ok);
    assert_eq!(out.results[0].data, Some(json!("v0")));
    assert_eq!(out.results[1].name, "bad_kind");
    assert!(!out.results[1].ok);
    assert_eq!(out.results[1].error.as_ref().unwrap()["status"], json!(400));
    assert_eq!(out.results[2].name, "fourth");
    assert!(out.results[2].ok);
    assert_eq!(out.results[2].data, Some(json!("v3")));
    assert_eq!(out.results[3].name, "search_pref");
    assert!(out.results[3].ok);
    assert_eq!(out.results[3].data, Some(json!("v1")));
    assert_eq!(out.backend_calls, 3);

    // 16 embedding-backed searches with a 60ms artificial embedding delay prove
    // bounded concurrency (8 in flight -> 2 batches ~ 120ms, NOT 16 x 60ms = 960ms).
    let app = Router::new().route(
        "/v1/embeddings",
        post(|Json(_body): Json<Value>| async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            Json(json!({"data": [{"index": 0, "embedding": [1.0, 0.0]}]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    std::env::set_var("AGENT_MEMORY_VECTOR_ENABLED", "1");
    let b_vec = new_backend(dir.path()).with_embedder_for_test(Arc::new(
        amf_clients::JinaClient::from_urls(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            None,
            "m",
            "r",
        ),
    ));
    let queries: Vec<amf_contract::RetrieveQuery> = (0..16)
        .map(|i| {
            let mut q = amf_contract::RetrieveQuery::new(format!("s{i}"), "search");
            q.query = Some(format!("vector_concurrent_query_unique_{i}"));
            q.top_k = Some(3);
            q
        })
        .collect();
    let start = std::time::Instant::now();
    let res = b_vec
        .retrieve(amf_contract::RetrieveRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
            queries,
            timeout_ms: Some(5000),
        })
        .await
        .unwrap();
    let elapsed = start.elapsed();
    assert_eq!(res.results.len(), 16);
    for (i, item) in res.results.iter().enumerate() {
        assert_eq!(
            item.name,
            format!("s{i}"),
            "result order must match input order"
        );
        assert!(item.ok);
    }
    assert!(
        elapsed < Duration::from_millis(600),
        "16 queries x 60ms embedding should overlap (8 concurrent), took {elapsed:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn partial_delete_preserves_multiline_entries_lines_and_vectors() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let app = Router::new().route(
        "/v1/embeddings",
        post(|Json(body): Json<Value>| async move {
            let texts = body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let s = t.as_str().unwrap_or("");
                    let v = if s.contains("first_anchor") || s == "q_first_vec" {
                        json!([1.0, 0.0, 0.0])
                    } else if s.contains("third_anchor") || s == "q_third_vec" {
                        json!([0.0, 1.0, 0.0])
                    } else {
                        json!([0.0, 0.0, 1.0])
                    };
                    json!({"index": i, "embedding": v})
                })
                .collect();
            Json(json!({"data": data}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let b = new_backend(dir.path()).with_embedder_for_test(Arc::new(
        amf_clients::JinaClient::from_urls(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            None,
            "m",
            "r",
        ),
    ));

    // Deliberately supply colliding metadata.id to verify path+line / doc_key handling.
    let w1 = b
        .write(write_req(
            "semantic",
            "first_anchor line one\nline two\n```json\n{\"k\": 1}\n```",
            json!({"id": "dup_id", "key": "first_item"}),
        ))
        .await
        .unwrap();
    let w2 = b
        .write(write_req(
            "semantic",
            "middle_to_delete multiline\nsecond line here",
            json!({"id": "dup_id", "key": "middle_item"}),
        ))
        .await
        .unwrap();
    let w3 = b
        .write(write_req(
            "semantic",
            "third_anchor content alpha\nbeta gamma delta",
            json!({"id": "third_unique", "key": "third_item"}),
        ))
        .await
        .unwrap();
    assert_eq!(w1["path"], w2["path"]);
    assert_eq!(w2["path"], w3["path"]);

    // Delete the middle entry by key.
    b.delete(DeleteRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        path: w2["path"].as_str().unwrap().into(),
        key: Some("middle_item".into()),
        entry_id: None,
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
    })
    .await
    .unwrap();

    // Rewritten file line positions.
    let full = b
        .get(amf_contract::GetRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: w1["path"].as_str().unwrap().into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("svc".into()),
            actor_role: Some("service".into()),
        })
        .await
        .unwrap()["content"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(full.contains("\"k\": 1"));
    assert!(!full.contains("middle_to_delete"));
    assert!(full.contains("beta gamma delta"));
    let lines: Vec<&str> = full.lines().collect();
    let line1_expected = lines
        .iter()
        .position(|l| l.starts_with("<!-- am:entry"))
        .unwrap() as i64
        + 1;
    let line3_expected = lines
        .iter()
        .rposition(|l| l.starts_with("<!-- am:entry"))
        .unwrap() as i64
        + 1;

    let h1 = b.search(search_req("first_anchor")).await.unwrap();
    assert_eq!(h1["hits"].as_array().unwrap().len(), 1, "{h1}");
    assert_eq!(h1["hits"][0]["line"], json!(line1_expected), "{h1}");
    assert!(h1["hits"][0]["snippet"]
        .as_str()
        .unwrap()
        .contains("first_anchor"));

    let h3 = b.search(search_req("third_anchor")).await.unwrap();
    assert_eq!(h3["hits"].as_array().unwrap().len(), 1, "{h3}");
    assert_eq!(h3["hits"][0]["line"], json!(line3_expected), "{h3}");
    // Caller-supplied metadata.id must never be persisted (it could overwrite other rows).
    assert_ne!(h3["hits"][0]["entry_id"], json!("third_unique"), "{h3}");
    let third_entry_id = h3["hits"][0]["entry_id"].as_str().unwrap().to_string();
    assert!(third_entry_id.len() >= 16, "{h3}");

    assert!(
        b.search(search_req("middle_to_delete")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // Vectors for remaining entries survive partial delete.
    let mut qv = search_req("q_third_vec");
    qv.top_k = 1;
    let vh = b.search(qv).await.unwrap();
    assert_eq!(vh["hits"][0]["entry_id"], json!(third_entry_id), "{vh}");

    // Also test partial delete by entry_id on remaining entry.
    b.delete(DeleteRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        path: w1["path"].as_str().unwrap().into(),
        key: None,
        entry_id: Some(third_entry_id.clone()),
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
    })
    .await
    .unwrap();
    assert!(b.search(search_req("third_anchor")).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(
        b.search(search_req("first_anchor")).await.unwrap()["hits"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn legacy_wm_files_on_disk_are_never_served_or_counted_and_stats_are_canonical() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());

    // Seed a canonical semantic entry so the workspace directory exists.
    b.write(write_req("semantic", "canonical_semantic_marker fact", json!({})))
        .await
        .unwrap();
    let ws = find_ws_dir(dir.path());

    // Pre-existing legacy WM + graph files written directly on disk.
    let wm_dir = ws.join("wm/alice");
    std::fs::create_dir_all(&wm_dir).unwrap();
    let wm_abs = wm_dir.join("task_exp_disk.md");
    let past = chrono::Utc::now().timestamp() as f64 - 100.0;
    std::fs::write(
        &wm_abs,
        format_md_entry(
            &json!({"id":"legacy_wm_1","tier":"wm","user_id":"alice","task_id":"task_exp_disk","expires_at_s": past}),
            "legacy_wm_secret_marker",
        ),
    )
    .unwrap();
    std::fs::create_dir_all(ws.join("graph/relations")).unwrap();
    std::fs::write(
        ws.join("graph/relations/2027-01-01.md"),
        format_md_entry(
            &json!({"id":"legacy_g_1","tier":"graph","subject":"a","relation":"uses","obj":"b"}),
            "legacy_graph_secret_marker",
        ),
    )
    .unwrap();

    // 1) Search never returns legacy wm/graph entries.
    for q in ["legacy_wm_secret_marker", "legacy_graph_secret_marker"] {
        assert!(
            b.search(search_req(q)).await.unwrap()["hits"]
                .as_array()
                .unwrap()
                .is_empty(),
            "legacy wm/graph must never be searchable: {q}"
        );
    }
    // 2) /read on removed tiers is 422 and never touches the legacy file.
    for tier in ["wm", "graph"] {
        let err = b.read(read_req(tier)).await.unwrap_err();
        assert_eq!(err.status, 422);
        assert!(err.detail.contains("Unsupported tier"), "{}", err.detail);
    }
    assert!(wm_abs.exists(), "read must never unlink legacy WM files");
    // 3) /get refuses removed-tier paths (path traversal protected -> 404).
    let get_wm = b
        .get(amf_contract::GetRequest {
            tenant_id: "t".into(),
            workspace_id: "w".into(),
            path: "wm/alice/task_exp_disk.md".into(),
            start_line: None,
            max_lines: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
        })
        .await;
    assert_eq!(get_wm.unwrap_err().status, 404);
    // 4) Stats count only canonical tiers; removed keys are gone.
    let st = b.stats("t", "w").await.unwrap();
    assert_eq!(st["semantic"]["count"], json!(1), "{st}");
    assert_eq!(st["stm"]["count"], json!(0), "{st}");
    assert_eq!(st["preferences"]["count"], json!(0), "{st}");
    assert_eq!(st["entries"], json!(1), "{st}");
    assert_eq!(st["ltm"]["count"], json!(1), "{st}");
    assert_eq!(st["file_first"]["files"], json!(1), "{st}");
    assert!(st.get("wm").is_none(), "{st}");
    assert!(st.get("knowledge_graph").is_none(), "{st}");
    assert!(st.get("graph_enabled").is_none(), "{st}");
    // 5) A rebuild from files also skips legacy wm/graph rows.
    std::env::set_var("AGENT_MEMORY_INDEX_REBUILD_ENABLED", "1");
    let rb = b.rebuild_index("t", "w").await.unwrap();
    assert_eq!(rb["indexed_entries"], json!(1), "{rb}");
    assert!(b.search(search_req("legacy_wm_secret_marker")).await.unwrap()["hits"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn azure_embedding_provider_sends_expected_payload_without_task_field() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let seen = Arc::new(tokio::sync::Mutex::new(Vec::<Value>::new()));
    let seen_clone = seen.clone();
    let app = Router::new().route(
        "/openai/deployments/embed/embeddings",
        post(move |Json(body): Json<Value>| {
            let s = seen_clone.clone();
            async move {
                s.lock().await.push(body);
                Json(json!({
                    "data": [
                        {"index": 1, "embedding": [0.0, 1.0, 0.0]},
                        {"index": 0, "embedding": [1.0, 0.0, 0.0]}
                    ]
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    std::env::set_var("EMBEDDING_PROVIDER", "azure");
    std::env::set_var(
        "AZURE_EMBEDDING_BASE_URL",
        format!("http://{addr}/openai/deployments/embed"),
    );
    std::env::set_var("AZURE_EMBEDDING_API_KEY", "azure-secret-key");
    std::env::set_var("AZURE_EMBEDDING_DEPLOYMENT", "text-embedding-3-large");
    std::env::set_var("AGENT_MEMORY_VECTOR_ENABLED", "1");

    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    b.write(write_req(
        "semantic",
        "vector fact about azure provider",
        json!({}),
    ))
    .await
    .unwrap();
    b.search(search_req("query azure provider")).await.unwrap();

    let calls = seen.lock().await;
    assert_eq!(
        calls.len(),
        2,
        "expected write + query azure embedding calls: {calls:?}"
    );
    for call in calls.iter() {
        assert_eq!(call["model"], json!("text-embedding-3-large"));
        assert!(call.get("task").is_none());
        assert!(call["input"].is_array());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn removed_graph_tier_makes_no_neo4j_or_disk_writes() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let received = Arc::new(tokio::sync::Mutex::new(0usize));
    let rc = received.clone();
    let app = Router::new().route(
        "/db/neo4j/tx/commit",
        post(move || {
            let rc = rc.clone();
            async move {
                *rc.lock().await += 1;
                Json(json!({"results": [], "errors": []}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    std::env::set_var("AGENT_MEMORY_GRAPH_ENABLED", "1");
    std::env::set_var("NEO4J_HTTP_BASE_URL", format!("http://{addr}"));
    std::env::set_var("NEO4J_USER", "neo4j");
    std::env::set_var("NEO4J_PASSWORD", "testpass");

    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path());
    let mut w = write_req(
        "graph",
        "",
        json!({"subject": "Alice", "relation": "works at", "obj": "Acme"}),
    );
    w.subject = Some("Alice".into());
    w.relation = Some("works at".into());
    w.obj = Some("Acme".into());
    let err = b.write(w).await.unwrap_err();
    assert_eq!(err.status, 422);
    assert!(err.detail.contains("Unsupported tier: graph"), "{}", err.detail);
    assert_eq!(*received.lock().await, 0, "removed graph tier must never call Neo4j");
    // Nothing was written to disk either (no workspace directory / files created).
    let st = b.stats("t", "w").await.unwrap();
    assert_eq!(st["entries"], json!(0));
    assert_eq!(st["file_first"]["files"], json!(0));
    let any_graph_dir = std::fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .any(|e| e.path().join("graph").exists());
    assert!(!any_graph_dir, "removed graph tier must not create graph/ files");
}

#[test]
fn pgvector_config_and_sql_viewer_filter() {
    let prev: Vec<(&str, Option<String>)> = [
        "AGENT_MEMORY_VECTOR_BACKEND",
        "AGENT_MEMORY_PGVECTOR_DSN",
        "AGENT_MEMORY_POSTGRES_DSN",
        "AGENT_MEMORY_PGVECTOR_DIM",
        "AGENT_MEMORY_PGVECTOR_TABLE",
    ]
    .into_iter()
    .map(|k| (k, std::env::var(k).ok()))
    .collect();
    for (k, _) in &prev {
        std::env::remove_var(k);
    }
    assert!(pgvector::pgvector_config_from_env().is_none());
    std::env::set_var("AGENT_MEMORY_VECTOR_BACKEND", "pgvector");
    assert!(
        pgvector::pgvector_config_from_env().is_none(),
        "missing DSN must yield None"
    );
    std::env::set_var("AGENT_MEMORY_PGVECTOR_DSN", "postgresql://localhost/db");
    std::env::set_var("AGENT_MEMORY_PGVECTOR_DIM", "3");
    let cfg = pgvector::pgvector_config_from_env().unwrap();
    assert_eq!(cfg.dim, 3);
    assert_eq!(cfg.table_name, "agent_memory_vectors");
    std::env::set_var("AGENT_MEMORY_VECTOR_BACKEND", "sqlite");
    assert!(pgvector::pgvector_config_from_env().is_none());

    for (k, v) in prev {
        match v {
            Some(val) => std::env::set_var(k, val),
            None => std::env::remove_var(k),
        }
    }
}

fn live_pg_dsn() -> String {
    std::env::var("AMF_W2_TEST_PG_DSN")
        .unwrap_or_else(|_| "postgresql://postgres:postgres@127.0.0.1:55432/postgres".to_string())
}

async fn pg_available() -> bool {
    tokio::time::timeout(
        Duration::from_millis(1500),
        tokio::net::TcpStream::connect("127.0.0.1:55432"),
    )
    .await
    .map(|r| r.is_ok())
    .unwrap_or(false)
}

#[tokio::test(flavor = "multi_thread")]
async fn pgvector_live_roundtrip_and_viewer_isolation() {
    let dsn = live_pg_dsn();
    if !pg_available().await {
        eprintln!("pgvector live server not reachable at 127.0.0.1:55432; skipping live test");
        return;
    }
    let table = format!("amf_w2_test_{}", uuid::Uuid::new_v4().simple());
    let cfg = pgvector::PgVectorConfig {
        dsn: dsn.clone(),
        dim: 3,
        table_name: table.clone(),
        connect_timeout_s: 3.0,
    };
    let idx = pgvector::PgVectorIndex::new(cfg, "t", "w");
    idx.ensure_schema().await.expect("ensure schema");

    let mk = |path: &str, tier: &str, owner: &str, emb: [f32; 3]| pgvector::PgVectorRow {
        path: path.into(),
        entry_id: Some(path.into()),
        tier: Some(tier.into()),
        scope: Some("user".into()),
        memory_kind: Some("semantic_fact".into()),
        created_at: Some("2027-01-01T00:00:00+00:00".into()),
        line_start: 1,
        content: format!("content of {path}"),
        metadata: serde_json::from_value(json!({"user_id": owner, "tier": tier})).unwrap(),
        embedding: emb.to_vec(),
    };
    idx.upsert_chunks(&[
        mk("stm/alice.md", "stm", "alice", [1.0, 0.0, 0.0]),
        mk("stm/bob.md", "stm", "bob", [0.99, 0.01, 0.0]),
        mk("memory/shared.md", "semantic", "", [0.0, 1.0, 0.0]),
    ])
    .await
    .expect("upsert rows");

    let alice_hits = idx
        .search(&[1.0, 0.0, 0.0], 5, None, None, None, None, Some("alice"))
        .await
        .unwrap();
    let paths: Vec<&str> = alice_hits.iter().map(|h| h.path.as_str()).collect();
    assert!(paths.contains(&"stm/alice.md") && paths.contains(&"memory/shared.md"));
    assert!(
        !paths.contains(&"stm/bob.md"),
        "alice must not see bob: {paths:?}"
    );

    let anon_hits = idx
        .search(&[1.0, 0.0, 0.0], 5, None, None, None, None, Some(""))
        .await
        .unwrap();
    assert_eq!(anon_hits.len(), 1);
    assert_eq!(anon_hits[0].path, "memory/shared.md");

    let priv_hits = idx
        .search(&[1.0, 0.0, 0.0], 5, None, None, None, None, None)
        .await
        .unwrap();
    assert_eq!(priv_hits.len(), 3);
    assert_eq!(idx.delete_by_path("stm/alice.md").await.unwrap(), 1);

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .unwrap();
    sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn local_backend_end_to_end_pgvector_upsert_search_and_delete() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::clean();
    let dsn = live_pg_dsn();
    if !pg_available().await {
        eprintln!("pgvector live server not reachable; skipping");
        return;
    }
    let table = format!("amf_w2_e2e_{}", uuid::Uuid::new_v4().simple());
    std::env::set_var("AGENT_MEMORY_VECTOR_ENABLED", "1");
    std::env::set_var("AGENT_MEMORY_VECTOR_BACKEND", "pgvector");
    std::env::set_var("AGENT_MEMORY_PGVECTOR_DSN", &dsn);
    std::env::set_var("AGENT_MEMORY_PGVECTOR_DIM", "3");
    std::env::set_var("AGENT_MEMORY_PGVECTOR_TABLE", &table);

    let app = Router::new().route(
        "/v1/embeddings",
        post(|Json(body): Json<Value>| async move {
            let texts = body["input"].as_array().cloned().unwrap_or_default();
            let data: Vec<Value> = texts
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let s = t.as_str().unwrap_or("");
                    let v = if s.contains("orthogonal_vec_target") || s == "orth_query" {
                        json!([1.0, 0.0, 0.0])
                    } else {
                        json!([0.0, 1.0, 0.0])
                    };
                    json!({"index": i, "embedding": v})
                })
                .collect();
            Json(json!({"data": data}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile::tempdir().unwrap();
    let b = new_backend(dir.path()).with_embedder_for_test(Arc::new(
        amf_clients::JinaClient::from_urls(
            reqwest::Client::new(),
            &format!("http://{addr}"),
            None,
            "m",
            "r",
        ),
    ));
    let written = b
        .write(write_req(
            "semantic",
            "orthogonal_vec_target private fact",
            json!({}),
        ))
        .await
        .unwrap();

    let mut q = search_req("orth_query");
    q.top_k = 1;
    let mut found = false;
    for _ in 0..20 {
        let res = b.search(q.clone()).await.unwrap();
        let hits = res["hits"].as_array().unwrap();
        if hits.iter().any(|h| {
            h["snippet"]
                .as_str()
                .unwrap_or("")
                .contains("orthogonal_vec_target")
        }) {
            found = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        found,
        "pgvector ANN fused search should find orthogonal_vec_target"
    );

    b.delete(DeleteRequest {
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        path: written["path"].as_str().unwrap().to_string(),
        key: None,
        entry_id: None,
        actor_user_id: Some("svc".into()),
        actor_role: Some("service".into()),
    })
    .await
    .unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&dsn)
        .await
        .unwrap();
    let cnt: i64 = sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(cnt, 0, "delete must remove rows from pgvector");

    sqlx::query(&format!("DROP TABLE IF EXISTS {table}"))
        .execute(&pool)
        .await
        .unwrap();
}

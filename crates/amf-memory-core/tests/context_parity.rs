use amf_contract::{
    BackendError, ContextRequest, DeleteRequest, GetRequest, MemoryBackend, ReadRequest,
    RetrieveData, RetrieveItemResult, RetrieveRequest, SearchRequest, WriteRequest,
    SDK_MEMORY_CONTEXT_RULES,
};
use amf_memory_core::build_context_for;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Mutex;

#[derive(Default)]
struct StubBackend {
    mode: &'static str,
    seen_reads: Mutex<Vec<ReadRequest>>,
    seen_searches: Mutex<Vec<SearchRequest>>,
    seen_retrieve: Mutex<Vec<RetrieveRequest>>,
}

impl StubBackend {
    fn new(mode: &'static str) -> Self {
        Self {
            mode,
            seen_reads: Mutex::new(Vec::new()),
            seen_searches: Mutex::new(Vec::new()),
            seen_retrieve: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl MemoryBackend for StubBackend {
    fn name(&self) -> &str {
        self.mode
    }

    async fn write(&self, _: WriteRequest) -> Result<Value, BackendError> {
        Ok(json!({}))
    }

    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        self.seen_searches.lock().unwrap().push(req.clone());
        let tiers = req.tiers.unwrap_or_default();
        // Legacy graph search must never be issued by /context.
        let hits = if tiers.iter().any(|t| t == "graph") {
            json!([{"snippet": "ignored", "metadata": {"subject": "Auth", "relation": "uses", "obj": "OAuth"}, "path": "graph/a.md", "line_start": 3}])
        } else {
            json!([{"snippet": "semantic [fact] with score", "metadata": {"score": 0.9}, "path": "sem/a.md", "line": 7}])
        };
        Ok(json!({"hits": hits}))
    }

    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        self.seen_reads.lock().unwrap().push(req.clone());
        match req.tier.as_str() {
            "preferences" => Ok(json!({"theme": "dark", "lang": "zh"})),
            "stm" => {
                if req.user_id.as_deref() != Some("alice") {
                    return Err(BackendError::forbidden("memory user scope denied"));
                }
                // Canonical 15-key shape where `summary`, `content` and
                // `final_answer` carry the identical text: it must render once.
                Ok(json!([
                    {
                        "summary": "第一轮结论",
                        "content": "第一轮结论",
                        "final_answer": "第一轮结论",
                        "covers_from_turn": 1,
                        "covers_to_turn": 2
                    },
                    {
                        "summary": "第二轮结论",
                        "content": "第二轮结论",
                        "covers_from_turn": 3,
                        "covers_to_turn": 4
                    }
                ]))
            }
            "wm" | "graph" => Ok(json!({"tier": req.tier, "state": {"progress": 1}})),
            _ => Ok(Value::Null),
        }
    }

    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        self.seen_retrieve.lock().unwrap().push(req.clone());
        let mut results = Vec::new();
        for q in &req.queries {
            let (ok, data) = match q.tier.as_deref() {
                Some("preferences") => (true, json!({"theme": "dark"})),
                Some("stm") => {
                    if q.user_id.as_deref() != Some("alice") {
                        (false, Value::Null)
                    } else {
                        (
                            true,
                            json!([{"final_answer": "批量 STM 摘要", "content": "批量 STM 摘要"}]),
                        )
                    }
                }
                Some("semantic") => (
                    true,
                    json!([{"snippet": "sem hit", "path": "s.md", "line": 2}]),
                ),
                Some("wm") | Some("graph") => {
                    (true, json!([{"snippet": "legacy lane must be ignored"}]))
                }
                _ => (true, Value::Null),
            };
            results.push(RetrieveItemResult {
                name: q.name.clone(),
                ok,
                data: Some(data),
                error: None,
                latency_ms: None,
            });
        }
        Ok(RetrieveData {
            results,
            backend_calls: 1,
        })
    }

    async fn get(&self, _: GetRequest) -> Result<Value, BackendError> {
        Ok(Value::Null)
    }

    async fn delete(&self, _: DeleteRequest) -> Result<Value, BackendError> {
        Ok(Value::Null)
    }

    async fn stats(&self, _: &str, _: &str) -> Result<Value, BackendError> {
        Ok(json!({}))
    }

    async fn rebuild_index(&self, _: &str, _: &str) -> Result<Value, BackendError> {
        Ok(json!({}))
    }

    async fn status(&self) -> Value {
        json!({})
    }
}

fn base_req() -> ContextRequest {
    ContextRequest {
        tenant_id: "t1".into(),
        workspace_id: "ws1".into(),
        query: "auth".into(),
        user_id: Some("alice".into()),
        conversation_id: Some("c1".into()),
        task_id: None,
        system_prompt: Some("  You are helpful.  ".into()),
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
        max_chars: 0,
        max_search_queries: 2,
        exclude_recent_turns: None,
        as_of: None,
        valid_at: None,
        include_superseded: false,
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn py_truncate(content: &str, max_chars: usize) -> String {
    if max_chars == 0 || content.chars().count() <= max_chars {
        return content.to_string();
    }
    let head: String = content.chars().take(max_chars).collect();
    format!("{}\n...", head.trim_end())
}

#[tokio::test]
async fn section_order_headings_sources_and_stm_owner_three_tier() {
    let backend = StubBackend::new("local_mock");
    let data = build_context_for(&backend, base_req()).await.unwrap();
    // Section order: system prompt -> rules -> stable_prefix (preferences) ->
    // dynamic_context (semantic -> STM). Preferences are sorted by key
    // (lang < theme) regardless of stub map order.
    let expected_pref = "## User Preferences\n- lang: zh\n- theme: dark";
    let expected_dyn = "## Relevant Semantic Facts\n- semantic fact with score (sem/a.md:7)\n\n## Recent Conversation Memory\n- 第一轮结论\n- 第二轮结论";
    let expected = format!(
        "You are helpful.\n\n{}\n\n{expected_pref}\n\n{expected_dyn}",
        SDK_MEMORY_CONTEXT_RULES
    );
    assert_eq!(data.content, expected);
    assert_eq!(data.stable_prefix, expected_pref);
    assert_eq!(data.dynamic_context, expected_dyn);
    assert!(!data.stable_prefix.contains("Relevant Semantic Facts"));
    assert!(!data.stable_prefix.contains("Recent Conversation Memory"));
    assert_eq!(
        data.messages,
        vec![json!({"role": "system", "content": expected})]
    );
    assert_eq!(data.state, "ok");
    assert!(
        !data.prefix_stable,
        "query-ranked semantic + volatile STM -> content not cache-stable"
    );
    // 3 lanes only: preferences + stm + semantic (no wm/graph).
    assert_eq!(data.backend_calls, 3);
    // Legacy graph/wm sections are gone.
    assert!(!data.content.contains("Knowledge Graph"));
    assert!(!data.content.contains("Working Memory"));
    let reads = backend.seen_reads.lock().unwrap();
    assert_eq!(reads.len(), 2, "preferences + stm reads only");
    assert!(reads
        .iter()
        .all(|r| r.tier == "preferences" || r.tier == "stm"));
    assert!(reads
        .iter()
        .filter(|r| r.tier == "stm")
        .all(|r| r.user_id.as_deref() == Some("alice")));
    let searches = backend.seen_searches.lock().unwrap();
    assert_eq!(searches.len(), 1, "one semantic search only");
    assert_eq!(searches[0].tiers, Some(vec!["semantic".to_string()]));
}

#[tokio::test]
async fn batch_retrieve_stm_query_carries_user_id_and_only_three_lanes() {
    let backend = StubBackend::new("byrag_http");
    let data = build_context_for(&backend, base_req()).await.unwrap();
    assert!(data
        .content
        .contains("## Recent Conversation Memory\n- 批量 STM 摘要"));
    let seen = backend.seen_retrieve.lock().unwrap();
    let names: Vec<&str> = seen[0].queries.iter().map(|q| q.name.as_str()).collect();
    assert_eq!(names, vec!["preferences", "stm", "semantic"]);
    let stm_q = seen[0]
        .queries
        .iter()
        .find(|q| q.tier.as_deref() == Some("stm"))
        .expect("stm query");
    assert_eq!(stm_q.user_id.as_deref(), Some("alice"));
    assert_eq!(stm_q.limit, Some(2));
    let sem_q = seen[0]
        .queries
        .iter()
        .find(|q| q.tier.as_deref() == Some("semantic"))
        .expect("semantic query");
    assert_eq!(sem_q.tiers, Some(vec!["semantic".to_string()]));
    assert!(!seen[0]
        .queries
        .iter()
        .any(|q| matches!(q.tier.as_deref(), Some("wm") | Some("graph"))));
    assert_eq!(data.backend_calls, 1);
}

#[tokio::test]
async fn max_chars_truncation_matches_python_slice_rstrip_and_suffix() {
    let backend = StubBackend::new("local_mock");
    let mut full_req = base_req();
    full_req.include_sources = false;
    full_req.system_prompt = Some("系统提示  ABC".into());
    full_req.max_chars = 0;
    let full = build_context_for(&backend, full_req).await.unwrap();

    for cap in [
        1,
        4,
        15,
        40,
        120,
        full.content.chars().count() - 1,
        full.content.chars().count(),
        50_000,
    ] {
        let mut r = base_req();
        r.include_sources = false;
        r.system_prompt = Some("系统提示  ABC".into());
        r.max_chars = cap;
        let out = build_context_for(&backend, r).await.unwrap();
        assert_eq!(out.content, py_truncate(&full.content, cap), "cap={cap}");
        assert_eq!(out.messages[0]["content"], json!(out.content));
        assert_eq!(out.prompt_chars, out.content.chars().count());
        // `max_chars` bounds `content` only; the section strings are unbudgeted.
        assert_eq!(out.stable_prefix, full.stable_prefix);
        assert_eq!(out.dynamic_context, full.dynamic_context);
        if cap < full.content.chars().count() {
            assert!(
                !out.prefix_stable,
                "truncated context cannot be prefix_stable"
            );
        }
    }
}

#[tokio::test]
async fn legacy_wm_and_graph_flags_never_fetch_lanes_but_other_tiers_render() {
    let backend = StubBackend::new("local_mock");
    let mut r = base_req();
    // Legacy flags are ignored even when set with a task_id.
    r.include_wm = true;
    r.task_id = Some("task-1".into());
    r.include_graph = true;
    r.graph_top_k = Some(5);
    let out = build_context_for(&backend, r).await.unwrap();
    assert!(
        out.content.contains("- lang: zh"),
        "preferences render: {}",
        out.content
    );
    assert!(out.content.contains("- theme: dark"));
    assert!(out.content.contains("第一轮结论"), "STM summary renders");
    assert!(
        out.content.contains("semantic fact with score"),
        "semantic renders"
    );
    assert!(!out.content.contains("## Working Memory"));
    assert!(!out.content.contains("## Knowledge Graph"));
    let reads = backend.seen_reads.lock().unwrap();
    assert!(reads
        .iter()
        .all(|r| r.tier == "preferences" || r.tier == "stm"));
    let searches = backend.seen_searches.lock().unwrap();
    assert!(searches
        .iter()
        .all(|s| s.tiers.as_deref() == Some(&["semantic".to_string()][..])));
    assert_eq!(out.backend_calls, 3);
}

#[tokio::test]
async fn stm_summary_renders_once_even_with_duplicate_text_fields() {
    let backend = StubBackend::new("local_mock");
    let mut r = base_req();
    r.include_preferences = false;
    r.include_semantic = false;
    r.include_sources = false;
    let out = build_context_for(&backend, r).await.unwrap();
    assert_eq!(
        out.content.matches("第一轮结论").count(),
        1,
        "{}",
        out.content
    );
    assert_eq!(
        out.content.matches("第二轮结论").count(),
        1,
        "{}",
        out.content
    );
    assert!(out.stable_prefix.is_empty());
    assert!(out
        .dynamic_context
        .starts_with("## Recent Conversation Memory"));
}

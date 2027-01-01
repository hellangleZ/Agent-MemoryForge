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
    seen_retrieve: Mutex<Vec<RetrieveRequest>>,
}

impl StubBackend {
    fn new(mode: &'static str) -> Self {
        Self {
            mode,
            seen_reads: Mutex::new(Vec::new()),
            seen_retrieve: Mutex::new(Vec::new()),
        }
    }
}

fn past_exp() -> f64 {
    amf_store_now() - 3600.0
}

fn amf_store_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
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
        let tiers = req.tiers.unwrap_or_default();
        let hits = if tiers.iter().any(|t| t == "graph") {
            json!([{"snippet": "ignored", "metadata": {"subject": "Auth", "relation": "uses", "obj": "OAuth"}, "path": "graph/a.md", "line_start": 3, "expires_at_s": past_exp()}])
        } else {
            json!([{"snippet": "semantic [fact] with score", "metadata": {"score": 0.9}, "path": "sem/a.md", "line": 7, "expires_at_s": past_exp()}])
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
                Ok(json!([
                    {"final_answer": "第一轮结论", "expires_at_s": past_exp()},
                    {"summary": "第二轮结论"}
                ]))
            }
            "wm" => Ok(json!({"tier": "wm", "state": {"progress": 1}, "expires_at_s": past_exp()})),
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
                        (true, json!([{"final_answer": "批量 STM 摘要"}]))
                    }
                }
                Some("semantic") => (
                    true,
                    json!([{"snippet": "sem hit", "path": "s.md", "line": 2}]),
                ),
                Some("graph") => (true, json!([{"subject": "A", "relation": "b", "obj": "C"}])),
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
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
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
async fn section_order_headings_sources_and_stm_owner_match_python_sdk() {
    let backend = StubBackend::new("local_mock");
    let data = build_context_for(&backend, base_req()).await.unwrap();
    let expected = format!(
        "You are helpful.\n\n{}\n\n## User Preferences\n- theme: dark\n- lang: zh\n\n## Recent Conversation Memory\n- 第一轮结论\n- 第二轮结论\n\n## Relevant Semantic Facts\n- semantic fact with score (sem/a.md:7)\n\n## Knowledge Graph\n- Auth -[uses]-> OAuth (graph/a.md:3)",
        SDK_MEMORY_CONTEXT_RULES
    );
    assert_eq!(data.content, expected);
    assert_eq!(
        data.messages,
        vec![json!({"role": "system", "content": expected})]
    );
    assert_eq!(data.state, "ok");
    assert!(!data.prefix_stable);
    assert_eq!(data.backend_calls, 4);
    assert!(backend
        .seen_reads
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r.tier == "stm")
        .all(|r| r.user_id.as_deref() == Some("alice")));
}

#[tokio::test]
async fn batch_retrieve_stm_query_carries_user_id() {
    let backend = StubBackend::new("byrag_http");
    let data = build_context_for(&backend, base_req()).await.unwrap();
    assert!(data
        .content
        .contains("## Recent Conversation Memory\n- 批量 STM 摘要"));
    let seen = backend.seen_retrieve.lock().unwrap();
    let stm_q = seen[0]
        .queries
        .iter()
        .find(|q| q.tier.as_deref() == Some("stm"))
        .expect("stm query");
    assert_eq!(stm_q.user_id.as_deref(), Some("alice"));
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
    }
}

#[tokio::test]
async fn non_wm_expired_metadata_is_not_filtered_in_context_assembly() {
    let backend = StubBackend::new("local_mock");
    let mut r = base_req();
    r.include_wm = true;
    r.task_id = Some("task-1".into());
    let out = build_context_for(&backend, r).await.unwrap();
    assert!(
        out.content.contains("- theme: dark"),
        "past pref expires_at_s ignored"
    );
    assert!(
        out.content.contains("第一轮结论"),
        "past STM expires_at_s ignored"
    );
    assert!(
        out.content.contains("semantic fact with score"),
        "past semantic expires_at_s ignored"
    );
    assert!(
        out.content.contains("Auth -[uses]-> OAuth"),
        "past graph expires_at_s ignored"
    );
    assert!(
        !out.content.contains("## Working Memory"),
        "expired WM skipped"
    );
}

//! Three-tier `/context` assembly, Prefix-Cache separation (`stable_prefix` /
//! `dynamic_context` / `prefix_stable`), `exclude_recent_turns`, bitemporal
//! forwarding and concise rendering — against a recording mock `MemoryBackend`.

use amf_contract::{
    BackendError, ContextRequest, DeleteRequest, GetRequest, MemoryBackend, ReadRequest,
    RetrieveData, RetrieveItemResult, RetrieveRequest, SearchRequest, WriteRequest,
    SDK_MEMORY_CONTEXT_RULES,
};
use amf_memory_core::build_context_for;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Mutex;

#[derive(Debug, Clone, Default)]
struct RecordedCall {
    kind: String,
    tier: Option<String>,
    tiers: Option<Vec<String>>,
    limit: Option<i64>,
    exclude_recent_turns: Option<i64>,
    as_of: Option<Value>,
    valid_at: Option<Value>,
    include_superseded: bool,
}

#[derive(Debug, Clone)]
struct MockResponse {
    prefs: Value,
    stm: Value,
    sem: Value,
}

impl Default for MockResponse {
    fn default() -> Self {
        Self {
            prefs: json!({"theme": "dark"}),
            stm: json!([]),
            sem: json!({"hits": []}),
        }
    }
}

struct MockBackend {
    mode: &'static str,
    response: Mutex<MockResponse>,
    calls: Mutex<Vec<RecordedCall>>,
    retrieve_calls: Mutex<Vec<RetrieveRequest>>,
}

impl MockBackend {
    fn new(mode: &'static str) -> Self {
        Self {
            mode,
            response: Mutex::new(MockResponse::default()),
            calls: Mutex::new(Vec::new()),
            retrieve_calls: Mutex::new(Vec::new()),
        }
    }
    fn set_response(&self, r: MockResponse) {
        *self.response.lock().unwrap() = r;
    }
    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
    fn retrieve_requests(&self) -> Vec<RetrieveRequest> {
        self.retrieve_calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl MemoryBackend for MockBackend {
    fn name(&self) -> &str {
        self.mode
    }

    async fn write(&self, _: WriteRequest) -> Result<Value, BackendError> {
        Ok(json!({}))
    }

    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        self.calls.lock().unwrap().push(RecordedCall {
            kind: "search".into(),
            tier: req.tiers.as_ref().and_then(|t| t.first().cloned()),
            tiers: req.tiers.clone(),
            limit: None,
            exclude_recent_turns: None,
            as_of: req.as_of.clone(),
            valid_at: req.valid_at.clone(),
            include_superseded: req.include_superseded,
        });
        let sem = self.response.lock().unwrap().sem.clone();
        Ok(sem)
    }

    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        self.calls.lock().unwrap().push(RecordedCall {
            kind: "read".into(),
            tier: Some(req.tier.clone()),
            tiers: None,
            limit: req.limit,
            exclude_recent_turns: req.exclude_recent_turns,
            as_of: req.as_of.clone(),
            valid_at: req.valid_at.clone(),
            include_superseded: req.include_superseded,
        });
        let r = self.response.lock().unwrap().clone();
        match req.tier.as_str() {
            "preferences" => Ok(r.prefs),
            "stm" => Ok(apply_mock_exclude(r.stm, req.exclude_recent_turns)),
            _ => Ok(Value::Null),
        }
    }

    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        self.retrieve_calls.lock().unwrap().push(req.clone());
        let r = self.response.lock().unwrap().clone();
        let mut results = Vec::new();
        for q in &req.queries {
            let (ok, data) = match q.tier.as_deref() {
                Some("preferences") => (true, r.prefs.clone()),
                Some("stm") => (
                    true,
                    apply_mock_exclude(r.stm.clone(), q.exclude_recent_turns),
                ),
                Some("semantic") => (true, r.sem.clone()),
                _ => (false, Value::Null),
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
            backend_calls: 1,
            results,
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

/// Mock backend-side `exclude_recent_turns` rule (keeps `covers_to_turn <=
/// max_turn - n`, mirroring `canonical::apply_exclude_recent_turns`).
fn apply_mock_exclude(stm: Value, exclude: Option<i64>) -> Value {
    let Some(n) = exclude.filter(|n| *n > 0) else {
        return stm;
    };
    let Some(arr) = stm.as_array() else {
        return stm;
    };
    let max_turn = arr
        .iter()
        .filter_map(|it| it.get("covers_to_turn").and_then(Value::as_i64))
        .max()
        .unwrap_or(0);
    let cutoff = max_turn - n;
    Value::Array(
        arr.iter()
            .filter(|it| {
                it.get("covers_to_turn")
                    .and_then(Value::as_i64)
                    .map(|t| t <= cutoff)
                    .unwrap_or(true)
            })
            .cloned()
            .collect(),
    )
}

fn req() -> ContextRequest {
    serde_json::from_value(json!({
        "tenant_id": "t1",
        "workspace_id": "w1",
        "query": "deploy strategy",
        "user_id": "alice",
        "conversation_id": "c1",
        "actor_user_id": "alice",
        "actor_role": "user"
    }))
    .expect("ContextRequest from JSON")
}

fn canonical_stm_item(summary: &str, from_turn: i64, to_turn: i64) -> Value {
    json!({
        "summary": summary,
        "content": summary,
        "covers_from_turn": from_turn,
        "covers_to_turn": to_turn,
        "occurred_at": null,
        "occurred_from": null,
        "occurred_to": null,
        "valid_from": null,
        "valid_until": null,
        "relationship": null,
        "recorded_at": "2027-01-01T00:00:00Z",
        "created_at": "2027-01-01T00:00:00Z",
        "expires_at": null,
        "key_points": [],
        "round_id": null,
        "conversation_id": "c1",
        "entry_id": null
    })
}

fn canonical_semantic_hit(
    text: &str,
    occurred_at: Value,
    valid_from: Value,
    valid_until: Value,
    relationship: Value,
) -> Value {
    json!({
        "score": 0.9,
        "snippet": text,
        "path": "sem/a.md",
        "line": 3,
        "tier": "semantic",
        "data": {
            "text": text,
            "category": "fact",
            "tags": [],
            "importance": 0.8,
            "source": "api",
            "user_id": null,
            "occurred_at": occurred_at,
            "valid_from": valid_from,
            "valid_until": valid_until,
            "recorded_at": "2027-01-01T00:00:00Z",
            "created_at": "2027-01-01T00:00:00Z",
            "expires_at": null,
            "supersedes": [],
            "relationship": relationship,
            "entry_id": null
        }
    })
}

fn assert_no_wm_or_graph_calls(backend: &MockBackend) {
    for c in backend.calls() {
        assert_ne!(c.tier.as_deref(), Some("wm"), "wm call: {c:?}");
        assert_ne!(c.tier.as_deref(), Some("graph"), "graph call: {c:?}");
        if let Some(tiers) = &c.tiers {
            assert!(
                !tiers.iter().any(|t| t == "wm" || t == "graph"),
                "legacy tier in tiers: {c:?}"
            );
        }
    }
    for r in backend.retrieve_requests() {
        for q in &r.queries {
            assert!(
                !matches!(q.tier.as_deref(), Some("wm") | Some("graph")),
                "legacy batch lane: {q:?}"
            );
            assert!(matches!(
                q.name.as_str(),
                "preferences" | "stm" | "semantic"
            ));
        }
    }
}

#[tokio::test]
async fn legacy_wm_and_graph_flags_never_issue_backend_calls_or_sections() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"zeta": 1, "alpha": "x", "beta": true}),
        stm: json!([canonical_stm_item("今晚只对灰度集群发布", 1, 2)]),
        sem: json!({"hits": [canonical_semantic_hit(
            "灰度集群使用 blue-green",
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )]}),
    });
    let mut r = req();
    r.include_wm = true;
    r.task_id = Some("t1".into());
    r.include_graph = true;
    r.graph_top_k = Some(5);
    let out = build_context_for(&backend, r).await.unwrap();

    assert_no_wm_or_graph_calls(&backend);
    assert_eq!(out.backend_calls, 3, "only preferences/stm/semantic");
    let calls = backend.calls();
    assert_eq!(calls.len(), 3);
    let mut kinds: Vec<(&str, &str)> = calls
        .iter()
        .map(|c| (c.kind.as_str(), c.tier.as_deref().unwrap_or("")))
        .collect();
    kinds.sort();
    assert_eq!(
        kinds,
        vec![
            ("read", "preferences"),
            ("read", "stm"),
            ("search", "semantic"),
        ]
    );
    for needle in [
        "Working Memory",
        "Knowledge Graph",
        "Knowledge graph",
        "## WM",
    ] {
        assert!(
            !out.content.contains(needle),
            "content must not contain {needle}"
        );
    }
    assert!(!out.content.to_lowercase().contains("working memory"));
    assert!(out.content.contains("## User Preferences"));
    assert!(out.content.contains("## Relevant Semantic Facts"));
    assert!(out.content.contains("## Recent Conversation Memory"));
}

#[tokio::test]
async fn batch_retrieve_never_requests_wm_or_graph_lanes() {
    let backend = MockBackend::new("byrag_http");
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([canonical_stm_item("摘要一", 1, 2)]),
        sem: json!({"hits": []}),
    });
    let mut r = req();
    r.include_wm = true;
    r.task_id = Some("t1".into());
    r.include_graph = true;
    r.graph_top_k = Some(5);
    let out = build_context_for(&backend, r).await.unwrap();
    assert_no_wm_or_graph_calls(&backend);
    let sent = backend.retrieve_requests();
    assert_eq!(sent.len(), 1);
    let names: Vec<&str> = sent[0].queries.iter().map(|q| q.name.as_str()).collect();
    assert_eq!(names, vec!["preferences", "stm", "semantic"]);
    assert_eq!(out.backend_calls, 1);
    assert!(!out.content.contains("Knowledge Graph"));
    assert!(!out.content.contains("Working Memory"));
}

#[tokio::test]
async fn stable_prefix_is_deterministically_sorted_and_contains_only_preferences() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"zeta": 1, "alpha": "x", "beta": true}),
        stm: json!([canonical_stm_item("今晚只对灰度集群发布", 1, 2)]),
        sem: json!({"hits": [canonical_semantic_hit(
            "semantic text",
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )]}),
    });
    let out = build_context_for(&backend, req()).await.unwrap();
    let expected_prefix = "## User Preferences\n- alpha: x\n- beta: true\n- zeta: 1";
    assert_eq!(out.stable_prefix, expected_prefix);
    assert!(!out.stable_prefix.contains("Relevant Semantic Facts"));
    assert!(!out.stable_prefix.contains("Recent Conversation Memory"));
    let ia = out.stable_prefix.find("alpha").unwrap();
    let ib = out.stable_prefix.find("beta").unwrap();
    let iz = out.stable_prefix.find("zeta").unwrap();
    assert!(ia < ib && ib < iz);

    // Byte-identical across repeated calls regardless of repeated map build.
    for _ in 0..3 {
        let again = build_context_for(&backend, req()).await.unwrap();
        assert_eq!(again.stable_prefix, expected_prefix);
    }
}

#[tokio::test]
async fn dynamic_context_orders_semantic_before_stm_and_stm_chronologically() {
    let backend = MockBackend::new("recording_mock");
    // Backend returns STM newest-first (turns 5..6 before 1..2); renderer must
    // reorder oldest -> newest by covers_from_turn.
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([
            canonical_stm_item("第二轮摘要", 5, 6),
            canonical_stm_item("第一轮摘要", 1, 2),
            canonical_stm_item("第三轮摘要", 9, 10),
        ]),
        sem: json!({"hits": [canonical_semantic_hit(
            "语义事实",
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )]}),
    });
    let out = build_context_for(&backend, req()).await.unwrap();
    let pos_sem = out
        .dynamic_context
        .find("## Relevant Semantic Facts")
        .unwrap();
    let pos_stm = out
        .dynamic_context
        .find("## Recent Conversation Memory")
        .unwrap();
    assert!(pos_sem < pos_stm, "semantic first: {}", out.dynamic_context);
    let i1 = out.dynamic_context.find("第一轮摘要").unwrap();
    let i2 = out.dynamic_context.find("第二轮摘要").unwrap();
    let i3 = out.dynamic_context.find("第三轮摘要").unwrap();
    assert!(i1 < i2 && i2 < i3, "chronological: {}", out.dynamic_context);
    assert_eq!(
        out.dynamic_context,
        "## Relevant Semantic Facts\n- 语义事实\n\n## Recent Conversation Memory\n- 第一轮摘要\n- 第二轮摘要\n- 第三轮摘要"
    );
}

#[tokio::test]
async fn content_composition_rules_and_messages_and_stm_rendered_once() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"lang": "zh"}),
        stm: json!([{
            "summary": "今晚只对灰度集群发布",
            "content": "今晚只对灰度集群发布",
            "final_answer": "今晚只对灰度集群发布",
            "covers_from_turn": 1,
            "covers_to_turn": 2
        }]),
        sem: json!({"hits": [canonical_semantic_hit(
            "灰度发布前先备份",
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )]}),
    });
    let mut r = req();
    r.system_prompt = Some("  You are an SRE assistant.  ".into());
    let out = build_context_for(&backend, r).await.unwrap();
    let expected = format!(
        "You are an SRE assistant.\n\n{}\n\n{}\n\n{}",
        SDK_MEMORY_CONTEXT_RULES, out.stable_prefix, out.dynamic_context
    );
    assert_eq!(out.content, expected);
    assert_eq!(out.messages.len(), 1);
    assert_eq!(out.messages[0]["role"], "system");
    assert_eq!(out.messages[0]["content"], json!(out.content));
    assert_eq!(
        out.content.matches("今晚只对灰度集群发布").count(),
        1,
        "STM summary rendered once even when summary/content/final_answer duplicate it"
    );
    assert_eq!(out.prompt_chars, out.content.chars().count());

    // Blank system prompt is skipped entirely.
    let mut r2 = req();
    r2.system_prompt = Some("   ".into());
    let out2 = build_context_for(&backend, r2).await.unwrap();
    assert!(out2.content.starts_with(SDK_MEMORY_CONTEXT_RULES.trim()));
}

#[tokio::test]
async fn prefix_stable_is_true_only_when_content_has_no_volatile_lanes() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([canonical_stm_item("volatile stm", 1, 2)]),
        sem: json!({"hits": [canonical_semantic_hit(
            "volatile semantic",
            Value::Null,
            Value::Null,
            Value::Null,
            Value::Null
        )]}),
    });

    // Preferences only: semantic and STM lanes disabled -> prefix_stable true.
    let mut pref_only = req();
    pref_only.include_semantic = false;
    pref_only.include_stm = false;
    let out = build_context_for(&backend, pref_only).await.unwrap();
    assert!(out.prefix_stable);
    assert!(!out.stable_prefix.is_empty());
    assert!(out.dynamic_context.is_empty());
    assert_eq!(out.content.matches("volatile").count(), 0);

    // No conversation_id and no semantic query -> also stable.
    let mut pref_only_no_conv = req();
    pref_only_no_conv.conversation_id = None;
    pref_only_no_conv.include_semantic = false;
    let out = build_context_for(&backend, pref_only_no_conv)
        .await
        .unwrap();
    assert!(out.prefix_stable);
    assert!(out.dynamic_context.is_empty());

    // Semantic included with a non-empty query -> not prefix_stable, but
    // stable_prefix is still populated for cache placement.
    let mut with_sem = req();
    with_sem.include_stm = false;
    let out = build_context_for(&backend, with_sem).await.unwrap();
    assert!(!out.prefix_stable);
    assert_eq!(out.stable_prefix, "## User Preferences\n- theme: dark");
    assert!(out.dynamic_context.contains("volatile semantic"));

    // STM included -> not prefix_stable.
    let mut with_stm = req();
    with_stm.include_semantic = false;
    let out = build_context_for(&backend, with_stm).await.unwrap();
    assert!(!out.prefix_stable);
    assert!(out.dynamic_context.contains("volatile stm"));

    // include_sources breaks byte-stability -> prefix_stable false.
    let mut with_src = req();
    with_src.include_semantic = false;
    with_src.include_stm = false;
    with_src.include_sources = true;
    let out = build_context_for(&backend, with_src).await.unwrap();
    assert!(!out.prefix_stable);

    // No memory at all -> prefix_stable false.
    backend.set_response(MockResponse {
        prefs: json!({}),
        stm: json!([]),
        sem: json!({"hits": []}),
    });
    let mut empty = req();
    empty.include_semantic = false;
    empty.include_stm = false;
    let out = build_context_for(&backend, empty).await.unwrap();
    assert!(!out.prefix_stable);
    assert!(out.stable_prefix.is_empty());
    assert_eq!(out.state, "empty");
}

#[tokio::test]
async fn exclude_recent_turns_plans_stm_lane_and_forwards_limit_on_fanout_path() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([
            canonical_stm_item("旧摘要", 1, 2),
            canonical_stm_item("新摘要", 8, 9),
        ]),
        sem: json!({"hits": []}),
    });
    // stm_last_k = 2, exclude_recent_turns = Some(5) -> lane still runs with
    // limit >= 50 and exclude_recent_turns = 5 on the outbound ReadRequest.
    let mut r = req();
    r.stm_last_k = 2;
    r.exclude_recent_turns = Some(5);
    r.include_semantic = false;
    let out = build_context_for(&backend, r).await.unwrap();
    let stm_read = backend
        .calls()
        .into_iter()
        .find(|c| c.kind == "read" && c.tier.as_deref() == Some("stm"))
        .expect("stm read issued");
    assert_eq!(stm_read.exclude_recent_turns, Some(5));
    assert!(
        stm_read.limit.unwrap() >= 50,
        "limit was {:?}",
        stm_read.limit
    );
    assert_eq!(stm_read.limit, Some(50));
    // Backend already filtered out the recent item; context renders only old.
    assert!(out.content.contains("旧摘要"));
    assert!(!out.content.contains("新摘要"));
    assert!(!out.prefix_stable);

    // stm_last_k = 0 with exclude_recent_turns set -> lane still runs.
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([
            canonical_stm_item("旧摘要", 1, 2),
            canonical_stm_item("新摘要", 8, 9),
        ]),
        sem: json!({"hits": []}),
    });
    let mut r0 = req();
    r0.stm_last_k = 0;
    r0.exclude_recent_turns = Some(5);
    r0.include_semantic = false;
    let out0 = build_context_for(&backend, r0).await.unwrap();
    let stm_r0 = backend
        .calls()
        .into_iter()
        .rev()
        .find(|c| c.kind == "read" && c.tier.as_deref() == Some("stm"))
        .expect("stm read issued with stm_last_k=0 + exclude_recent_turns");
    assert_eq!(stm_r0.exclude_recent_turns, Some(5));
    assert_eq!(stm_r0.limit, Some(50));
    assert!(out0.content.contains("旧摘要"));
}

#[tokio::test]
async fn exclude_recent_turns_forwards_on_batch_retrieve_path() {
    let backend = MockBackend::new("byrag_http");
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([
            canonical_stm_item("旧摘要", 1, 2),
            canonical_stm_item("新摘要", 8, 9),
        ]),
        sem: json!({"hits": []}),
    });
    let mut r = req();
    r.stm_last_k = 2;
    r.exclude_recent_turns = Some(5);
    r.include_semantic = false;
    r.as_of = Some(json!("2027-01-01T00:00:00Z"));
    r.valid_at = Some(json!("2026-12-31T00:00:00Z"));
    r.include_superseded = true;
    let out = build_context_for(&backend, r).await.unwrap();
    let sent = backend.retrieve_requests();
    assert_eq!(sent.len(), 1);
    let stm_q = sent[0]
        .queries
        .iter()
        .find(|q| q.tier.as_deref() == Some("stm"))
        .expect("stm RetrieveQuery");
    assert_eq!(stm_q.exclude_recent_turns, Some(5));
    assert!(stm_q.limit.unwrap() >= 50, "limit was {:?}", stm_q.limit);
    assert_eq!(stm_q.limit, Some(50));
    assert!(out.content.contains("旧摘要"));
    assert!(!out.content.contains("新摘要"));

    // stm_last_k = 0 + exclude_recent_turns still plans the stm query.
    let mut r0 = req();
    r0.stm_last_k = 0;
    r0.exclude_recent_turns = Some(5);
    r0.include_semantic = false;
    let _ = build_context_for(&backend, r0).await.unwrap();
    let sent = backend.retrieve_requests();
    let last = sent.last().unwrap();
    let stm_q0 = last
        .queries
        .iter()
        .find(|q| q.tier.as_deref() == Some("stm"))
        .expect("stm query with stm_last_k = 0");
    assert_eq!(stm_q0.exclude_recent_turns, Some(5));
    assert_eq!(stm_q0.limit, Some(50));
}

#[tokio::test]
async fn bitemporal_filters_forwarded_to_all_three_lanes_fanout_and_batch() {
    let as_of = json!("2027-01-01T00:00:00Z");
    let valid_at = json!("2026-12-31T00:00:00Z");
    let mut r = req();
    r.as_of = Some(as_of.clone());
    r.valid_at = Some(valid_at.clone());
    r.include_superseded = true;

    // Fanout path
    let fanout = MockBackend::new("recording_mock");
    let _ = build_context_for(&fanout, r.clone()).await.unwrap();
    let calls = fanout.calls();
    assert_eq!(calls.len(), 3);
    for c in &calls {
        assert_eq!(c.as_of.as_ref(), Some(&as_of), "as_of on {c:?}");
        assert_eq!(c.valid_at.as_ref(), Some(&valid_at), "valid_at on {c:?}");
        assert!(c.include_superseded, "include_superseded on {c:?}");
    }
    let tiers: Vec<String> = calls
        .iter()
        .map(|c| c.tier.clone().unwrap_or_default())
        .collect();
    assert!(tiers.contains(&"preferences".to_string()));
    assert!(tiers.contains(&"stm".to_string()));
    assert!(tiers.contains(&"semantic".to_string()));

    // Batch retrieve path
    let batch = MockBackend::new("byrag_http");
    batch.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([]),
        sem: json!({"hits": []}),
    });
    let _ = build_context_for(&batch, r.clone()).await.unwrap();
    let sent = batch.retrieve_requests();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].queries.len(), 3);
    for q in &sent[0].queries {
        assert_eq!(q.as_of.as_ref(), Some(&as_of), "as_of on {q:?}");
        assert_eq!(q.valid_at.as_ref(), Some(&valid_at), "valid_at on {q:?}");
        assert_eq!(
            q.include_superseded,
            Some(true),
            "include_superseded on {q:?}"
        );
    }
}

#[tokio::test]
async fn invalid_as_of_or_valid_at_returns_422_even_with_fail_open() {
    let backend = MockBackend::new("recording_mock");
    let mut bad_as_of = req();
    bad_as_of.as_of = Some(json!("not-a-date"));
    let err = build_context_for(&backend, bad_as_of).await.unwrap_err();
    assert_eq!(err.status, 422, "{err}");

    let mut bad_valid_at = req();
    bad_valid_at.valid_at = Some(json!("yesterday-ish"));
    let err = build_context_for(&backend, bad_valid_at).await.unwrap_err();
    assert_eq!(err.status, 422, "{err}");

    let mut bad_strict = req();
    bad_strict.as_of = Some(json!(true));
    bad_strict.fail_open = false;
    let err = build_context_for(&backend, bad_strict).await.unwrap_err();
    assert_eq!(err.status, 422, "{err}");
    assert!(
        backend.calls().is_empty(),
        "invalid timestamp must not issue backend calls"
    );
}

#[tokio::test]
async fn rendering_includes_concise_hints_only_when_present_and_no_raw_json() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([{
            "summary": "已确定发布窗口",
            "content": "已确定发布窗口",
            "covers_from_turn": 1,
            "covers_to_turn": 2,
            "occurred_at": "2027-01-01T06:30:00Z",
            "occurred_from": null,
            "occurred_to": null,
            "valid_from": null,
            "valid_until": null,
            "relationship": {"subject": "发布窗口", "relation": "hosted_in", "object": "灰度集群"},
            "recorded_at": "2027-01-01T06:31:00Z",
            "created_at": "2027-01-01T06:31:00Z",
            "expires_at": null
        }]),
        sem: json!({"hits": [
            canonical_semantic_hit(
                "billing-service 依赖 auth-gateway",
                json!("2027-01-01T08:15:00Z"),
                json!("2027-01-01T00:00:00Z"),
                json!("2027-02-01T00:00:00Z"),
                json!({"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"})
            ),
            canonical_semantic_hit("plain fact", Value::Null, Value::Null, Value::Null, Value::Null)
        ]}),
    });
    let out = build_context_for(&backend, req()).await.unwrap();

    // Semantic line with hints.
    let sem_line = out
        .dynamic_context
        .lines()
        .find(|l| l.contains("billing-service 依赖 auth-gateway"))
        .expect("semantic line");
    assert!(
        sem_line.contains("（发生于 2027-01-01 08:15 UTC）"),
        "{sem_line}"
    );
    assert!(
        sem_line.contains("[有效自 2027-01-01 至 2027-02-01]"),
        "{sem_line}"
    );
    assert!(
        sem_line.contains("(关系: billing-service depends_on auth-gateway)"),
        "{sem_line}"
    );
    assert!(!sem_line.contains('{'), "no raw JSON braces: {sem_line}");

    // Semantic line with all null hints: no suffixes at all.
    assert!(
        out.dynamic_context.lines().any(|l| l == "- plain fact"),
        "plain fact must render bare: {}",
        out.dynamic_context
    );

    // STM line with hints.
    let stm_line = out
        .dynamic_context
        .lines()
        .find(|l| l.contains("已确定发布窗口"))
        .expect("stm line");
    assert!(
        stm_line.contains("（发生于 2027-01-01 06:30 UTC）"),
        "{stm_line}"
    );
    assert!(
        stm_line.contains("(关系: 发布窗口 hosted_in 灰度集群)"),
        "{stm_line}"
    );
    assert!(!stm_line.contains('{'));
    assert!(!out.dynamic_context.contains("{\""));
    assert!(!out.dynamic_context.contains("\"subject\""));
}

#[tokio::test]
async fn preferences_map_with_status_key_is_not_mistaken_for_envelope() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"status": "active", "language": "zh"}),
        stm: json!([]),
        sem: json!({"hits": []}),
    });
    let mut r = req();
    r.include_semantic = false;
    r.include_stm = false;
    let out = build_context_for(&backend, r).await.unwrap();
    assert_eq!(
        out.stable_prefix,
        "## User Preferences\n- language: zh\n- status: active"
    );
}

#[tokio::test]
async fn degraded_retrieval_marks_degraded_and_not_prefix_stable() {
    struct FailingBackend;
    #[async_trait]
    impl MemoryBackend for FailingBackend {
        fn name(&self) -> &str {
            "byrag_http"
        }
        async fn write(&self, _: WriteRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn search(&self, _: SearchRequest) -> Result<Value, BackendError> {
            Err(BackendError::new(500, "down"))
        }
        async fn read(&self, _: ReadRequest) -> Result<Value, BackendError> {
            Err(BackendError::new(500, "down"))
        }
        async fn retrieve(&self, _: RetrieveRequest) -> Result<RetrieveData, BackendError> {
            Err(BackendError::new(500, "down"))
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
    let mut r = req();
    r.include_semantic = false;
    r.include_stm = false;
    let out = build_context_for(&FailingBackend, r).await.unwrap();
    assert!(out.degraded);
    assert!(!out.prefix_stable);
    assert_eq!(out.state, "degraded");
    assert!(out.stable_prefix.is_empty());
    assert!(out.dynamic_context.is_empty());
    assert!(out.content.contains(SDK_MEMORY_CONTEXT_RULES));
}

#[tokio::test]
async fn expired_and_superseded_items_are_defensively_filtered() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({"theme": "dark"}),
        stm: json!([
            {
                "summary": "过期摘要",
                "covers_from_turn": 1,
                "covers_to_turn": 2,
                "expires_at": "2020-01-01T00:00:00Z"
            },
            {
                "summary": "被取代摘要",
                "covers_from_turn": 3,
                "covers_to_turn": 4,
                "superseded_by": "entry-new"
            },
            {
                "summary": "有效摘要",
                "covers_from_turn": 5,
                "covers_to_turn": 6
            }
        ]),
        sem: json!({"hits": [
            canonical_semantic_hit("live fact", Value::Null, Value::Null, Value::Null, Value::Null),
            {
                "snippet": "superseded fact",
                "metadata": {"superseded_by": "e2"},
                "data": {
                    "text": "superseded fact",
                    "superseded_by": "e2"
                }
            }
        ]}),
    });
    let mut r = req();
    r.include_superseded = false;
    let out = build_context_for(&backend, r).await.unwrap();
    assert!(out.content.contains("有效摘要"), "{}", out.content);
    assert!(!out.content.contains("过期摘要"), "{}", out.content);
    assert!(!out.content.contains("被取代摘要"), "{}", out.content);
    assert!(out.content.contains("live fact"));
    assert!(!out.content.contains("superseded fact"));

    // With include_superseded = true, the superseded chunks come back.
    let mut r2 = req();
    r2.include_superseded = true;
    let out2 = build_context_for(&backend, r2).await.unwrap();
    assert!(out2.content.contains("被取代摘要"));
    assert!(out2.content.contains("superseded fact"));
    assert!(!out2.content.contains("过期摘要"), "TTL still expires");
}

#[tokio::test]
async fn preferences_accept_canonical_item_and_array_shapes_sorted() {
    let backend = MockBackend::new("recording_mock");
    // Canonical array shape: later entries win on duplicate key; output sorted.
    backend.set_response(MockResponse {
        prefs: json!([
            {"key": "zeta", "value": "old", "type": "string", "recorded_at": "2026-01-01T00:00:00Z"},
            {"key": "alpha", "value": 1, "type": "number", "recorded_at": "2026-01-01T00:00:00Z"},
            {"key": "zeta", "value": "new", "type": "string", "recorded_at": "2026-02-01T00:00:00Z"}
        ]),
        stm: json!([]),
        sem: json!({"hits": []}),
    });
    let mut r = req();
    r.include_semantic = false;
    r.include_stm = false;
    let out = build_context_for(&backend, r.clone()).await.unwrap();
    assert_eq!(
        out.stable_prefix,
        "## User Preferences\n- alpha: 1\n- zeta: new"
    );

    // Single canonical 11-key item.
    backend.set_response(MockResponse {
        prefs: json!({
            "key": "output_language",
            "value": "zh-CN",
            "type": "string",
            "user_id": "alice",
            "valid_from": null,
            "valid_until": null,
            "recorded_at": "2026-01-01T00:00:00Z",
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:00Z",
            "expires_at": null,
            "entry_id": "e1"
        }),
        stm: json!([]),
        sem: json!({"hits": []}),
    });
    let out = build_context_for(&backend, r).await.unwrap();
    assert_eq!(
        out.stable_prefix,
        "## User Preferences\n- output_language: zh-CN"
    );
}

#[tokio::test]
async fn stm_dedupes_identical_summary_text_across_chunks() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({}),
        stm: json!([
            canonical_stm_item("重复摘要", 1, 2),
            canonical_stm_item("重复摘要", 3, 4),
            canonical_stm_item("独有摘要", 5, 6),
        ]),
        sem: json!({"hits": []}),
    });
    let mut r = req();
    r.include_preferences = false;
    r.include_semantic = false;
    let out = build_context_for(&backend, r).await.unwrap();
    assert_eq!(
        out.dynamic_context,
        "## Recent Conversation Memory\n- 重复摘要\n- 独有摘要"
    );
    assert_eq!(out.dynamic_context.matches("重复摘要").count(), 1);
}

#[tokio::test]
async fn stm_occurred_to_is_used_when_occurred_at_and_from_are_null() {
    let backend = MockBackend::new("recording_mock");
    backend.set_response(MockResponse {
        prefs: json!({}),
        stm: json!([{
            "summary": "截止事件",
            "covers_from_turn": 1,
            "covers_to_turn": 2,
            "occurred_at": null,
            "occurred_from": null,
            "occurred_to": "2027-01-01T18:05:00Z"
        }]),
        sem: json!({"hits": []}),
    });
    let mut r = req();
    r.include_preferences = false;
    r.include_semantic = false;
    let out = build_context_for(&backend, r).await.unwrap();
    assert_eq!(
        out.dynamic_context,
        "## Recent Conversation Memory\n- 截止事件 （发生于 2027-01-01 18:05 UTC）"
    );
}

//! Integration tests for the built-in agent's 3-tier memory isolation and
//! 3-phase (`initial` -> `steady` -> `compact`) Prefix-Cache-friendly recall.

use amf_agent::context_builder::{
    build_enhanced_context_cache_friendly, memory_phase_for_turn, MemoryContextScope,
    TurnMemoryPhase,
};
use amf_agent::context_planner::ChatContextPlan;
use amf_agent::runtime::{AgentRuntime, AgentRuntimeDeps, ChatCallContext, LlmClient, TokenStream};
use amf_agent::{ChatMessage, ChatRequest};
use amf_contract::{
    BackendError, ContextRequest, DeleteRequest, GetRequest, MemoryBackend, ReadRequest,
    SearchRequest, WriteRequest,
};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct RecordingBackend {
    reads: Mutex<Vec<ReadRequest>>,
    searches: Mutex<Vec<SearchRequest>>,
    writes: Mutex<Vec<WriteRequest>>,
}

#[async_trait]
impl MemoryBackend for RecordingBackend {
    fn name(&self) -> &str {
        "recording_3t"
    }
    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        self.writes.lock().unwrap().push(req);
        Ok(json!({"entry_id": "e_x", "path": "memory/x.md"}))
    }
    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        self.searches.lock().unwrap().push(req);
        Ok(json!({"hits": [{
            "score": 1.0,
            "snippet": "FACT_X dynamic semantic snippet",
            "path": "memory/2027-01-02.md",
            "line": 1,
            "entry_id": "sem1",
            "tier": "semantic",
            "scope": "project",
            "memory_kind": "semantic_fact",
            "data": {"text": "FACT_X dynamic semantic snippet"}
        }]}))
    }
    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        self.reads.lock().unwrap().push(req.clone());
        match req.tier.as_str() {
            "preferences" => Ok(json!({"zeta_pref": 1, "alpha_pref": "zh-CN"})),
            "stm" => Ok(json!([
                {"summary": "STM_CHUNK_EARLY covers 1..5", "content": "STM_CHUNK_EARLY covers 1..5", "covers_from_turn": 1, "covers_to_turn": 5},
                {"summary": "STM_CHUNK_LATE covers 6..10", "content": "STM_CHUNK_LATE covers 6..10", "covers_from_turn": 6, "covers_to_turn": 10}
            ])),
            _ => Ok(Value::Null),
        }
    }
    async fn get(&self, _: GetRequest) -> Result<Value, BackendError> {
        Ok(Value::Null)
    }
    async fn delete(&self, _: DeleteRequest) -> Result<Value, BackendError> {
        Ok(json!({"deleted": true}))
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

fn base_scope() -> MemoryContextScope {
    MemoryContextScope {
        tenant_id: "t1".into(),
        workspace_id: "ws1".into(),
        user_id: "alice".into(),
        actor_id: "alice".into(),
        actor_role: "user".into(),
        conversation_id: "conv_life".into(),
        stm_max_summaries: 15,
        stm_top_k: 5,
        stm_relevance_threshold: 0.1,
        semantic_top_k: 5,
        include_semantic: true,
        include_preferences: true,
        ..Default::default()
    }
}

fn base_plan() -> ChatContextPlan {
    ChatContextPlan {
        include_wm: false,
        include_preferences: true,
        preference_keys: vec![],
        stm_last_k: 2,
        semantic_top_k: 5,
        notes: String::new(),
    }
}

fn assert_zero_wm_graph(
    reads: &[ReadRequest],
    searches: &[SearchRequest],
    writes: &[WriteRequest],
) {
    assert!(
        reads.iter().all(|r| r.tier != "wm" && r.tier != "graph"),
        "wm/graph read issued: {reads:?}"
    );
    assert!(
        writes.iter().all(|w| w.tier != "wm" && w.tier != "graph"),
        "wm/graph write issued"
    );
    for s in searches {
        assert!(
            s.tiers
                .as_deref()
                .map(|ts| !ts.iter().any(|t| t == "wm" || t == "graph"))
                .unwrap_or(true),
            "wm/graph search tier: {s:?}"
        );
    }
}

#[tokio::test]
async fn three_phase_lifecycle_initial_steady_compact_and_prefix_order() {
    let scope = base_scope();
    let plan = base_plan();
    let history: Vec<Value> = vec![
        json!({"role": "user", "content": "u1"}),
        json!({"role": "assistant", "content": "a1"}),
        json!({"role": "user", "content": "u2"}),
        json!({"role": "assistant", "content": "a2"}),
    ];

    // --- Phase 1: Initial (no history before last_user) ---
    let b_init = RecordingBackend::default();
    assert_eq!(memory_phase_for_turn(&[], 2), TurnMemoryPhase::Initial);
    let c_init = build_enhanced_context_cache_friendly(
        &b_init,
        &scope,
        "first question",
        &[],
        "You are helpful.",
        &json!({}),
        &plan,
        TurnMemoryPhase::Initial,
        0,
    )
    .await;
    {
        let r_init = b_init.reads.lock().unwrap();
        let s_init = b_init.searches.lock().unwrap();
        assert!(
            r_init.iter().any(|r| r.tier == "preferences"),
            "initial reads preferences"
        );
        assert!(
            !r_init.iter().any(|r| r.tier == "stm"),
            "initial must not read stm (no prior chunk needed)"
        );
        assert!(!s_init.is_empty(), "initial recalls query-ranked semantic");
        assert_zero_wm_graph(&r_init, &s_init, &b_init.writes.lock().unwrap());
        // Preferences sorted deterministically in stable_prefix.
        assert!(
            c_init.stable_prefix.find("alpha_pref").unwrap()
                < c_init.stable_prefix.find("zeta_pref").unwrap()
        );
        assert!(c_init.stable_prefix.contains("## User Preferences"));
    }
    // --- Phase 2: Steady (history exists, window not exceeded) ---
    let b_st = RecordingBackend::default();
    assert_eq!(memory_phase_for_turn(&history, 4), TurnMemoryPhase::Steady);
    let c_st = build_enhanced_context_cache_friendly(
        &b_st,
        &scope,
        "steady follow-up",
        &history,
        "You are helpful.",
        &json!({}),
        &plan,
        TurnMemoryPhase::Steady,
        0,
    )
    .await;
    {
        let r_st = b_st.reads.lock().unwrap();
        let s_st = b_st.searches.lock().unwrap();
        assert!(
            r_st.iter().all(|r| r.tier != "stm"),
            "steady turn must NOT read stm"
        );
        assert!(
            s_st.is_empty(),
            "steady turn must NOT run query-ranked semantic search: {s_st:?}"
        );
        assert!(
            c_st.dynamic_context.is_empty(),
            "steady dynamic context empty (prefix cache stays stable): {}",
            c_st.dynamic_context
        );
        assert_zero_wm_graph(&r_st, &s_st, &b_st.writes.lock().unwrap());
        // Stable messages (persona + rules + preferences) precede history and are byte-identical to initial's stable prefix.
        assert!(c_st.messages[0]["content"] == json!("You are helpful."));
        let h_pos = c_st
            .messages
            .iter()
            .position(|m| m["content"] == json!("u1"))
            .unwrap();
        let pref_pos = c_st
            .messages
            .iter()
            .position(|m| {
                m["content"]
                    .as_str()
                    .unwrap_or("")
                    .contains("## User Preferences")
            })
            .unwrap();
        assert!(
            pref_pos < h_pos,
            "preferences placed before verbatim history"
        );
    }
    // --- Phase 3: Compact (older turns dropped by sliding window, max_rounds = 2) ---
    let b_comp = RecordingBackend::default();
    assert_eq!(memory_phase_for_turn(&history, 1), TurnMemoryPhase::Compact);
    let exclude_n = TurnMemoryPhase::Compact.exclude_recent_turns(1);
    assert_eq!(exclude_n, 1);
    let c_comp = build_enhanced_context_cache_friendly(
        &b_comp,
        &scope,
        "compact question",
        &history,
        "You are helpful.",
        &json!({}),
        &plan,
        TurnMemoryPhase::Compact,
        exclude_n,
    )
    .await;
    {
        let r_comp = b_comp.reads.lock().unwrap();
        let s_comp = b_comp.searches.lock().unwrap();
        let stm_reads: Vec<_> = r_comp.iter().filter(|r| r.tier == "stm").collect();
        assert_eq!(stm_reads.len(), 1, "compact reads stm once: {stm_reads:?}");
        assert_eq!(
            stm_reads[0].exclude_recent_turns,
            Some(1),
            "stm read passes exclude_recent_turns = max_rounds"
        );
        assert!(!s_comp.is_empty(), "compact re-recalls semantic");
        assert_zero_wm_graph(&r_comp, &s_comp, &b_comp.writes.lock().unwrap());
        let all_sys: String = c_comp
            .messages
            .iter()
            .filter(|m| m["role"] == "system")
            .filter_map(|m| m["content"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_sys.contains("STM_CHUNK_EARLY"),
            "stm chunk rendered on compact: {all_sys}"
        );
        assert_eq!(
            all_sys.matches("STM_CHUNK_EARLY").count(),
            1,
            "stm summary rendered once: {all_sys}"
        );
    }
}

struct EchoLlm {
    calls: Arc<Mutex<Vec<Vec<Value>>>>,
}

#[async_trait]
impl LlmClient for EchoLlm {
    async fn complete(
        &self,
        _: &str,
        messages: Vec<Value>,
        _: &[Value],
        _: f64,
    ) -> anyhow::Result<Value> {
        self.calls.lock().unwrap().push(messages);
        Ok(json!({"choices": [{"message": {"content": "answer"}}]}))
    }
    async fn stream(
        &self,
        _: &str,
        _: Vec<Value>,
        _: &[Value],
        _: f64,
    ) -> anyhow::Result<TokenStream> {
        anyhow::bail!("no stream")
    }
}

struct CfgStore;
#[async_trait]
impl amf_store::ConfigStore for CfgStore {
    async fn load(&self) -> amf_store::StoreResult<Value> {
        Ok(json!({}))
    }
    async fn save(&self, _: Value) -> amf_store::StoreResult<()> {
        Ok(())
    }
    async fn update(&self, f: Box<dyn FnOnce(&mut Value) + Send>) -> amf_store::StoreResult<Value> {
        let mut v = json!({});
        f(&mut v);
        Ok(v)
    }
}

#[tokio::test]
async fn runtime_chat_turns_never_touch_wm_or_graph_memory_tiers() {
    let _lock = ENV_LOCK.lock().await;
    std::env::set_var("CONTEXT_PLANNER_ENABLED", "0");
    std::env::set_var("MEMORY_DISTILL_ENABLED", "0");
    std::env::set_var("AGENT_STEP_MODE_ENABLED", "0");
    std::env::set_var("AGENT_GATEWAY_HISTORY_ROUNDS", "2");

    let rec = Arc::new(RecordingBackend::default());
    let llm = Arc::new(EchoLlm {
        calls: Arc::new(Mutex::new(Vec::new())),
    });
    let deps = AgentRuntimeDeps {
        memory_backend: rec.clone(),
        conversation_store: Arc::new(amf_store::InMemoryConversationStore::default()),
        auth_store: Arc::new(amf_store::InMemoryAuthStore::new()),
        usage_store: Arc::new(amf_store::SqliteUsageStore::open_in_memory().unwrap()),
        obs_store: Arc::new(amf_store::InMemoryObsStore::new(100, 100)),
        config_store: Arc::new(CfgStore),
    };
    let rt = AgentRuntime::new(deps).with_llm(llm.clone());
    let ctx = ChatCallContext {
        tenant_id: "t_lc".into(),
        workspace_id: "ws_lc".into(),
        user_role: Some("user".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    for turn in 0..4 {
        let req = ChatRequest {
            agent: "pm-minimal".into(),
            user_id: "alice".into(),
            conversation_id: Some("conv_lifecycle_e2e".into()),
            messages: vec![ChatMessage::text("user", format!("turn {turn} question"))],
            temperature: 0.2,
            max_tool_turns: 4,
            stm_top_k: 5,
            stm_max_summaries: 15,
            stm_relevance_threshold: 0.3,
            system_prompt: None,
        };
        let resp = rt.chat(req, ctx.clone()).await;
        assert_eq!(
            resp.status, "success",
            "turn {turn} failed: {:?}",
            resp.error
        );
    }

    {
        let r = rec.reads.lock().unwrap();
        let s = rec.searches.lock().unwrap();
        let w = rec.writes.lock().unwrap();
        assert_zero_wm_graph(&r, &s, &w);
        assert!(
            r.iter().any(|x| x.tier == "preferences"),
            "runtime recalled preferences"
        );
    }
    std::env::remove_var("AGENT_GATEWAY_HISTORY_ROUNDS");
}

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[test]
fn context_request_does_not_force_lifecycle_policy_on_public_api() {
    let json_body =
        json!({"tenant_id": "t", "workspace_id": "w", "query": "q", "include_stm": true});
    let req: ContextRequest = serde_json::from_value(json_body).unwrap();
    assert!(req.include_stm);
    assert_eq!(req.exclude_recent_turns, None);
}

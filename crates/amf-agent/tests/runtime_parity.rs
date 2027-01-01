//! End-to-end runtime parity tests exercising `AgentRuntime` (`/v1/chat` path),
//! persona prompts, step-mode WM steering & tools, policy scoping, applied-only MCP,
//! MCP resources prompt injection, and global tool discovery env flags.

use amf_agent::context_planner::{ContextPlannerSettings, LlmContextPlanner};
use amf_agent::runtime::{AgentRuntime, AgentRuntimeDeps, ChatCallContext, LlmClient, TokenStream};
use amf_agent::{ChatMessage, ChatRequest, McpClient, McpToolSpec};
use amf_contract::{MemoryBackend, WriteRequest};
use amf_memory_core::{LocalConfig, LocalFileBackend};
use async_trait::async_trait;
use axum::{
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}
impl EnvGuard {
    fn clean(keys: &[&'static str]) -> Self {
        let mut saved = Vec::new();
        for &k in keys {
            saved.push((k, std::env::var(k).ok()));
            std::env::remove_var(k);
        }
        Self { saved }
    }
}
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

type LlmCapture = (Vec<Value>, Vec<Value>);

struct CapturingLlm {
    calls: Arc<Mutex<Vec<LlmCapture>>>,
    #[allow(dead_code)]
    tool_calls_to_emit: Mutex<Vec<Value>>,
}

impl CapturingLlm {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            tool_calls_to_emit: Mutex::new(Vec::new()),
        }
    }
    fn recorded(&self) -> Vec<LlmCapture> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl LlmClient for CapturingLlm {
    async fn complete(
        &self,
        _model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        _temperature: f64,
    ) -> anyhow::Result<Value> {
        self.calls.lock().unwrap().push((messages, tools.to_vec()));
        let mut tc = self.tool_calls_to_emit.lock().unwrap();
        if !tc.is_empty() {
            return Ok(json!({"tool_calls": [tc.remove(0)]}));
        }
        Ok(json!({"choices": [{"message": {"content": "mock-answer"}}]}))
    }

    async fn stream(
        &self,
        _model: &str,
        _messages: Vec<Value>,
        _tools: &[Value],
        _temperature: f64,
    ) -> anyhow::Result<TokenStream> {
        anyhow::bail!("stream not used in tests")
    }
}

struct ConfigStoreMem {
    inner: Arc<parking_lot::Mutex<Value>>,
}

#[async_trait]
impl amf_store::ConfigStore for ConfigStoreMem {
    async fn load(&self) -> amf_store::StoreResult<Value> {
        Ok(self.inner.lock().clone())
    }
    async fn save(&self, cfg: Value) -> amf_store::StoreResult<()> {
        *self.inner.lock() = cfg;
        Ok(())
    }
    async fn update(
        &self,
        updater: Box<dyn FnOnce(&mut Value) + Send>,
    ) -> amf_store::StoreResult<Value> {
        let mut g = self.inner.lock();
        updater(&mut g);
        Ok(g.clone())
    }
}

fn clean_runtime_env() -> EnvGuard {
    EnvGuard::clean(&[
        "CONTEXT_PLANNER_ENABLED",
        "CONTEXT_PLANNER_OPENAI_API_KEY",
        "CONTEXT_PLANNER_OPENAI_BASE_URL",
        "AGENT_STEP_MODE",
        "AGENT_STEP_MODE_ENABLED",
        "AGENT_REFERENCE_RUNTIME_GLOBAL_TOOLS_ENABLED",
        "AGENT_MEMORY_MCP_SERVERS",
        "AGENT_MEMORY_MCP_STDIO",
        "MCP_STDIO_COMMAND",
        "AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK",
        "AGENT_STM_CONTEXT_LAST_K",
        "AGENT_GRAPH_CONTEXT_TOP_K",
        "AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S",
        "AGENT_ENABLE_MEMORY_CONTEXT_TOOLS",
    ])
}

async fn seed_active_step_mode(
    rt: &AgentRuntime,
    conv_id: &str,
    user_id: &str,
    state: &serde_json::Map<String, Value>,
) {
    let store_conv_id = format!("t1:ws1:{user_id}:{conv_id}");
    let mut meta = serde_json::Map::new();
    meta.insert(
        amf_agent::wm::ACTIVE_STEP_MODE_META_KEY.into(),
        Value::Object(state.clone()),
    );
    let msgs = vec![
        serde_json::json!({"role": "user", "content": "start plan"}),
        serde_json::json!({"role": "assistant", "content": "plan ready"}),
    ];
    // CompatConversationStore writes to the local fallback store first (then may return
    // Redis connection error when no local Redis is running — ignored just like turn_loop).
    let _ = rt
        .conversation_store
        .put(&store_conv_id, user_id, &msgs, &meta)
        .await;
}

fn build_runtime(
    file_root: &std::path::Path,
    llm: Arc<CapturingLlm>,
    cfg_value: Value,
) -> (AgentRuntime, Arc<LocalFileBackend>) {
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: file_root.to_path_buf(),
            rebuild_enabled: false,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let store_cfg = Arc::new(parking_lot::Mutex::new(cfg_value));
    let deps = AgentRuntimeDeps {
        memory_backend: backend.clone(),
        conversation_store: Arc::new(amf_store::InMemoryConversationStore::default()),
        auth_store: Arc::new(amf_store::InMemoryAuthStore::new()),
        usage_store: Arc::new(amf_store::SqliteUsageStore::open_in_memory().unwrap()),
        obs_store: Arc::new(amf_store::InMemoryObsStore::new(1000, 1000)),
        config_store: Arc::new(ConfigStoreMem { inner: store_cfg }),
    };
    let rt = AgentRuntime::new(deps).with_llm(llm);
    (rt, backend)
}

fn ctx_for(tenant: &str, ws: &str, _user: &str) -> ChatCallContext {
    ChatCallContext {
        tenant_id: tenant.into(),
        workspace_id: ws.into(),
        user_role: Some("user".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn req_for(agent: &str, user: &str, text: &str) -> ChatRequest {
    ChatRequest {
        agent: agent.into(),
        user_id: user.into(),
        conversation_id: Some("conv_test_1".into()),
        messages: vec![ChatMessage::text("user", text)],
        temperature: 0.2,
        max_tool_turns: 12,
        stm_top_k: 5,
        stm_max_summaries: 15,
        stm_relevance_threshold: 0.3,
        system_prompt: None,
    }
}

fn system_messages(captured: &[(Vec<Value>, Vec<Value>)]) -> Vec<String> {
    captured
        .iter()
        .flat_map(|(msgs, _)| msgs.iter())
        .filter(|m| m.get("role").and_then(Value::as_str) == Some("system"))
        .map(|m| m["content"].as_str().unwrap_or("").to_string())
        .collect()
}

#[tokio::test]
async fn c09_builtin_and_custom_agent_persona_system_prompt_in_chat_messages() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();
    for (agent_key, expected_prompt) in [
        (
            "code-assistant",
            amf_agent::registry::CODE_ASSISTANT_SYSTEM_PROMPT,
        ),
        ("pm-minimal", "You are a helpful business agent."),
    ] {
        let dir = tempfile_dir();
        let llm = Arc::new(CapturingLlm::new());
        let (rt, _) = build_runtime(&dir, llm.clone(), json!({}));
        let resp = rt
            .chat(
                req_for(agent_key, "alice", "Hello"),
                ctx_for("t1", "ws1", "alice"),
            )
            .await;
        assert_eq!(resp.status, "success", "err={:?}", resp.error);
        let rec = llm.recorded();
        assert!(!rec.is_empty());
        let msgs = &rec[0].0;
        assert_eq!(msgs[0]["role"], "system");
        let first_content = msgs[0]["content"].as_str().unwrap_or("");
        assert_eq!(
            first_content, expected_prompt,
            "persona prompt must be first system message"
        );
        assert!(system_messages(&rec)
            .iter()
            .any(|s| s.contains("## Memory Use Rules")));
        std::fs::remove_dir_all(&dir).ok();
    }

    // Workspace override prepends before persona (Python `demo_agent.py:413-428`).
    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let cfg = json!({
        "tenant_workspace_system_prompts": {
            "t1": {"ws1": "WORKSPACE OVERRIDE PROMPT"}
        }
    });
    let (rt, _) = build_runtime(&dir, llm.clone(), cfg);
    let resp = rt
        .chat(
            req_for("pm-minimal", "bob", "Hi"),
            ctx_for("t1", "ws1", "bob"),
        )
        .await;
    assert_eq!(resp.status, "success");
    let rec = llm.recorded();
    let msgs = &rec[0].0;
    assert_eq!(msgs[0]["content"], "WORKSPACE OVERRIDE PROMPT");
    assert_eq!(msgs[1]["content"], "You are a helpful business agent.");
    assert!(msgs[2]["content"]
        .as_str()
        .unwrap()
        .contains("## Memory Use Rules"));

    // Request `system_prompt` beats workspace override.
    let mut req = req_for("pm-minimal", "bob", "Hi again");
    req.conversation_id = Some("conv_test_2".into());
    req.system_prompt = Some("REQUEST OVERRIDE".into());
    let _ = rt.chat(req, ctx_for("t1", "ws1", "bob")).await;
    let rec = llm.recorded();
    assert_eq!(rec[1].0[0]["content"], "REQUEST OVERRIDE");
    assert_eq!(rec[1].0[1]["content"], "You are a helpful business agent.");
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn c10_active_step_mode_injects_steering_exposes_tool_without_wm_tier() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();
    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let (rt, _backend) = build_runtime(&dir, llm.clone(), json!({}));

    // Seed active step-mode WM via put_wm (same as step-mode confirmation write).
    let wm_state = amf_agent::step_mode::build_wm_state_for_steps(
        "conv_step1",
        "alice",
        "Ship release",
        &["Prepare notes".into(), "Publish announcement".into()],
        "step_mode",
    );
    seed_active_step_mode(&rt, "conv_step1", "alice", &wm_state).await;

    // Read WM back via manage_working_memory to verify stored state roundtrip.
    let mut req = req_for("pm-minimal", "alice", "Continue");
    req.conversation_id = Some("conv_step1".into());
    let resp = rt.chat(req, ctx_for("t1", "ws1", "alice")).await;
    assert_eq!(resp.status, "success", "err={:?}", resp.error);

    let rec = llm.recorded();
    assert!(!rec.is_empty());
    let (msgs, tools) = &rec[rec.len() - 1];
    let sys_texts: Vec<&str> = msgs
        .iter()
        .filter(|m| m["role"] == "system")
        .map(|m| m["content"].as_str().unwrap_or(""))
        .collect();
    let steer = sys_texts
        .iter()
        .find(|s| s.contains("You are executing a long-running task step-by-step"))
        .expect("steering prompt must be injected for active step-mode WM");
    assert!(steer.contains("Goal: Ship release"));
    assert!(steer.contains("Next step (1): Prepare notes"));
    assert!(steer
        .contains("manage_working_memory(action=\"update_step\", step_id=\"1\", status=\"done\")"));

    let tool_names: Vec<&str> = tools
        .iter()
        .map(|t| {
            t.get("name")
                .and_then(Value::as_str)
                .or_else(|| t["function"]["name"].as_str())
                .unwrap_or("")
        })
        .collect();
    assert!(
        tool_names.contains(&"manage_working_memory"),
        "tools={tool_names:?}"
    );

    // Tool-policy denylist must still hide manage_working_memory even with active WM.
    let dir2 = tempfile_dir();
    let llm2 = Arc::new(CapturingLlm::new());
    let cfg2 = json!({
        "workspace_tool_policies": {
            "t1": {"ws1": {"denylist": ["manage_working_memory"], "allowlist": [], "overrides": {}}}
        }
    });
    let (rt2, _b2) = build_runtime(&dir2, llm2.clone(), cfg2);
    seed_active_step_mode(&rt2, "conv_step2", "alice", &wm_state).await;
    let mut req2 = req_for("pm-minimal", "alice", "Continue");
    req2.conversation_id = Some("conv_step2".into());
    let _ = rt2.chat(req2, ctx_for("t1", "ws1", "alice")).await;
    let rec2 = llm2.recorded();
    let tool_names2: Vec<&str> = rec2[0]
        .1
        .iter()
        .map(|t| t.get("name").and_then(Value::as_str).unwrap_or(""))
        .collect();
    assert!(!tool_names2.contains(&"manage_working_memory"));

    // Step-mode state lives in conversation metadata, NEVER in a `wm/` memory tier file.
    let wm_files: Vec<_> = find_files(&dir, ".md")
        .into_iter()
        .filter(|p| p.to_string_lossy().contains("/wm/") || p.to_string_lossy().contains("wm/"))
        .collect();
    assert!(
        wm_files.is_empty(),
        "wm memory tier files must never be written: {wm_files:?}"
    );
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&dir2).ok();
}

#[tokio::test]
async fn c16_chat_stm_and_preference_policy_flags_honored() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();

    // stm_max_summaries = 0 via request -> no STM section injected.
    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let (rt, backend) = build_runtime(&dir, llm.clone(), json!({}));
    backend.write(WriteRequest {
        tenant_id: "t1".into(), workspace_id: "ws1".into(), tier: "stm".into(), scope: "conversation".into(),
        content: "Discussed Falcon".into(),
        metadata: serde_json::from_value(json!({"stm_summary": {"round_id": 1, "summary": "Discussed Falcon", "final_answer": "FalconUniqueSummary"}})).unwrap(),
        target: None, conversation_id: Some("conv_test_1".into()), task_id: None, user_id: Some("alice".into()),
        key: None, value: None, subject: None, relation: None, obj: None, state: None, ttl_s: None,
        actor_user_id: Some("alice".into()), actor_role: Some("user".into()),
            ..Default::default()}).await.unwrap();

    let mut req0 = req_for("pm-minimal", "alice", "Continue project");
    req0.stm_max_summaries = 0;
    let r = rt.chat(req0, ctx_for("t1", "ws1", "alice")).await;
    assert_eq!(r.status, "success");
    let rec = llm.recorded();
    let blob = system_messages(&rec).join("\n");
    assert!(
        !blob.contains("FalconUniqueSummary"),
        "stm=0 must skip STM injection: {blob}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

struct FakeMcpClient {
    ns: String,
    tools: Vec<McpToolSpec>,
    resources: Vec<Value>,
    list_tools_calls: Arc<AtomicUsize>,
}
#[async_trait]
impl McpClient for FakeMcpClient {
    fn namespace(&self) -> &str {
        &self.ns
    }
    async fn initialize(&self) -> anyhow::Result<Value> {
        Ok(json!({"ok": true}))
    }
    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>> {
        self.list_tools_calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.tools.clone())
    }
    async fn call_tool(&self, _name: &str, _arguments: Value) -> anyhow::Result<Value> {
        Ok(json!({"ok": true}))
    }
    async fn list_resources(&self) -> anyhow::Result<Vec<Value>> {
        Ok(self.resources.clone())
    }
}

#[tokio::test]
async fn m17_applied_only_workspace_mcp_activation_and_snapshot_isolation() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();
    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let draft_cfg = json!({
        "tenant_workspace_mcp": {
            "t1": {
                "ws1": {
                    "mcp_http_url": "https://mcp.context7.com/mcp",
                    "mcp_http_namespace": "context7"
                }
            }
        }
    });
    let (rt, _) = build_runtime(&dir, llm.clone(), draft_cfg.clone());

    // Draft saved (not applied): workspace MCP clients must be empty.
    let clients = rt.workspace_mcp_clients(&draft_cfg, "t1", "ws1").await;
    assert!(
        clients.is_empty(),
        "draft workspace MCP must not activate before apply"
    );
    let tools = rt
        .build_turn_tools(
            &draft_cfg,
            &req_for("pm-minimal", "u", "docs for react"),
            &ctx_for("t1", "ws1", "u"),
            "docs for react",
            &[],
            "c",
            "user",
            false,
        )
        .await;
    assert!(tools
        .visible_names
        .iter()
        .all(|n| !n.starts_with("context7.")));

    // Apply snapshot into registry -> clients built from snapshot.
    rt.applied_mcp.set("t1", "ws1", draft_cfg.clone());
    let applied = rt.workspace_mcp_clients(&draft_cfg, "t1", "ws1").await;
    assert!(applied.contains_key("context7"));

    // Editing draft afterwards does NOT change chat MCP until next apply.
    let edited_draft = json!({
        "tenant_workspace_mcp": {
            "t1": {"ws1": {"mcp_http_url": "https://mcp.neon.tech/mcp", "mcp_http_namespace": "neon"}}
        }
    });
    let still_old = rt.workspace_mcp_clients(&edited_draft, "t1", "ws1").await;
    assert!(still_old.contains_key("context7") && !still_old.contains_key("neon"));

    // Re-apply replaces snapshot.
    rt.applied_mcp.set("t1", "ws1", edited_draft.clone());
    let after_reapply = rt.workspace_mcp_clients(&edited_draft, "t1", "ws1").await;
    assert!(after_reapply.contains_key("neon") && !after_reapply.contains_key("context7"));
    rt.applied_mcp.remove("t1", "ws1");
    assert!(rt
        .workspace_mcp_clients(&edited_draft, "t1", "ws1")
        .await
        .is_empty());
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn mcp_discovery_cache_ttl_env_controls_tool_list_caching() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();
    let _e2 = EnvGuard::clean(&[]);
    std::env::set_var("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S", "300");
    struct RestoreTtl(Option<String>);
    impl Drop for RestoreTtl {
        fn drop(&mut self) {
            match &self.0 {
                Some(v) => std::env::set_var("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S", v),
                None => std::env::remove_var("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S"),
            }
        }
    }
    let _rt = RestoreTtl(None);

    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let (rt, _) = build_runtime(&dir, llm, json!({}));
    let counter = Arc::new(AtomicUsize::new(0));
    let fake = Arc::new(FakeMcpClient {
        ns: "context7".into(),
        tools: vec![McpToolSpec {
            name: "resolve-library-id".into(),
            description: "Resolve a package name to a Context7 library id".into(),
            input_schema: json!({"type": "object", "properties": {}})
                .as_object()
                .unwrap()
                .clone(),
        }],
        resources: Vec::new(),
        list_tools_calls: counter.clone(),
    });
    let mut map = HashMap::new();
    map.insert("context7".to_string(), fake as Arc<dyn McpClient>);
    let policy_cfg = json!({
        "tenant_workspace_mcp": {"t_ws": {"ws_disc": {}}}
    });
    // Prime workspace_mcp_cache with our fake client by inserting a fake snapshot fingerprint? Instead test build_turn_tools_with_mcp.
    let req = req_for("pm-minimal", "u", "docs for react");
    let ctx = ctx_for("t_cache_unique", "ws_unique", "u");
    let t1 = rt
        .build_turn_tools_with_mcp(
            &policy_cfg,
            &req,
            &ctx,
            "docs for react",
            &[],
            "c",
            "user",
            false,
            Some(map.clone()),
        )
        .await;
    assert!(t1
        .visible_names
        .iter()
        .any(|n| n == "context7.resolve-library-id"));
    assert_eq!(counter.load(Ordering::SeqCst), 1);
    // Second call within TTL uses cache -> no additional list_tools call.
    let _ = rt
        .build_turn_tools_with_mcp(
            &policy_cfg,
            &req,
            &ctx,
            "docs for react",
            &[],
            "c",
            "user",
            false,
            Some(map.clone()),
        )
        .await;
    assert_eq!(
        counter.load(Ordering::SeqCst),
        1,
        "cache TTL should avoid rediscovery"
    );
    let _ = map;

    // Setting TTL = 0 disables caching.
    std::env::set_var("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S", "0");
    let _ = rt
        .build_turn_tools_with_mcp(
            &policy_cfg,
            &req,
            &ctx,
            "docs for react",
            &[],
            "c",
            "user",
            false,
            Some(map.clone()),
        )
        .await;
    let _ = rt
        .build_turn_tools_with_mcp(
            &policy_cfg,
            &req,
            &ctx,
            "docs for react",
            &[],
            "c",
            "user",
            false,
            Some(map.clone()),
        )
        .await;
    assert_eq!(
        counter.load(Ordering::SeqCst),
        3,
        "TTL=0 must rediscover every time"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn m19_global_tools_discovery_env_gated_and_intent_filtered() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();

    // Start a tiny local MCP HTTP server exposing a documentation namespace tool `context7`.
    let tools_list_calls = Arc::new(AtomicUsize::new(0));
    let counter = tools_list_calls.clone();
    let app = Router::new().route(
        "/mcp",
        post(move |Json(body): Json<Value>| {
            let counter = counter.clone();
            async move {
                let method = body.get("method").and_then(Value::as_str).unwrap_or("");
                if method == "tools/list" {
                    counter.fetch_add(1, Ordering::SeqCst);
                    Json(json!({
                        "jsonrpc": "2.0", "id": body["id"],
                        "result": {"tools": [{"name": "resolve-library-id", "description": "Resolve package library id", "inputSchema": {"type": "object", "properties": {}}}]}
                    }))
                } else {
                    Json(json!({"jsonrpc": "2.0", "id": body.get("id").cloned().unwrap_or(json!(1)), "result": {}}))
                }
            }
        }),
    ).route("/health", get(|| async { "ok" }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let servers_json = json!([{
        "name": "context7", "transport": "http", "namespace": "context7",
        "url": format!("http://{addr}/mcp")
    }])
    .to_string();
    std::env::set_var("AGENT_MEMORY_MCP_SERVERS", &servers_json);

    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let (rt, _) = build_runtime(&dir, llm, json!({}));

    // Default flag off -> global tools NOT discovered even with external intent.
    let req = req_for("pm-minimal", "u", "react 官方文档");
    let ctx = ctx_for("t_g", "w_g", "u");
    let tools_off = rt
        .build_turn_tools(
            &json!({}),
            &req,
            &ctx,
            "react 官方文档",
            &[],
            "c",
            "user",
            false,
        )
        .await;
    assert!(
        tools_off
            .visible_names
            .iter()
            .all(|n| !n.starts_with("context7.")),
        "global tools must default OFF: {:?}",
        tools_off.visible_names
    );

    // Flag ON + documentation intent -> discovered.
    std::env::set_var("AGENT_REFERENCE_RUNTIME_GLOBAL_TOOLS_ENABLED", "1");
    let tools_on = rt
        .build_turn_tools(
            &json!({}),
            &req,
            &ctx,
            "react 官方文档",
            &[],
            "c",
            "user",
            false,
        )
        .await;
    assert!(
        tools_on
            .visible_names
            .iter()
            .any(|n| n.starts_with("context7.")),
        "global tools must appear when enabled with intent: {:?}",
        tools_on.visible_names
    );

    // Business memory query -> intent filter prevents global discovery.
    let tools_biz = rt
        .build_turn_tools(
            &json!({}),
            &req,
            &ctx,
            "finance_mrr 上游依赖是什么",
            &[],
            "c",
            "user",
            false,
        )
        .await;
    assert!(tools_biz
        .visible_names
        .iter()
        .all(|n| !n.starts_with("context7.")));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn mcp_resources_injected_into_chat_prompt_context() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();
    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let (rt, _) = build_runtime(&dir, llm.clone(), json!({}));

    // Preload a fake MCP client into workspace_mcp_cache using the exact snapshot fingerprint.
    let snapshot = json!({
        "tenant_workspace_mcp": {
            "t_res": {"ws_res": {"mcp_http_url": "https://mcp.context7.com/mcp", "mcp_http_namespace": "docsns"}}
        },
        "tenant_workspace_mcp_secrets": {}
    });
    rt.applied_mcp.set("t_res", "ws_res", snapshot.clone());
    let mcp_block = snapshot["tenant_workspace_mcp"]["t_res"]["ws_res"].clone();
    let fp = serde_json::to_string(&json!({"mcp": mcp_block, "secrets": json!({})})).unwrap();
    let fake = Arc::new(FakeMcpClient {
        ns: "docsns".into(),
        tools: Vec::new(),
        resources: vec![
            json!({"uri": "file:///guide.md", "name": "Guide", "mimeType": "text/markdown"}),
        ],
        list_tools_calls: Arc::new(AtomicUsize::new(0)),
    });
    rt.workspace_mcp_cache.lock().insert(
        "t_res\0ws_res".to_string(),
        (
            fp,
            HashMap::from([("docsns".to_string(), fake as Arc<dyn McpClient>)]),
        ),
    );

    let req = req_for("pm-minimal", "u", "hello");
    let mut ctx = ctx_for("t_res", "ws_res", "u");
    ctx.trace_id = Some("tres1".into());
    let resp = rt.chat(req, ctx).await;
    assert_eq!(resp.status, "success");
    let rec = llm.recorded();
    let blob = system_messages(&rec).join("\n");
    assert!(
        blob.contains("## MCP Resources"),
        "MCP resources section missing: {blob}"
    );
    assert!(blob.contains("Guide (file:///guide.md) [text/markdown]"));
    std::fs::remove_dir_all(&dir).ok();
}

#[tokio::test]
async fn c11_context_planner_enabled_applies_plan_to_chat_context() {
    let _lock = ENV_LOCK.lock().await;
    let _env = clean_runtime_env();

    // Mock planner HTTP server.
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = hits.clone();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let hits_c = hits_c.clone();
            async move {
                hits_c.fetch_add(1, Ordering::SeqCst);
                Json(json!({
                    "choices": [{"message": {"content": "{\"include\":{\"preferences\":{\"enabled\":false},\"stm\":{\"enabled\":false},\"semantic\":{\"enabled\":false}},\"notes\":\"disable heavy lanes\"}"}}]
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let dir = tempfile_dir();
    let llm = Arc::new(CapturingLlm::new());
    let (rt, backend) = build_runtime(&dir, llm.clone(), json!({}));
    backend
        .write(WriteRequest {
            tenant_id: "t1".into(),
            workspace_id: "ws1".into(),
            tier: "preferences".into(),
            scope: "user".into(),
            content: "dark".into(),
            metadata: serde_json::from_value(
                json!({"key": "theme_color", "value": "dark", "user_id": "alice"}),
            )
            .unwrap(),
            target: None,
            conversation_id: None,
            task_id: None,
            user_id: Some("alice".into()),
            key: Some("theme_color".into()),
            value: Some(json!("dark")),
            subject: None,
            relation: None,
            obj: None,
            state: None,
            ttl_s: None,
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
        .unwrap();

    // Disabled planner -> preference IS injected (default policy).
    let r1 = rt
        .chat(
            req_for("pm-minimal", "alice", "what is my theme_color?"),
            ctx_for("t1", "ws1", "alice"),
        )
        .await;
    assert_eq!(r1.status, "success");
    let blob1 = system_messages(&llm.recorded()).join("\n");
    assert!(
        blob1.contains("theme_color"),
        "preferences expected by default: {blob1}"
    );
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "disabled planner must not make HTTP calls"
    );

    // Enable planner pointing at mock -> planner disables preferences -> preference NOT in prompt.
    std::env::set_var("CONTEXT_PLANNER_ENABLED", "1");
    std::env::set_var("CONTEXT_PLANNER_OPENAI_API_KEY", "test-planner-key");
    std::env::set_var("CONTEXT_PLANNER_OPENAI_BASE_URL", format!("http://{addr}"));
    std::env::set_var("CONTEXT_PLANNER_OPENAI_API_STYLE", "chat");
    let mut req2 = req_for("pm-minimal", "alice", "what is my theme_color?");
    req2.conversation_id = Some("conv_test_2".into());
    let r2 = rt.chat(req2, ctx_for("t1", "ws1", "alice")).await;
    assert_eq!(r2.status, "success");
    let rec2 = llm.recorded();
    let blob2 = system_messages(&rec2[rec2.len() - 1..]).join("\n");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "planner HTTP called exactly once"
    );
    assert!(
        !blob2.contains("## User Preferences"),
        "planner disabled preferences: {blob2}"
    );
    assert!(!blob2.contains("## Relevant Conversation History"));

    // Missing credentials with CONTEXT_PLANNER_ENABLED=1 -> returns defaults without panicking.
    std::env::remove_var("CONTEXT_PLANNER_OPENAI_API_KEY");
    std::env::remove_var("OPENAI_API_KEY");
    let planner = LlmContextPlanner::from_env();
    assert!(!planner.is_enabled());
    let d = amf_agent::context_planner::ChatContextPlan {
        include_wm: true,
        preference_keys: vec![],
        stm_last_k: 5,
        semantic_top_k: 5,
        notes: String::new(),
        include_preferences: true,
    };
    assert_eq!(planner.plan("q", &d).await, d);
    let _ = ContextPlannerSettings::default();
    std::fs::remove_dir_all(&dir).ok();
}

fn tempfile_dir() -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("amf_w3_test_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn find_files(root: &std::path::Path, suffix: &str) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(root) {
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.extend(find_files(&p, suffix));
            } else if p
                .file_name()
                .and_then(|s| s.to_str())
                .map(|n| n.ends_with(suffix))
                .unwrap_or(false)
            {
                out.push(p);
            }
        }
    }
    out
}

use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::process::Output;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

#[derive(Debug, Clone)]
struct LlmCall {
    seq: usize,
    body: Value,
}

#[derive(Default)]
struct MockState {
    llm_calls: Mutex<Vec<LlmCall>>,
    memory_writes: Mutex<Vec<(HashMap<String, String>, Value)>>,
    planner_responses: Mutex<Vec<String>>,
}

async fn handle_chat_completions(
    State(state): State<Arc<MockState>>,
    _headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let seq = {
        let mut calls = state.llm_calls.lock().unwrap();
        let s = calls.len();
        calls.push(LlmCall {
            seq: s,
            body: body.clone(),
        });
        s
    };
    let messages = body
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let user_text = messages
        .iter()
        .rev()
        .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|m| m.get("content").and_then(Value::as_str))
        .unwrap_or("")
        .to_string();

    let content = if messages
        .first()
        .and_then(|m| m.get("content").and_then(Value::as_str))
        == Some(amf_task_graph::CODE_ASSISTANT_SYSTEM_PROMPT)
    {
        if user_text.contains("Task: t1") {
            "OUTPUT_FROM_T1".to_string()
        } else if user_text.contains("Task: t2") {
            "OUTPUT_FROM_T2".to_string()
        } else if user_text.contains("Task: t3") {
            "FINAL_SYNTHESIZED_ANSWER".to_string()
        } else {
            format!("OTHER_OUTPUT seq={seq}")
        }
    } else {
        let next = {
            let mut queue = state.planner_responses.lock().unwrap();
            if queue.is_empty() {
                None
            } else {
                Some(queue.remove(0))
            }
        };
        next.unwrap_or_else(default_dag_text)
    };

    (
        StatusCode::OK,
        Json(json!({
            "id": format!("chatcmpl-{seq}"),
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": content},
                "finish_reason": "stop"
            }]
        })),
    )
}

async fn handle_memory_write(
    State(state): State<Arc<MockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let hdrs: HashMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|s| (k.as_str().to_ascii_lowercase(), s.to_string()))
        })
        .collect();
    let key_ok = hdrs
        .get("x-agent-memory-service-key")
        .map(|s| s == "secret-mem-key")
        .unwrap_or(false);
    if !key_ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "invalid service key"})),
        );
    }
    let mut writes = state.memory_writes.lock().unwrap();
    let idx = writes.len() + 1;
    writes.push((hdrs, body));
    (
        StatusCode::OK,
        Json(json!({
            "status": "success",
            "data": {
                "entry_id": format!("entry_{idx}"),
                "path": format!("wm/entry_{idx}.md"),
                "line_start": 1
            }
        })),
    )
}

fn default_dag_text() -> String {
    json!({
        "version": "v1",
        "goal": "Ship feature",
        "constraints": ["stay safe"],
        "tasks": [
            {
                "id": "t1",
                "role": "research",
                "agent_id": "researcher_1",
                "depends_on": [],
                "instructions": "Research the problem",
                "inputs": {"artifacts_from": []},
                "parallel_group": "g1",
                "artifact": {"name": "research_notes", "persist": true, "tier": "wm", "scope": "orchestration"}
            },
            {
                "id": "t2",
                "role": "implement",
                "agent_id": "implementer",
                "depends_on": ["t1"],
                "instructions": "Implement fix",
                "inputs": {"artifacts_from": ["t1"]},
                "artifact": {"name": "impl_patch", "persist": true, "tier": "wm", "scope": "orchestration"}
            },
            {
                "id": "t3",
                "role": "synthesize",
                "agent_id": "synthesizer",
                "depends_on": ["t2"],
                "instructions": "Synthesize final report",
                "inputs": {"artifacts_from": ["t2"]},
                "artifact": {"name": "final_report", "persist": true, "tier": "wm", "scope": "orchestration"}
            }
        ],
        "final": {"task_id": "t3", "merge_tasks": [], "format": "report"}
    })
    .to_string()
}

struct MockServers {
    llm_url: String,
    memory_url: String,
    state: Arc<MockState>,
}

async fn start_mock_servers() -> MockServers {
    let state = Arc::new(MockState::default());
    let llm_app = Router::new()
        .route("/v1/chat/completions", post(handle_chat_completions))
        .route("/chat/completions", post(handle_chat_completions))
        .with_state(Arc::clone(&state));
    let mem_app = Router::new()
        .route("/v1/memory/write", post(handle_memory_write))
        .with_state(Arc::clone(&state));

    let llm_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let llm_addr = llm_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(llm_listener, llm_app).await.unwrap();
    });

    let mem_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mem_addr = mem_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(mem_listener, mem_app).await.unwrap();
    });

    MockServers {
        llm_url: format!("http://{llm_addr}/v1"),
        memory_url: format!("http://{mem_addr}"),
        state,
    }
}

struct BinaryRun {
    cwd: PathBuf,
    message: String,
    extra_args: Vec<String>,
}

impl BinaryRun {
    fn new(memory_url: &str, message: &str) -> Self {
        Self {
            cwd: std::env::temp_dir(),
            message: message.to_string(),
            extra_args: vec![
                "--memory-url".into(),
                memory_url.into(),
                "--tenant-id".into(),
                "t_test".into(),
                "--workspace-id".into(),
                "ws_test".into(),
            ],
        }
    }

    fn arg(mut self, flag: &str, value: &str) -> Self {
        self.extra_args.push(flag.to_string());
        self.extra_args.push(value.to_string());
        self
    }

    fn flag(mut self, flag: &str) -> Self {
        self.extra_args.push(flag.to_string());
        self
    }

    fn cwd(mut self, dir: &std::path::Path) -> Self {
        self.cwd = dir.to_path_buf();
        self
    }

    async fn run(&self, llm_url: &str) -> Output {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_amf-task-graph"));
        cmd.env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .env("OPENAI_BASE_URL", llm_url)
            .env("OPENAI_API_KEY", "test-openai-key")
            .env("OPENAI_MODEL", "mock-model")
            .env("OPENAI_API_STYLE", "chat")
            .env("MEMORY_SERVICE_API_KEY", "secret-mem-key")
            .current_dir(&self.cwd)
            .arg("--message")
            .arg(&self.message)
            .args(&self.extra_args);
        tokio::time::timeout(std::time::Duration::from_secs(30), cmd.output())
            .await
            .expect("binary timed out")
            .expect("failed to spawn binary")
    }
}

#[test]
fn json_extraction_matches_python_variants() {
    assert_eq!(
        amf_task_graph::extract_json_object("{\"a\": 1}"),
        "{\"a\": 1}"
    );
    assert_eq!(
        amf_task_graph::extract_json_object("intro\n```json\n{\"a\": 2}\n```\noutro"),
        "{\"a\": 2}"
    );
    assert_eq!(
        amf_task_graph::extract_json_object("Here is JSON: {\"a\": 3} thanks"),
        "{\"a\": 3}"
    );
}

#[test]
fn default_planner_md_falls_back_to_embedded_instructions() {
    let tmp = tempfile::tempdir().unwrap();
    let text = amf_task_graph::load_planner_instructions(std::path::Path::new(
        "workflows/AUTO_TASK_GRAPH.md",
    ))
    .unwrap();
    let _ = tmp;
    let missing_explicit =
        amf_task_graph::load_planner_instructions(&tmp.path().join("workflows/AUTO_TASK_GRAPH.md"));
    assert!(missing_explicit.is_err());
    assert!(text.contains("TaskGraph"));
    assert_eq!(text, amf_task_graph::DEFAULT_COORDINATOR_INSTRUCTIONS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cli_requires_message_and_valid_isolation() {
    let bin = env!("CARGO_BIN_EXE_amf-task-graph");
    let missing_msg = tokio::process::Command::new(bin)
        .env_clear()
        .output()
        .await
        .unwrap();
    assert!(!missing_msg.status.success());

    let bad_iso = tokio::process::Command::new(bin)
        .env_clear()
        .args(["--message", "hi", "--isolation", "bogus"])
        .output()
        .await
        .unwrap();
    assert!(!bad_iso.status.success());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dag_executes_in_dependency_order_and_persists_artifacts() {
    let servers = start_mock_servers().await;
    let tmp = tempfile::tempdir().unwrap();
    let md_path = tmp.path().join("planner.md");
    std::fs::write(&md_path, "CUSTOM PLANNER PROMPT MARKER").unwrap();

    let out = BinaryRun::new(&servers.memory_url, "Build the feature")
        .arg("--planner-md", md_path.to_str().unwrap())
        .run(&servers.llm_url)
        .await;

    assert!(
        out.status.success(),
        "stdout={}\nstderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();

    // Exact keys printed by Python `OrchestrationResult.as_dict()`.
    let expected_keys: BTreeSet<&str> = [
        "status",
        "run_id",
        "goal",
        "final",
        "artifacts",
        "steps",
        "orchestration_trace",
    ]
    .into_iter()
    .collect();
    let actual_keys: BTreeSet<&str> = val
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(actual_keys, expected_keys);
    assert_eq!(val["status"], "ok");

    assert_eq!(val["goal"], "Ship feature");
    assert_eq!(val["final"], "FINAL_SYNTHESIZED_ANSWER");
    assert!(val["run_id"].as_str().unwrap().len() >= 32);

    let steps = val["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    assert_eq!(steps[0]["task_id"], "t1");
    assert_eq!(steps[1]["task_id"], "t2");
    assert_eq!(steps[2]["task_id"], "t3");
    for s in steps {
        assert!(s.get("duration_s").and_then(Value::as_f64).is_some());
        assert!(s["artifact"]
            .get("citation")
            .and_then(Value::as_str)
            .is_some());
    }

    let artifacts = val["artifacts"].as_array().unwrap();
    assert_eq!(artifacts.len(), 3);
    assert_eq!(artifacts[0]["task_id"], "t1");
    assert_eq!(artifacts[0]["name"], "research_notes");
    assert_eq!(artifacts[0]["agent_id"], "researcher_1");
    assert_eq!(artifacts[0]["citation"], "wm/entry_3.md#L1");

    let trace = &val["orchestration_trace"];
    assert_eq!(trace["isolation_mode"], "shared");
    assert_eq!(trace["artifacts_enabled"], true);
    assert_eq!(trace["tracking_enabled"], true);
    assert_eq!(trace["tasks"], 3);
    assert!(trace["task_list_snapshots"].as_array().unwrap().len() >= 2);

    // LLM order: planner first, then t1 -> t2 -> t3 with upstream artifact content.
    let calls = servers.state.llm_calls.lock().unwrap();
    assert_eq!(calls.len(), 4);
    assert_eq!(
        calls[0].body["messages"][0]["content"],
        "CUSTOM PLANNER PROMPT MARKER"
    );
    assert_eq!(calls[0].body["messages"][1]["content"], "Build the feature");
    assert_eq!(calls[0].body["temperature"], 0.2);
    assert_eq!(calls[0].body["model"], "mock-model");
    assert!(calls[1].body["messages"].to_string().contains("Task: t1"));
    assert!(calls[2].body["messages"].to_string().contains("Task: t2"));
    assert!(calls[2].body["messages"]
        .to_string()
        .contains("OUTPUT_FROM_T1"));
    assert!(calls[2].body["messages"]
        .to_string()
        .contains("Upstream artifacts:"));
    assert!(calls[3].body["messages"].to_string().contains("Task: t3"));
    assert!(calls[3].body["messages"]
        .to_string()
        .contains("OUTPUT_FROM_T2"));
    assert_eq!(
        calls.iter().map(|c| c.seq).collect::<Vec<_>>(),
        vec![0, 1, 2, 3]
    );

    // Memory writes: snapshots in base workspace, artifacts with metadata and user_id.
    let writes = servers.state.memory_writes.lock().unwrap();
    let artifact_writes: Vec<_> = writes
        .iter()
        .filter(|(_, b)| b["metadata"]["kind"] == "task_artifact")
        .collect();
    let snapshot_writes: Vec<_> = writes
        .iter()
        .filter(|(_, b)| b["metadata"]["kind"] == "task_run_snapshot")
        .collect();
    assert_eq!(artifact_writes.len(), 3);
    assert!(snapshot_writes.len() >= 2);
    for (_, b) in &artifact_writes {
        assert_eq!(b["tenant_id"], "t_test");
        assert_eq!(b["workspace_id"], "ws_test");
        assert_eq!(b["tier"], "wm");
        assert_eq!(b["scope"], "orchestration");
        assert_eq!(b["target"], "wm");
        assert!(b["metadata"]["user_id"].as_str().is_some());
    }
    assert!(snapshot_writes
        .last()
        .unwrap()
        .1
        .to_string()
        .contains("- [x] t1"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_artifacts_suppresses_all_memory_writes() {
    let servers = start_mock_servers().await;
    let out = BinaryRun::new(&servers.memory_url, "Do it without persistence")
        .flag("--no-artifacts")
        .arg("--isolation", "per_role")
        .run(&servers.llm_url)
        .await;

    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["final"], "FINAL_SYNTHESIZED_ANSWER");
    assert_eq!(val["orchestration_trace"]["artifacts_enabled"], false);
    assert_eq!(val["orchestration_trace"]["isolation_mode"], "per_role");
    assert_eq!(val["orchestration_trace"]["tracking_enabled"], false);
    assert_eq!(
        val["orchestration_trace"]["task_list_snapshots"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    for a in val["artifacts"].as_array().unwrap() {
        assert!(a["entry_id"].is_null());
        assert!(a["path"].is_null());
        assert!(a["citation"].is_null());
        assert!(!a["content"].as_str().unwrap().is_empty());
    }
    assert!(
        servers.state.memory_writes.lock().unwrap().is_empty(),
        "expected zero memory writes with --no-artifacts"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_role_isolation_writes_to_role_workspaces() {
    let servers = start_mock_servers().await;
    let out = BinaryRun::new(&servers.memory_url, "Per role run")
        .arg("--isolation", "per_role")
        .run(&servers.llm_url)
        .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let writes = servers.state.memory_writes.lock().unwrap();
    let role_workspaces: BTreeSet<String> = writes
        .iter()
        .filter(|(_, b)| b["metadata"]["kind"] == "task_artifact")
        .map(|(_, b)| b["workspace_id"].as_str().unwrap().to_string())
        .collect();
    let expected: BTreeSet<String> = [
        "ws_test__role__researcher_1",
        "ws_test__role__implementer",
        "ws_test__role__synthesizer",
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    assert_eq!(role_workspaces, expected);
    assert!(writes
        .iter()
        .filter(|(_, b)| b["metadata"]["kind"] == "task_run_snapshot")
        .all(|(_, b)| b["workspace_id"] == "ws_test"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_dag_triggers_one_replan_and_parse_error_does_not() {
    // Case A: first DAG has a cycle -> validation error -> replan succeeds.
    let servers = start_mock_servers().await;
    let bad_cycle = json!({
        "version": "v1",
        "goal": "Cycle",
        "tasks": [
            {"id": "a", "role": "research", "agent_id": "researcher_1", "depends_on": ["b"], "instructions": "x"},
            {"id": "b", "role": "implement", "agent_id": "implementer", "depends_on": ["a"], "instructions": "y"}
        ],
        "final": {"task_id": "b"}
    })
    .to_string();
    servers
        .state
        .planner_responses
        .lock()
        .unwrap()
        .extend([bad_cycle, default_dag_text()]);

    let out = BinaryRun::new(&servers.memory_url, "Recover from cycle")
        .flag("--no-artifacts")
        .run(&servers.llm_url)
        .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let calls = servers.state.llm_calls.lock().unwrap();
        // 2 planner calls + 3 task calls
        assert_eq!(calls.len(), 5);
        let replan_user = calls[1].body["messages"][1]["content"].as_str().unwrap();
        assert!(replan_user.contains("Planner error:"));
        assert!(replan_user.contains("cycle"));
        assert!(replan_user.contains("Return a corrected TaskGraph JSON only."));
    }

    // Case B: planner emits non-JSON prose -> TaskGraphPlanError is NOT replanned.
    let servers2 = start_mock_servers().await;
    servers2
        .state
        .planner_responses
        .lock()
        .unwrap()
        .push("Sorry, I cannot produce JSON today.".to_string());
    let out2 = BinaryRun::new(&servers2.memory_url, "Invalid JSON")
        .run(&servers2.llm_url)
        .await;
    assert!(!out2.status.success());
    assert_eq!(servers2.state.llm_calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn missing_default_planner_md_falls_back_in_empty_cwd() {
    let servers = start_mock_servers().await;
    let tmp = tempfile::tempdir().unwrap();
    // cwd is empty: relative default `workflows/AUTO_TASK_GRAPH.md` is missing.
    let out = BinaryRun::new(&servers.memory_url, "Fallback instructions")
        .flag("--no-artifacts")
        .cwd(tmp.path())
        .run(&servers.llm_url)
        .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let first_sys = {
        let calls = servers.state.llm_calls.lock().unwrap();
        calls[0].body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(first_sys, amf_task_graph::DEFAULT_COORDINATOR_INSTRUCTIONS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unknown_agent_id_triggers_replan_and_non_object_json_fails() {
    let servers = start_mock_servers().await;
    let unknown_agent_dag = json!({
        "version": "v1",
        "goal": "Bad agent",
        "tasks": [
            {"id": "t1", "role": "research", "agent_id": "nonexistent_agent", "depends_on": [], "instructions": "x"}
        ],
        "final": {"task_id": "t1"}
    })
    .to_string();
    servers
        .state
        .planner_responses
        .lock()
        .unwrap()
        .extend([unknown_agent_dag, default_dag_text()]);

    let out = BinaryRun::new(&servers.memory_url, "Fix unknown agent")
        .flag("--no-artifacts")
        .run(&servers.llm_url)
        .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let calls = servers.state.llm_calls.lock().unwrap();
        let replan_user = calls[1].body["messages"][1]["content"].as_str().unwrap();
        assert!(replan_user.contains("unknown agent_id"));
        assert!(replan_user.contains("nonexistent_agent"));
    }

    // Valid JSON object with invalid graph fields -> validation error -> replans.
    let servers2 = start_mock_servers().await;
    servers2
        .state
        .planner_responses
        .lock()
        .unwrap()
        .push("{\"a\": 1} extra".to_string());
    let out_valid_obj = BinaryRun::new(&servers2.memory_url, "Empty object")
        .flag("--no-artifacts")
        .run(&servers2.llm_url)
        .await;
    assert!(out_valid_obj.status.success());
    assert_eq!(servers2.state.llm_calls.lock().unwrap().len(), 5);

    // Non-object JSON (`[1, 2, 3]`) -> TaskGraphPlanError -> NO replan.
    let servers3 = start_mock_servers().await;
    servers3
        .state
        .planner_responses
        .lock()
        .unwrap()
        .push("[1, 2, 3]".to_string());
    let out2 = BinaryRun::new(&servers3.memory_url, "Non object")
        .run(&servers3.llm_url)
        .await;
    assert!(!out2.status.success());
    assert_eq!(servers3.state.llm_calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_backend_maps_wm_semantic_graph_tiers_for_real_storage() {
    #[derive(Default)]
    struct CaptureState {
        bodies: std::sync::Mutex<Vec<Value>>,
    }
    async fn capture(State(s): State<Arc<CaptureState>>, Json(b): Json<Value>) -> Json<Value> {
        s.bodies.lock().unwrap().push(b);
        Json(
            json!({"status": "success", "data": {"entry_id": "e1", "path": "x.md", "line_start": 1}}),
        )
    }
    let cap_state = Arc::new(CaptureState::default());
    let app = Router::new()
        .route("/v1/memory/write", post(capture))
        .with_state(Arc::clone(&cap_state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mem_url = format!("http://{addr}");
    let backend = amf_task_graph::HttpMemoryBackend::new(&mem_url, "ws_tiers").unwrap();
    use amf_contract::{MemoryBackend, WriteRequest};

    for (tier, expected_target) in [("wm", "wm"), ("semantic", "daily"), ("graph", "graph")] {
        let _ = expected_target;
        let mut metadata = serde_json::Map::new();
        metadata.insert("kind".into(), json!("task_artifact"));
        metadata.insert("artifact_name".into(), json!("report"));
        let res = backend
            .write(WriteRequest {
                tenant_id: "t_tiers".into(),
                workspace_id: "ws_tiers".into(),
                tier: tier.into(),
                scope: "orchestration".into(),
                content: format!("{tier} body"),
                metadata,
                target: Some("wm".into()),
                conversation_id: None,
                task_id: Some("orchestr_t1".into()),
                user_id: Some("user_default".into()),
                key: None,
                value: None,
                subject: None,
                relation: None,
                obj: None,
                state: None,
                ttl_s: None,
                actor_user_id: Some("user_default".into()),
                actor_role: Some("user".into()),
            })
            .await
            .expect("write succeeds");
        assert_eq!(res["status"], "success");
    }

    let writes = cap_state.bodies.lock().unwrap();
    assert_eq!(writes.len(), 3);
    assert_eq!(writes[0]["target"], "wm");
    assert_eq!(writes[1]["target"], "daily");
    assert_eq!(writes[2]["target"], "graph");
    assert_eq!(writes[2]["subject"], "task_orchestr_t1");
    assert_eq!(writes[2]["relation"], "produces_artifact");
    assert_eq!(writes[2]["obj"], "report");
    assert_eq!(writes[2]["metadata"]["subject"], "task_orchestr_t1");
    assert_eq!(writes[2]["metadata"]["user_id"], "user_default");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dag_with_wm_semantic_and_graph_tiers_persists_to_real_local_backend() {
    use amf_contract::{MemoryBackend, SearchRequest};

    // Verify the tier/target mapping directly against `amf_memory_core::LocalFileBackend`
    // (the Rust storage engine behind `/v1/memory/write`) by running a real HTTP
    // write bridge that forwards parsed WriteRequests into LocalFileBackend.
    let tmp = tempfile::tempdir().unwrap();
    let cfg = amf_memory_core::LocalConfig {
        file_root: tmp.path().join("mem"),
        rebuild_enabled: false,
        neo4j_url: None,
    };
    let local = Arc::new(amf_memory_core::LocalFileBackend::new(cfg).unwrap());

    async fn bridge_write(
        State(local): State<Arc<amf_memory_core::LocalFileBackend>>,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let req: amf_contract::WriteRequest = serde_json::from_value(body).unwrap();
        match local.write(req).await {
            Ok(data) => (
                StatusCode::OK,
                Json(json!({"status": "success", "data": data})),
            ),
            Err(e) => (
                StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(json!({"detail": e.detail})),
            ),
        }
    }

    let app = Router::new()
        .route("/v1/memory/write", post(bridge_write))
        .with_state(Arc::clone(&local));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let mem_url = format!("http://{addr}");

    let servers = start_mock_servers().await;
    let dag = json!({
        "version": "v1",
        "goal": "Persist three tiers",
        "tasks": [
            {
                "id": "t1", "role": "research", "agent_id": "researcher_1", "depends_on": [],
                "instructions": "wm step",
                "artifact": {"name": "wm_art", "persist": true, "tier": "wm", "scope": "orchestration"}
            },
            {
                "id": "t2", "role": "implement", "agent_id": "implementer", "depends_on": ["t1"],
                "instructions": "semantic step", "inputs": {"artifacts_from": ["t1"]},
                "artifact": {"name": "sem_art", "persist": true, "tier": "semantic", "scope": "orchestration"}
            },
            {
                "id": "t3", "role": "synthesize", "agent_id": "synthesizer", "depends_on": ["t2"],
                "instructions": "graph step", "inputs": {"artifacts_from": ["t2"]},
                "artifact": {"name": "graph_art", "persist": true, "tier": "graph", "scope": "orchestration"}
            }
        ],
        "final": {"task_id": "t3"}
    })
    .to_string();
    servers.state.planner_responses.lock().unwrap().push(dag);

    let out = BinaryRun::new(&mem_url, "Run three tiers")
        .run(&servers.llm_url)
        .await;
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let val: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(val["artifacts"].as_array().unwrap().len(), 3);
    for a in val["artifacts"].as_array().unwrap() {
        assert!(
            a["entry_id"].as_str().is_some(),
            "artifact missing entry_id: {a}"
        );
        assert!(
            a["citation"].as_str().is_some(),
            "artifact missing citation: {a}"
        );
    }

    let md_files: Vec<_> = walk_md(&tmp.path().join("mem"));
    assert!(md_files.iter().any(|p| {
        std::fs::read_to_string(p)
            .unwrap_or_default()
            .contains("OUTPUT_FROM_T1")
    }));

    // Search semantic tier finds the persisted semantic artifact text.
    let found = local
        .search(SearchRequest {
            tenant_id: "t_test".into(),
            workspace_id: "ws_test".into(),
            query: "OUTPUT_FROM_T2".into(),
            top_k: 10,
            tiers: Some(vec!["semantic".into()]),
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some("user_default".into()),
            actor_role: Some("user".into()),
        })
        .await
        .unwrap();
    assert!(
        found.to_string().contains("OUTPUT_FROM_T2"),
        "search={found}"
    );
}

fn walk_md(root: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                out.extend(walk_md(&p));
            } else if p.extension().and_then(|s| s.to_str()) == Some("md") {
                out.push(p);
            }
        }
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn llm_env_resolution_supports_llm_aliases_and_validates_provider_and_style() {
    let servers = start_mock_servers().await;
    let tmp = tempfile::tempdir().unwrap();
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_amf-task-graph"))
        .env_clear()
        .env("LLM_PROVIDER", "openai-like")
        .env("LLM_BASE_URL", &servers.llm_url)
        .env("LLM_API_KEY", "alias-key")
        .env("LLM_MODEL", "alias-model")
        .env("LLM_API_STYLE", "chat")
        .current_dir(tmp.path())
        .arg("--message")
        .arg("alias env test")
        .arg("--memory-url")
        .arg(&servers.memory_url)
        .arg("--no-artifacts")
        .output()
        .await
        .unwrap();
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    {
        let calls = servers.state.llm_calls.lock().unwrap();
        assert_eq!(calls[0].body["model"], "alias-model");
    }

    // Invalid LLM_PROVIDER fails fast.
    let bad = tokio::process::Command::new(env!("CARGO_BIN_EXE_amf-task-graph"))
        .env_clear()
        .env("LLM_PROVIDER", "bogus-provider")
        .args(["--message", "hi"])
        .output()
        .await
        .unwrap();
    assert!(!bad.status.success());
    assert!(String::from_utf8_lossy(&bad.stderr).contains("Unsupported LLM provider"));

    // Invalid OPENAI_API_STYLE fails fast with helpful message.
    let bad_style = tokio::process::Command::new(env!("CARGO_BIN_EXE_amf-task-graph"))
        .env_clear()
        .env("OPENAI_API_KEY", "k")
        .env("OPENAI_API_STYLE", "bogus-style")
        .args(["--message", "hi"])
        .output()
        .await
        .unwrap();
    assert!(!bad_style.status.success());
    assert!(String::from_utf8_lossy(&bad_style.stderr).contains("Unsupported LLM API style"));

    // Missing credentials fails fast.
    let no_creds = tokio::process::Command::new(env!("CARGO_BIN_EXE_amf-task-graph"))
        .env_clear()
        .args(["--message", "hi"])
        .output()
        .await
        .unwrap();
    assert!(!no_creds.status.success());
    assert!(String::from_utf8_lossy(&no_creds.stderr).contains("No LLM provider configured"));
}

/// Port of `tests/unit/test_scripts_run_task_graph.py`:
/// `planner-md` read from file, `--no-artifacts`, output JSON contains `"status"`, exit code 0.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn run_task_graph_main_mock_llm_planner_md_and_no_artifacts() {
    let servers = start_mock_servers().await;
    let tmp = tempfile::tempdir().unwrap();
    let planner_md = tmp.path().join("planner.md");
    std::fs::write(&planner_md, "hello").unwrap();

    let out = BinaryRun::new(&servers.memory_url, "hi")
        .arg("--planner-md", planner_md.to_str().unwrap())
        .flag("--no-artifacts")
        .run(&servers.llm_url)
        .await;
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("status"), "stdout={stdout}");
    let val: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(val["status"], "ok");
    {
        let calls = servers.state.llm_calls.lock().unwrap();
        assert_eq!(calls[0].body["messages"][0]["content"], "hello");
    }
    assert!(servers.state.memory_writes.lock().unwrap().is_empty());
}

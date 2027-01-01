//! Parity implementation of `scripts/run_task_graph.py` at AMF `9496a68`.
//!
//! Reuses `amf_agent::task_graph` (`TaskGraph`, `validate_task_graph`,
//! `TaskGraphOrchestrator`, `run_subagents_many`, `TurnFn`) and
//! `amf_agent::OpenAICompatLlmClient`, and provides the HTTP `MemoryBackend`
//! adapter that talks to a Memory Service or Gateway `/v1/memory/write` endpoint.

use amf_agent::execution::extract_text_response;
use amf_agent::runtime::LlmClient;
use amf_agent::task_graph::{validate_task_graph, TaskGraph, TaskGraphOrchestrator, TurnFn};
use amf_agent::OpenAICompatLlmClient;
use amf_contract::{
    BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, RetrieveData,
    RetrieveRequest, SearchRequest, WriteRequest,
};
use async_trait::async_trait;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const DEFAULT_MEMORY_URL: &str = "http://127.0.0.1:8001";
pub const DEFAULT_TENANT_ID: &str = "t_default";
pub const DEFAULT_WORKSPACE_ID: &str = "ws_default";
pub const DEFAULT_ISOLATION: &str = "shared";
pub const DEFAULT_PLANNER_MD: &str = "workflows/AUTO_TASK_GRAPH.md";
pub const DEFAULT_USER_ID: &str = "user_default";
pub const DEFAULT_CONVERSATION_ID: &str = "conv_task_graph";

/// Team agent ids from `scripts/run_task_graph.py` `agent_factories`.
pub const TEAM_AGENT_IDS: [&str; 7] = [
    "planner",
    "researcher_1",
    "researcher_2",
    "implementer",
    "reviewer",
    "tester",
    "synthesizer",
];

/// Python `CodeAssistantAgent.system_prompt()` (`templates/code_assistant.py`).
pub const CODE_ASSISTANT_SYSTEM_PROMPT: &str =
    "You are a helpful code assistant. Be concise, propose safe changes, and ask clarifying questions when needed.";

/// Used when the default `--planner-md` file is absent from the working directory.
/// Equals `workflows/AUTO_TASK_GRAPH.md` at `9496a68`.
pub const DEFAULT_COORDINATOR_INSTRUCTIONS: &str =
    include_str!("../../../workflows/AUTO_TASK_GRAPH.md");

/// Arguments for the `amf-task-graph` CLI.
#[derive(Debug, Clone)]
pub struct CliArgs {
    pub message: String,
    pub memory_url: String,
    pub tenant_id: String,
    pub workspace_id: String,
    pub isolation: String,
    pub no_artifacts: bool,
    pub planner_md: PathBuf,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            message: String::new(),
            memory_url: DEFAULT_MEMORY_URL.to_string(),
            tenant_id: DEFAULT_TENANT_ID.to_string(),
            workspace_id: DEFAULT_WORKSPACE_ID.to_string(),
            isolation: DEFAULT_ISOLATION.to_string(),
            no_artifacts: false,
            planner_md: PathBuf::from(DEFAULT_PLANNER_MD),
        }
    }
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn first_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|n| non_empty_env(n))
}

/// Resolve an OpenAI-compatible LLM client from `LLM_PROVIDER`,
/// `OPENAI_BASE_URL` / `OPENAI_API_KEY` / `OPENAI_MODEL` (or `LLM_*` aliases and
/// `AZURE_OPENAI_*` fallbacks), matching `resolve_llm_provider` semantics.
pub fn llm_client_from_env() -> anyhow::Result<(Arc<dyn LlmClient>, String)> {
    let provider = non_empty_env("LLM_PROVIDER").map(|s| s.to_ascii_lowercase());
    let azure_endpoint = first_env(&["AZURE_OPENAI_ENDPOINT"]);
    let azure_key = first_env(&["AZURE_OPENAI_API_KEY"]);
    let openai_base = first_env(&["OPENAI_BASE_URL", "LLM_BASE_URL"]);
    let openai_key = first_env(&["OPENAI_API_KEY", "LLM_API_KEY"]);

    let (base_url, api_key, is_azure_explicit, style_vars) = match provider.as_deref() {
        Some("azure" | "azure-openai" | "azure_openai") => {
            let b = azure_endpoint.ok_or_else(|| {
                anyhow::anyhow!(
                    "LLM provider 'azure' selected but AZURE_OPENAI_ENDPOINT is not set"
                )
            })?;
            let k = azure_key.ok_or_else(|| {
                anyhow::anyhow!("LLM provider 'azure' selected but AZURE_OPENAI_API_KEY is not set")
            })?;
            (
                b,
                k,
                true,
                [
                    "AZURE_OPENAI_API_STYLE",
                    "OPENAI_API_STYLE",
                    "LLM_API_STYLE",
                ],
            )
        }
        Some("openai" | "openai-like" | "openai_like") => {
            let k = openai_key.ok_or_else(|| {
                anyhow::anyhow!("LLM provider 'openai-like' selected but OPENAI_API_KEY is not set")
            })?;
            let b = openai_base.unwrap_or_else(|| "https://api.openai.com/v1".to_string());
            (b, k, false, ["OPENAI_API_STYLE", "LLM_API_STYLE", ""])
        }
        Some(other) => {
            anyhow::bail!("Unsupported LLM provider '{other}'. Supported: azure, openai-like")
        }
        None => {
            if let (Some(b), Some(k)) = (azure_endpoint, azure_key.clone()) {
                // Python `resolve_llm_provider` prefers Azure when both
                // AZURE_OPENAI_ENDPOINT and AZURE_OPENAI_API_KEY are set.
                (
                    b,
                    k,
                    true,
                    [
                        "AZURE_OPENAI_API_STYLE",
                        "OPENAI_API_STYLE",
                        "LLM_API_STYLE",
                    ],
                )
            } else {
                let k = openai_key.or(azure_key).ok_or_else(|| {
                    anyhow::anyhow!(
                        "No LLM provider configured. Set OPENAI_API_KEY (and optionally OPENAI_BASE_URL/OPENAI_MODEL) or AZURE_OPENAI_* env vars."
                    )
                })?;
                let b = openai_base
                    .or_else(|| first_env(&["AZURE_OPENAI_ENDPOINT"]))
                    .unwrap_or_else(|| "https://api.openai.com/v1".to_string());
                let azure = b.contains("openai.azure.com");
                (b, k, azure, ["OPENAI_API_STYLE", "LLM_API_STYLE", ""])
            }
        }
    };

    let model = first_env(&[
        "OPENAI_MODEL",
        "LLM_MODEL",
        "AZURE_OPENAI_DEPLOYMENT",
        "AZURE_OPENAI_MODEL",
    ])
    .unwrap_or_else(|| "gpt-4o-mini".to_string());
    let raw_style = style_vars
        .iter()
        .filter(|s| !s.is_empty())
        .find_map(|n| non_empty_env(n))
        .unwrap_or_else(|| "auto".to_string());
    let normalized_style = match raw_style
        .trim()
        .to_ascii_lowercase()
        .replace('_', "-")
        .as_str()
    {
        "auto" => "auto",
        "chat" | "chat-completions" | "chat-completion" | "completions" => "chat",
        "responses" | "response" | "response-api" | "responses-api" => "responses",
        _ => {
            anyhow::bail!("Unsupported LLM API style '{raw_style}'. Use auto, responses, or chat.")
        }
    };
    let api_version = if is_azure_explicit {
        first_env(&["AZURE_OPENAI_API_VERSION"]).or_else(|| non_empty_env("OPENAI_API_VERSION"))
    } else {
        non_empty_env("OPENAI_API_VERSION")
    };

    let mut client = OpenAICompatLlmClient {
        base_url: base_url.trim_end_matches('/').to_string(),
        api_key,
        model: model.clone(),
        api_style: normalized_style.to_string(),
        api_version,
        client: reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()?,
    };
    // OpenAICompatLlmClient::is_azure() consults LLM_PROVIDER == "azure".
    if is_azure_explicit {
        client.api_version = Some(client.api_version.unwrap_or_else(|| "2024-02-01".into()));
    }
    Ok((Arc::new(client), model))
}

/// HTTP-backed `MemoryBackend` posting to `<memory_url>/v1/memory/write`.
///
/// Mirrors Python `MemoryClient.memory_write` (`x-agent-memory-service-key` and
/// `x-workspace-id` headers, `target: "wm"`, and `status == "success"` check) so
/// it interoperates with both Python and Rust memory services / gateways.
pub struct HttpMemoryBackend {
    base_url: String,
    api_key: Option<String>,
    access_token: Option<String>,
    default_workspace_id: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for HttpMemoryBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpMemoryBackend")
            .field("base_url", &self.base_url)
            .field("default_workspace_id", &self.default_workspace_id)
            .finish_non_exhaustive()
    }
}

impl HttpMemoryBackend {
    pub fn new(base_url: &str, workspace_id: &str) -> anyhow::Result<Self> {
        let base_url = base_url.trim().trim_end_matches('/').to_string();
        if base_url.is_empty() {
            anyhow::bail!("memory_url must be non-empty");
        }
        Ok(Self {
            base_url,
            api_key: first_env(&["MEMORY_SERVICE_API_KEY", "AGENT_MEMORY_SERVICE_API_KEY"]),
            access_token: non_empty_env("AGENT_MEMORY_GATEWAY_ACCESS_TOKEN"),
            default_workspace_id: workspace_id.to_string(),
            http: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(15))
                .build()?,
        })
    }

    fn workspace_header<'a>(&'a self, body_ws: &'a str) -> &'a str {
        if body_ws.is_empty() {
            &self.default_workspace_id
        } else {
            body_ws
        }
    }

    async fn post_memory(
        &self,
        endpoint: &str,
        body: &Value,
        ws: &str,
    ) -> Result<Value, BackendError> {
        let url = format!("{}/{}", self.base_url, endpoint);
        let mut req = self.http.post(&url).json(body);
        if let Some(key) = &self.api_key {
            req = req.header("x-agent-memory-service-key", key.as_str());
        }
        if let Some(token) = &self.access_token {
            req = req.bearer_auth(token);
        }
        let header_ws = self.workspace_header(ws);
        if !header_ws.is_empty() {
            req = req.header("x-workspace-id", header_ws);
        }
        let resp = req.send().await.map_err(|e| {
            BackendError::unavailable(format!("memory service request failed: {e}"))
        })?;
        let status = resp.status();
        let text = resp.text().await.map_err(|e| {
            BackendError::internal(format!("failed reading memory service response: {e}"))
        })?;
        let val: Value = serde_json::from_str(&text)
            .unwrap_or_else(|_| json!({"status": "error", "message": text}));
        if !status.is_success() {
            let detail = val
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    val.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or(&text)
                        .to_string()
                });
            return Err(BackendError::new(status.as_u16(), detail));
        }
        if endpoint == "v1/memory/write"
            && val.get("status").and_then(Value::as_str) != Some("success")
        {
            let msg = val
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(BackendError::internal(format!(
                "memory_write failed: {msg}"
            )));
        }
        Ok(val)
    }
}

#[async_trait]
impl MemoryBackend for HttpMemoryBackend {
    fn name(&self) -> &str {
        "http_memory_service"
    }

    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        let mut body = serde_json::to_value(&req)
            .map_err(|e| BackendError::internal(format!("serialize WriteRequest: {e}")))?;
        if let Some(obj) = body.as_object_mut() {
            // Python `orchestrator.py` passes `target="wm"` unconditionally,
            // which Python/Rust memory services reject for non-`wm` tiers.
            // Map each tier to its canonical storage target so `semantic` and
            // `graph` artifact tiers persist successfully as required.
            let tier = req.tier.trim().to_ascii_lowercase();
            let canonical_target = match tier.as_str() {
                "stm" => "stm",
                "wm" => "wm",
                "preferences" => "preferences",
                "semantic" => "daily",
                "graph" => "graph",
                other => other,
            };
            obj.insert("target".into(), Value::String(canonical_target.to_string()));
            if tier == "graph" {
                // Both Python and Rust file-first backends require
                // subject/relation/obj for graph-tier writes. Derive them from
                // the task artifact metadata when not explicitly provided.
                let task_id = req.task_id.as_deref().unwrap_or("task");
                let artifact_name = req
                    .metadata
                    .get("artifact_name")
                    .and_then(Value::as_str)
                    .unwrap_or("artifact")
                    .to_string();
                let fallback_subject = format!("task_{}", sanitize_id_segment(task_id));
                let subject = req
                    .metadata
                    .get("subject")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&fallback_subject)
                    .to_string();
                let relation = req
                    .metadata
                    .get("relation")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("produces_artifact")
                    .to_string();
                let obj_val = req
                    .metadata
                    .get("obj")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
                    .unwrap_or(artifact_name);
                obj.insert("subject".into(), Value::String(subject.clone()));
                obj.insert("relation".into(), Value::String(relation.clone()));
                obj.insert("obj".into(), Value::String(obj_val.clone()));
                if let Some(meta) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
                    meta.entry("subject")
                        .or_insert_with(|| Value::String(subject));
                    meta.entry("relation")
                        .or_insert_with(|| Value::String(relation));
                    meta.entry("obj").or_insert_with(|| Value::String(obj_val));
                }
            }
            // Supply user_id and metadata.user_id matching actor_user_id so
            // private `wm` tier writes resolve an owner on both Python
            // `FileFirstWriteRequest` (which only forwards metadata.user_id)
            // and Rust `WriteRequest` / gateway `scope_service_body`.
            let actor = obj
                .get("actor_user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if !actor.is_empty() {
                if obj
                    .get("user_id")
                    .and_then(Value::as_str)
                    .map(|u| u.trim().is_empty())
                    .unwrap_or(true)
                {
                    obj.insert("user_id".into(), Value::String(actor.clone()));
                }
                if let Some(meta) = obj.get_mut("metadata").and_then(Value::as_object_mut) {
                    meta.entry("user_id".to_string())
                        .or_insert_with(|| Value::String(actor));
                }
            }
        }
        let ws = req.workspace_id.clone();
        self.post_memory("v1/memory/write", &body, &ws).await
    }

    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        let ws = req.workspace_id.clone();
        let body = serde_json::to_value(&req)
            .map_err(|e| BackendError::internal(format!("serialize SearchRequest: {e}")))?;
        self.post_memory("v1/memory/search", &body, &ws).await
    }

    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        let ws = req.workspace_id.clone();
        let body = serde_json::to_value(&req)
            .map_err(|e| BackendError::internal(format!("serialize ReadRequest: {e}")))?;
        self.post_memory("v1/memory/read", &body, &ws).await
    }

    async fn get(&self, req: GetRequest) -> Result<Value, BackendError> {
        let ws = req.workspace_id.clone();
        let body = serde_json::to_value(&req)
            .map_err(|e| BackendError::internal(format!("serialize GetRequest: {e}")))?;
        self.post_memory("v1/memory/get", &body, &ws).await
    }

    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError> {
        let ws = req.workspace_id.clone();
        let body = serde_json::to_value(&req)
            .map_err(|e| BackendError::internal(format!("serialize DeleteRequest: {e}")))?;
        self.post_memory("v1/memory/delete", &body, &ws).await
    }

    async fn stats(&self, tenant_id: &str, workspace_id: &str) -> Result<Value, BackendError> {
        let body = json!({"tenant_id": tenant_id, "workspace_id": workspace_id});
        self.post_memory("v1/memory/stats", &body, workspace_id)
            .await
    }

    async fn rebuild_index(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Result<Value, BackendError> {
        let body = json!({"tenant_id": tenant_id, "workspace_id": workspace_id});
        self.post_memory("v1/memory/rebuild_index", &body, workspace_id)
            .await
    }

    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        let ws = req.workspace_id.clone();
        let body = serde_json::to_value(&req)
            .map_err(|e| BackendError::internal(format!("serialize RetrieveRequest: {e}")))?;
        let val = self.post_memory("v1/memory/retrieve", &body, &ws).await?;
        serde_json::from_value(val.get("data").cloned().unwrap_or(val))
            .map_err(|e| BackendError::internal(format!("parse retrieve response: {e}")))
    }

    async fn status(&self) -> Value {
        json!({"backend": self.name(), "memory_url": self.base_url})
    }
}

fn sanitize_id_segment(raw: &str) -> String {
    let s: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = s.trim_matches('_');
    let safe = if trimmed.is_empty() { "task" } else { trimmed };
    safe.chars().take(80).collect()
}

/// Python `_extract_json_object` from `agent_memory_framework/orchestrator.py`.
pub fn extract_json_object(text: &str) -> String {
    let trimmed = text.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return trimmed.to_string();
    }
    let fence_re = Regex::new(r"(?s)```(?:json)?\s*(\{.*?\})\s*```").expect("valid regex");
    if let Some(caps) = fence_re.captures(trimmed) {
        if let Some(m) = caps.get(1) {
            return m.as_str().trim().to_string();
        }
    }
    if let (Some(start), Some(end)) = (trimmed.find('{'), trimmed.rfind('}')) {
        if end > start {
            return trimmed[start..=end].trim().to_string();
        }
    }
    trimmed.to_string()
}

/// Build a single `CodeAssistantAgent` `TurnFn` matching Python's
/// `Agent._run_turn_impl` + `ContextAssembler` + `CodeAssistantAgent` prompt.
///
/// Each role agent keeps its own conversation history (so repeated turns on the
/// same role agent accumulate context just like `CodeAssistantAgent` in Python)
/// and calls `LlmClient::complete` with temperature 0.2 and no tools (the Python
/// template registers none).
pub fn build_code_assistant_turn(
    llm: Arc<dyn LlmClient>,
    model: String,
    conversation_id: String,
) -> TurnFn {
    let history = Arc::new(Mutex::new(Vec::<Value>::new()));
    Arc::new(
        move |agent_id: String, prompt: String, _trace_id: Option<String>| {
            let llm = Arc::clone(&llm);
            let model = model.clone();
            let conv_id = conversation_id.clone();
            let history = Arc::clone(&history);
            Box::pin(async move {
                let mut msgs = vec![json!({
                    "role": "system",
                    "content": CODE_ASSISTANT_SYSTEM_PROMPT,
                })];
                {
                    let h = history.lock().expect("history lock");
                    msgs.extend(h.iter().cloned());
                }
                msgs.push(json!({"role": "user", "content": prompt}));
                let raw = llm.complete(&model, msgs, &[], 0.2).await?;
                let text = extract_text_response(&raw);
                let mut h = history.lock().expect("history lock");
                h.push(json!({"role": "user", "content": prompt}));
                h.push(json!({"role": "assistant", "content": text}));
                // Python `MemoryConfig.MAX_CONVERSATION_HISTORY` pruning keeps
                // recent pairs bounded; keep 100 messages (50 pairs) max.
                if h.len() > 100 {
                    let excess = h.len() - 100;
                    h.drain(..excess);
                }
                let _ = (agent_id, conv_id);
                Ok(text)
            })
                as std::pin::Pin<
                    Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send>,
                >
        },
    )
}

/// Build the 7-role team (`build_team_runtime` + `agent_factories` in the script).
pub fn build_team_agents(
    llm: Arc<dyn LlmClient>,
    model: String,
    conversation_id: &str,
) -> HashMap<String, TurnFn> {
    TEAM_AGENT_IDS
        .iter()
        .map(|id| {
            (
                (*id).to_string(),
                build_code_assistant_turn(
                    Arc::clone(&llm),
                    model.clone(),
                    conversation_id.to_string(),
                ),
            )
        })
        .collect()
}

/// Python `TaskGraphValidator` error formatting (matches messages emitted by
/// `amf_agent::task_graph::validate_task_graph` plus allowed-role list details).
pub fn validate_python_graph(graph: &TaskGraph) -> Result<(), String> {
    match validate_task_graph(graph, None, 12, 6) {
        Ok(()) => Ok(()),
        Err(errs) => {
            let allowed = [
                "coordinator",
                "implement",
                "planner",
                "research",
                "review",
                "synthesize",
                "test",
            ];
            let allowed_fmt = format!(
                "[{}]",
                allowed
                    .iter()
                    .map(|s| format!("'{s}'"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            let mapped: Vec<String> = errs
                .into_iter()
                .map(|e| {
                    if let Some((prefix, role_part)) = e.split_once(": unsupported role ") {
                        let clean_role = role_part.trim_matches('"');
                        format!(
                            "{prefix}: unsupported role '{clean_role}' (allowed: {allowed_fmt})"
                        )
                    } else {
                        e
                    }
                })
                .collect();
            Err(mapped.join("; "))
        }
    }
}

/// Planner (`LLMTaskGraphPlanner`) and `TaskGraphOrchestrator.run` loop with
/// Python's `max_replans = 1` behavior:
/// - Planning/JSON parse failures (`TaskGraphPlanError`) are NOT retried in
///   Python (`except (TaskGraphValidationError, TaskGraphExecutionError)` only).
/// - Validation errors and execution errors (`TaskGraphExecutionError`) trigger
///   one `replan` call with the planner error appended to the prompt.
pub async fn plan_and_run(
    args: &CliArgs,
    system_instructions: &str,
    llm: Arc<dyn LlmClient>,
    model: String,
    backend: Arc<dyn MemoryBackend>,
) -> anyhow::Result<Value> {
    if args.isolation != "shared" && args.isolation != "per_role" {
        anyhow::bail!(
            "invalid --isolation {:?}: expected shared or per_role",
            args.isolation
        );
    }
    let agents = build_team_agents(Arc::clone(&llm), model.clone(), DEFAULT_CONVERSATION_ID);
    let actor_user_id = non_empty_env("AGENT_MEMORY_USER_ID")
        .or_else(|| non_empty_env("USER_ID"))
        .unwrap_or_else(|| DEFAULT_USER_ID.to_string());
    let tracking_enabled = !args.no_artifacts;
    let orchestrator = TaskGraphOrchestrator {
        backend,
        tenant_id: args.tenant_id.clone(),
        workspace_id: args.workspace_id.clone(),
        actor_user_id,
        // Match `actor_role="user"` + matching `user_id`/`actor_user_id` so
        // writes succeed on Python memory service, Rust local store, and Rust
        // gateway service-key scope sanitization alike (which forbids
        // client-supplied privileged `actor_role` values like `"service"`).
        actor_role: "user".to_string(),
        agents,
        artifacts_enabled: !args.no_artifacts,
        tracking_enabled,
        isolation_mode: args.isolation.clone(),
    };
    let planner = PlannerClient {
        llm,
        model,
        system_instructions: system_instructions.to_string(),
    };

    let max_replans = 1usize;
    let mut last_error: Option<String> = None;
    for attempt in 0..=max_replans {
        let graph = if attempt > 0 {
            let err = last_error.clone().unwrap_or_default();
            planner
                .replan(&args.message, &err)
                .await
                .map_err(|e| anyhow::anyhow!("Failed to plan a valid TaskGraph: {e}"))?
        } else {
            planner.plan(&args.message).await?
        };

        if let Err(msg) = validate_python_graph(&graph) {
            last_error = Some(msg);
            if attempt >= max_replans {
                anyhow::bail!("{}", last_error.unwrap());
            }
            continue;
        }

        match orchestrator.execute(&graph, &args.message, None).await {
            Ok(value) => return Ok(value),
            Err(err) => {
                // Classify only orchestrator validation/execution failures as
                // `TaskGraphExecutionError` (replan-eligible); LLM network/auth
                // failures propagate like Python's `LLMClientError`.
                let msg = err.to_string();
                if is_execution_error(&msg) {
                    last_error = Some(msg);
                    if attempt >= max_replans {
                        return Err(err);
                    }
                    continue;
                }
                return Err(err);
            }
        }
    }

    Err(anyhow::anyhow!("Failed to plan a valid TaskGraph"))
}

fn is_execution_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.starts_with("unknown agent_id=")
        || m.starts_with("deadlock:")
        || m.contains("missing runtime")
        || m.contains("memory_write is required")
        || m.contains("memory client must be scoped")
}

struct PlannerClient {
    llm: Arc<dyn LlmClient>,
    model: String,
    system_instructions: String,
}

impl PlannerClient {
    async fn plan(&self, user_query: &str) -> anyhow::Result<TaskGraph> {
        let messages = vec![
            json!({"role": "system", "content": self.system_instructions}),
            json!({"role": "user", "content": user_query}),
        ];
        let raw = self.llm.complete(&self.model, messages, &[], 0.2).await?;
        let text = extract_text_response(&raw);
        let json_text = extract_json_object(text.trim());
        TaskGraph::from_json(&json_text)
            .map_err(|e| anyhow::anyhow!("Failed to parse TaskGraph JSON: {e}"))
    }

    async fn replan(&self, user_query: &str, error: &str) -> anyhow::Result<TaskGraph> {
        let prompt = format!(
            "{user_query}\n\nPlanner error:\n{error}\n\nReturn a corrected TaskGraph JSON only."
        );
        self.plan(&prompt).await
    }
}

/// Read coordinator instructions from `--planner-md`.
///
/// Matches Python `Path(args.planner_md).read_text(encoding="utf-8")` when the
/// file exists. When the default `workflows/AUTO_TASK_GRAPH.md` is missing (for
/// example running an installed binary outside the repo root), falls back to
/// the embedded coordinator instructions instead of crashing.
pub fn load_planner_instructions(path: &Path) -> anyhow::Result<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if path == Path::new(DEFAULT_PLANNER_MD) {
                Ok(DEFAULT_COORDINATOR_INSTRUCTIONS.to_string())
            } else {
                Err(anyhow::anyhow!(
                    "Failed to read planner instructions {}: {err}",
                    path.display()
                ))
            }
        }
        Err(err) => Err(anyhow::anyhow!(
            "Failed to read planner instructions {}: {err}",
            path.display()
        )),
    }
}

/// Run the full CLI flow and return the JSON string to print to stdout.
pub async fn run_cli(args: &CliArgs) -> anyhow::Result<String> {
    let instructions = load_planner_instructions(&args.planner_md)?;
    let (llm, model) = llm_client_from_env()?;
    let backend = Arc::new(HttpMemoryBackend::new(
        &args.memory_url,
        &args.workspace_id,
    )?);
    let result = plan_and_run(args, &instructions, llm, model, backend).await?;
    serde_json::to_string_pretty(&result).map_err(Into::into)
}

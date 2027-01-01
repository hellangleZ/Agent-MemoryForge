//! TaskGraph validation (`task_graph.py`), orchestrator (`orchestrator.py`),
//! `SubAgentRunner` (`subagents.py`), and `MultiAgentRuntime` (`multi_agent.py`).

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskArtifactSpec {
    pub name: String,
    pub persist: bool,
    pub tier: String,
    pub scope: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct TaskLimits {
    pub max_tool_turns: Option<i64>,
    pub timeout_s: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskNode {
    pub id: String,
    pub role: String,
    pub agent_id: String,
    pub depends_on: Vec<String>,
    pub instructions: String,
    pub artifacts_from: Vec<String>,
    pub parallel_group: Option<String>,
    pub artifact: Option<TaskArtifactSpec>,
    pub limits: TaskLimits,
}

impl TaskNode {
    pub fn from_value(v: &Value) -> Self {
        let obj = v.as_object().cloned().unwrap_or_default();
        let get_s = |k: &str| {
            obj.get(k)
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string()
        };
        let str_vec = |k: &str| {
            obj.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| crate::util::py_str(Some(x)))
                        .filter(|s| !s.trim().is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        let artifact = obj
            .get("artifact")
            .and_then(Value::as_object)
            .map(TaskArtifactSpecHelper::build);
        let limits_obj = obj
            .get("limits")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let artifacts_from = obj
            .get("inputs")
            .and_then(Value::as_object)
            .and_then(|i| i.get("artifacts_from"))
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| crate::util::py_str(Some(x)))
                    .filter(|s| !s.trim().is_empty())
                    .collect()
            })
            .unwrap_or_else(|| str_vec("artifacts_from"));
        Self {
            id: get_s("id"),
            role: get_s("role"),
            agent_id: get_s("agent_id"),
            depends_on: obj
                .get("depends_on")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| crate::util::py_str(Some(x)))
                        .filter(|s| !s.trim().is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            instructions: get_s("instructions"),
            artifacts_from,
            parallel_group: obj
                .get("parallel_group")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            artifact,
            limits: TaskLimits {
                max_tool_turns: limits_obj.get("max_tool_turns").and_then(Value::as_i64),
                timeout_s: limits_obj.get("timeout_s").and_then(Value::as_i64),
            },
        }
    }
}

struct TaskArtifactSpecHelper;
impl TaskArtifactSpecHelper {
    fn build(a: &Map<String, Value>) -> TaskArtifactSpec {
        TaskArtifactSpec {
            name: a
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("artifact")
                .to_string(),
            persist: a.get("persist").and_then(Value::as_bool).unwrap_or(true),
            // `tier` is kept only for backward-compatible JSON deserialization;
            // it does not route storage. Task artifacts are persisted as local
            // task-run state files (never into memory tiers).
            tier: a
                .get("tier")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("task_state")
                .to_string(),
            scope: a
                .get("scope")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("orchestration")
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TaskGraph {
    pub version: String,
    pub goal: String,
    pub constraints: Vec<String>,
    pub tasks: Vec<TaskNode>,
    pub final_task_id: String,
    pub merge_tasks: Vec<String>,
    pub format: String,
}

impl TaskGraph {
    pub fn from_json(text: &str) -> anyhow::Result<Self> {
        let v: Value = serde_json::from_str(text)?;
        Self::from_value(&v)
    }

    pub fn from_value(v: &Value) -> anyhow::Result<Self> {
        let obj = v
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("TaskGraph JSON must be an object"))?;
        let constraints = obj
            .get("constraints")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|x| crate::util::py_str(Some(x)))
                    .filter(|s| !s.trim().is_empty())
                    .collect()
            })
            .unwrap_or_default();
        let tasks = obj
            .get("tasks")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter(|x| x.is_object())
                    .map(TaskNode::from_value)
                    .collect()
            })
            .unwrap_or_default();
        let final_obj = obj
            .get("final")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        Ok(Self {
            version: obj
                .get("version")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            goal: obj
                .get("goal")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            constraints,
            tasks,
            final_task_id: final_obj
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            merge_tasks: final_obj
                .get("merge_tasks")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .map(|x| crate::util::py_str(Some(x)))
                        .filter(|s| !s.trim().is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            format: final_obj
                .get("format")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("report")
                .to_string(),
        })
    }
}

pub fn default_allowed_roles() -> Vec<String> {
    [
        "coordinator",
        "planner",
        "research",
        "implement",
        "review",
        "test",
        "synthesize",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

pub fn validate_task_graph(
    graph: &TaskGraph,
    allowed_roles: Option<&[String]>,
    max_tasks: usize,
    max_parallel: usize,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    if graph.version != "v1" {
        errors.push("version must be 'v1'".into());
    }
    if graph.goal.is_empty() {
        errors.push("goal is required".into());
    }
    if graph.tasks.is_empty() {
        errors.push("tasks must be non-empty".into());
    }
    if max_tasks > 0 && graph.tasks.len() > max_tasks {
        errors.push(format!(
            "too many tasks: {} > {}",
            graph.tasks.len(),
            max_tasks
        ));
    }
    let ids: Vec<&str> = graph
        .tasks
        .iter()
        .map(|t| t.id.as_str())
        .filter(|s| !s.is_empty())
        .collect();
    let unique: HashSet<&str> = ids.iter().copied().collect();
    if ids.len() != unique.len() {
        errors.push("task ids must be unique and non-empty".into());
    }
    let task_map: HashMap<&str, &TaskNode> =
        graph.tasks.iter().map(|t| (t.id.as_str(), t)).collect();
    let default_roles = default_allowed_roles();
    let allowed_set: HashSet<&str> = match allowed_roles {
        Some(r) if !r.is_empty() => r.iter().map(|s| s.as_str()).collect(),
        _ => default_roles_strings(&default_roles),
    };
    for t in &graph.tasks {
        if t.id.is_empty() {
            errors.push("task.id is required".into());
            continue;
        }
        if t.role.is_empty() {
            errors.push(format!("task {}: role is required", t.id));
        } else if !allowed_set.contains(t.role.as_str()) {
            errors.push(format!("task {}: unsupported role {:?}", t.id, t.role));
        }
        if t.agent_id.is_empty() {
            errors.push(format!("task {}: agent_id is required", t.id));
        }
        if t.instructions.is_empty() {
            errors.push(format!("task {}: instructions is required", t.id));
        }
        for dep in &t.depends_on {
            if !task_map.contains_key(dep.as_str()) {
                errors.push(format!("task {}: unknown depends_on {:?}", t.id, dep));
            }
        }
    }
    if !graph.final_task_id.is_empty() && !task_map.contains_key(graph.final_task_id.as_str()) {
        errors.push(format!(
            "final.task_id not found: {:?}",
            graph.final_task_id
        ));
    }
    for tid in &graph.merge_tasks {
        if !task_map.contains_key(tid.as_str()) {
            errors.push(format!(
                "final.merge_tasks contains unknown task id: {:?}",
                tid
            ));
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    if has_cycle(&task_map) {
        return Err(vec!["task graph contains a cycle".into()]);
    }
    if max_parallel > 0 {
        let mut groups: HashMap<&str, usize> = HashMap::new();
        for t in &graph.tasks {
            if let Some(g) = t.parallel_group.as_deref() {
                *groups.entry(g).or_insert(0) += 1;
            }
        }
        for (g, count) in groups {
            if count > max_parallel {
                return Err(vec![format!(
                    "parallel_group {:?} too large: {} > {}",
                    g, count, max_parallel
                )]);
            }
        }
    }
    Ok(())
}

fn default_roles_strings(defaults: &[String]) -> HashSet<&str> {
    defaults.iter().map(|s| s.as_str()).collect()
}

fn has_cycle(task_map: &HashMap<&str, &TaskNode>) -> bool {
    let mut indegree: HashMap<&str, usize> = task_map.keys().map(|k| (*k, 0)).collect();
    let mut outgoing: HashMap<&str, Vec<&str>> =
        task_map.keys().map(|k| (*k, Vec::new())).collect();
    for (tid, t) in task_map {
        for dep in &t.depends_on {
            if let Some(out) = outgoing.get_mut(dep.as_str()) {
                out.push(*tid);
                *indegree.get_mut(*tid).unwrap() += 1;
            }
        }
    }
    let mut queue: Vec<&str> = indegree
        .iter()
        .filter(|(_, d)| **d == 0)
        .map(|(k, _)| *k)
        .collect();
    let mut visited = 0usize;
    while let Some(cur) = queue.pop() {
        visited += 1;
        if let Some(nexts) = outgoing.get(cur) {
            for nxt in nexts {
                if let Some(d) = indegree.get_mut(nxt) {
                    *d -= 1;
                    if *d == 0 {
                        queue.push(nxt);
                    }
                }
            }
        }
    }
    visited != task_map.len()
}

// ---------------------------------------------------------------------------
// SubAgentRunner & MultiAgentRuntime
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubAgentResult {
    pub agent_id: String,
    pub task_id: String,
    pub role: String,
    pub output_text: String,
}

pub type TurnFn = Arc<
    dyn Fn(
            String,
            String,
            Option<String>,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<String>> + Send>>
        + Send
        + Sync,
>;

pub async fn run_subagents_many(
    tasks: &[(String, String, String, String)],
    agents: &HashMap<String, TurnFn>,
    max_workers: Option<usize>,
) -> anyhow::Result<Vec<SubAgentResult>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }
    if !crate::feature_flags::enable_parallel(true) {
        let mut out = Vec::with_capacity(tasks.len());
        for (task_id, role, agent_id, prompt) in tasks {
            let agent = agents
                .get(agent_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Unknown agent_id={agent_id:?}"))?;
            let text = agent(agent_id.clone(), prompt.clone(), None).await?;
            out.push(SubAgentResult {
                agent_id: agent_id.clone(),
                task_id: task_id.clone(),
                role: role.clone(),
                output_text: text,
            });
        }
        return Ok(out);
    }
    let workers = max_workers
        .or_else(|| crate::feature_flags::parallel_workers(None))
        .unwrap_or_else(|| tasks.len().min(8))
        .max(1)
        .min(tasks.len().max(1));
    if workers == 1 {
        let mut out = Vec::with_capacity(tasks.len());
        for (task_id, role, agent_id, prompt) in tasks {
            let agent = agents
                .get(agent_id)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("Unknown agent_id={agent_id:?}"))?;
            let text = agent(agent_id.clone(), prompt.clone(), None).await?;
            out.push(SubAgentResult {
                agent_id: agent_id.clone(),
                task_id: task_id.clone(),
                role: role.clone(),
                output_text: text,
            });
        }
        return Ok(out);
    }
    let sem = Arc::new(tokio::sync::Semaphore::new(workers));
    let mut futures = Vec::new();
    for (task_id, role, agent_id, prompt) in tasks {
        let agent = agents
            .get(agent_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Unknown agent_id={agent_id:?}"))?;
        let tid = task_id.clone();
        let r = role.clone();
        let aid = agent_id.clone();
        let p = prompt.clone();
        let sem_c = sem.clone();
        futures.push(tokio::spawn(async move {
            let _permit = sem_c.acquire().await.unwrap();
            let text = agent(aid.clone(), p, None).await?;
            Ok::<_, anyhow::Error>(SubAgentResult {
                agent_id: aid,
                task_id: tid,
                role: r,
                output_text: text,
            })
        }));
    }
    let mut out = Vec::new();
    for f in futures {
        out.push(f.await??);
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CoordinationStrategy {
    Sequential,
    Parallel,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoutedTurn {
    pub role: String,
    pub agent_id: String,
    pub user_query: String,
    pub response_text: String,
}

pub async fn run_multi_agent(
    agents: &[(String, TurnFn)],
    roles: &HashMap<String, String>,
    strategy: CoordinationStrategy,
    user_query: &str,
    trace_id: Option<&str>,
) -> anyhow::Result<Value> {
    if agents.is_empty() {
        anyhow::bail!("agents must be non-empty");
    }
    // Python `factory.build_team_from_config` / `enable_parallel`: when disabled,
    // `Parallel` strategy degrades to `Sequential` and `strategy` reports `"sequential"`.
    let strategy = if !crate::feature_flags::enable_parallel(true) {
        CoordinationStrategy::Sequential
    } else {
        strategy
    };
    let strategy_s = match strategy {
        CoordinationStrategy::Sequential => "sequential",
        CoordinationStrategy::Parallel => "parallel",
    };
    let mut turns = Vec::new();
    let mut responses = Map::new();
    let collector = crate::replay::TraceCollector::new();
    let run_one = |aid: String, func: TurnFn, query: String, trace: Option<String>| async move {
        let t0 = crate::util::now_s();
        let res = func(aid.clone(), query, trace).await;
        let t1 = crate::util::now_s();
        let ok = res.is_ok();
        let text = res.unwrap_or_else(|e| format!("error: {e}"));
        (aid, text, t0, t1, ok)
    };
    match strategy {
        CoordinationStrategy::Sequential => {
            for (aid, f) in agents {
                let (id, text, t0, t1, ok) = run_one(
                    aid.clone(),
                    f.clone(),
                    user_query.to_string(),
                    trace_id.map(str::to_string),
                )
                .await;
                let mut attrs = Map::new();
                attrs.insert("agent_id".into(), json!(id));
                attrs.insert("strategy".into(), json!(strategy_s));
                if let Some(t) = trace_id {
                    attrs.insert("trace_id".into(), json!(t));
                }
                collector.record("agent.turn", t0, t1, ok, attrs);
                turns.push(RoutedTurn {
                    role: roles.get(&id).cloned().unwrap_or_else(|| id.clone()),
                    agent_id: id.clone(),
                    user_query: user_query.to_string(),
                    response_text: text.clone(),
                });
                responses.insert(id, Value::String(text));
            }
        }
        CoordinationStrategy::Parallel => {
            let workers = crate::feature_flags::parallel_workers(None)
                .unwrap_or(agents.len())
                .max(1);
            let sem = Arc::new(tokio::sync::Semaphore::new(workers));
            let mut handles = Vec::new();
            for (aid, f) in agents {
                let permit_sem = sem.clone();
                let fut = run_one(
                    aid.clone(),
                    f.clone(),
                    user_query.to_string(),
                    trace_id.map(str::to_string),
                );
                let h = tokio::spawn(async move {
                    let _p = permit_sem.acquire().await.ok();
                    fut.await
                });
                handles.push((aid.clone(), h));
            }
            let mut results = Vec::new();
            for (aid, h) in handles {
                results.push((aid, h.await?));
            }
            results.sort_by_key(|(aid, _)| {
                agents
                    .iter()
                    .position(|(k, _)| k == aid)
                    .unwrap_or(usize::MAX)
            });
            for (id, (aid, text, t0, t1, ok)) in results {
                let mut attrs = Map::new();
                attrs.insert("agent_id".into(), json!(aid));
                attrs.insert("strategy".into(), json!(strategy_s));
                if let Some(t) = trace_id {
                    attrs.insert("trace_id".into(), json!(t));
                }
                collector.record("agent.turn", t0, t1, ok, attrs);
                turns.push(RoutedTurn {
                    role: roles.get(&aid).cloned().unwrap_or_else(|| aid.clone()),
                    agent_id: aid.clone(),
                    user_query: user_query.to_string(),
                    response_text: text.clone(),
                });
                responses.insert(id, Value::String(text));
            }
        }
    }
    let turns_json = serde_json::to_value(&turns)?;
    let routing_trace = json!({"strategy": strategy_s, "turns": turns_json});
    let final_text = turns
        .last()
        .map(|t| t.response_text.clone())
        .unwrap_or_default();
    Ok(json!({
        "strategy": strategy_s,
        "final": final_text,
        "responses": responses,
        "routing_trace": routing_trace,
        "trace": collector.as_dict(),
    }))
}

// ---------------------------------------------------------------------------
// LLMTaskGraphPlanner & TaskGraphOrchestrator (orchestrator.py)
// ---------------------------------------------------------------------------

/// Python `_extract_json_object` (`orchestrator.py:458-470`).
pub fn extract_json_object(text: &str) -> String {
    static JSON_BLOCK_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"(?s)```(?:json)?\s*(\{.*?\})\s*```").unwrap()
    });
    let trimmed = text.trim();
    if trimmed.starts_with('{') && trimmed.ends_with('}') {
        return trimmed.to_string();
    }
    if let Some(caps) = JSON_BLOCK_RE.captures(trimmed) {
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

/// `orchestrator.py` `LLMTaskGraphPlanner`.
pub struct LlmTaskGraphPlanner {
    pub llm: Arc<dyn crate::runtime::LlmClient>,
    pub system_instructions: String,
    pub model: String,
    pub temperature: f64,
}

pub type LLMTaskGraphPlanner = LlmTaskGraphPlanner;

impl LlmTaskGraphPlanner {
    pub fn new(llm: Arc<dyn crate::runtime::LlmClient>, system_instructions: String) -> Self {
        Self {
            llm,
            system_instructions,
            model: default_task_graph_model(),
            temperature: 0.2,
        }
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    pub fn from_env_llm(system_instructions: String) -> anyhow::Result<Self> {
        let client = crate::llm::OpenAICompatLlmClient::from_env().ok_or_else(|| {
            anyhow::anyhow!("LLM provider is not configured for TaskGraph planner")
        })?;
        let model = client.model.clone();
        Ok(Self::new(Arc::new(client), system_instructions).with_model(model))
    }

    pub async fn plan(
        &self,
        user_query: &str,
        trace_id: Option<&str>,
    ) -> anyhow::Result<TaskGraph> {
        let _ = trace_id;
        let messages = vec![
            json!({"role": "system", "content": self.system_instructions}),
            json!({"role": "user", "content": user_query}),
        ];
        let result = self
            .llm
            .complete(&self.model, messages, &[], self.temperature)
            .await?;
        let text = crate::execution::extract_text_response(&result);
        let text = if text.trim().is_empty() {
            result
                .get("_raw_text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        } else {
            text
        };
        let json_text = extract_json_object(text.trim());
        TaskGraph::from_json(&json_text)
            .map_err(|e| anyhow::anyhow!("Failed to parse TaskGraph JSON: {e}"))
    }

    pub async fn replan(
        &self,
        user_query: &str,
        error: &str,
        trace_id: Option<&str>,
    ) -> anyhow::Result<TaskGraph> {
        let prompt = format!(
            "{user_query}\n\nPlanner error:\n{error}\n\nReturn a corrected TaskGraph JSON only."
        );
        self.plan(&prompt, trace_id).await
    }

    /// `TaskGraphOrchestrator.run` convenience entry on the planner (default `max_replans=1`).
    pub async fn run(
        &self,
        orchestrator: &TaskGraphOrchestrator,
        user_query: &str,
        trace_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        orchestrator
            .run_with_planner(self, user_query, trace_id)
            .await
    }
}

fn default_task_graph_model() -> String {
    std::env::var("OPENAI_MODEL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::env::var("AZURE_OPENAI_DEPLOYMENT")
                .ok()
                .filter(|s| !s.trim().is_empty())
        })
        .unwrap_or_else(|| "gpt-4o-mini".into())
}

fn is_replan_eligible_execution_error(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.starts_with("unknown agent_id=")
        || m.starts_with("deadlock:")
        || m.contains("missing runtime")
        || m.contains("memory_write is required")
        || m.contains("memory client must be scoped")
        || m.starts_with("final task not executed:")
}

pub struct TaskGraphRunner {
    pub orchestrator: TaskGraphOrchestrator,
    pub planner: LlmTaskGraphPlanner,
    pub max_replans: usize,
}

impl TaskGraphRunner {
    pub fn new(
        orchestrator: TaskGraphOrchestrator,
        planner: LlmTaskGraphPlanner,
        max_replans: usize,
    ) -> Self {
        Self {
            orchestrator,
            planner,
            max_replans,
        }
    }

    pub async fn run(&self, user_query: &str, trace_id: Option<&str>) -> anyhow::Result<Value> {
        self.orchestrator
            .run_with_planner_max(&self.planner, user_query, trace_id, self.max_replans)
            .await
    }
}

pub struct TaskGraphOrchestrator {
    pub backend: Arc<dyn amf_contract::MemoryBackend>,
    pub tenant_id: String,
    pub workspace_id: String,
    pub actor_user_id: String,
    pub actor_role: String,
    pub agents: HashMap<String, TurnFn>,
    pub artifacts_enabled: bool,
    pub tracking_enabled: bool,
    pub isolation_mode: String,
}

impl TaskGraphOrchestrator {
    #[allow(clippy::too_many_arguments)]
    pub fn builder(
        backend: Arc<dyn amf_contract::MemoryBackend>,
        tenant_id: impl Into<String>,
        workspace_id: impl Into<String>,
        actor_user_id: impl Into<String>,
        actor_role: impl Into<String>,
        agents: HashMap<String, TurnFn>,
        artifacts_enabled: bool,
        tracking_enabled: bool,
        isolation_mode: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            tenant_id: tenant_id.into(),
            workspace_id: workspace_id.into(),
            actor_user_id: actor_user_id.into(),
            actor_role: actor_role.into(),
            agents,
            artifacts_enabled,
            tracking_enabled,
            isolation_mode: isolation_mode.into(),
        }
    }

    /// Python `TaskGraphOrchestrator.run` with default `max_replans = 1`.
    pub async fn run_with_planner(
        &self,
        planner: &LlmTaskGraphPlanner,
        user_query: &str,
        trace_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        self.run_with_planner_max(planner, user_query, trace_id, 1)
            .await
    }

    /// Python `TaskGraphOrchestrator.run` (`orchestrator.py:138-163`):
    /// - plan/replan errors (`TaskGraphPlanError`) propagate immediately (not caught by replan loop),
    /// - validation and execution-structure errors trigger replan up to `max_replans`,
    /// - returns `OrchestrationResult.as_dict()` plus `"status": "ok"`.
    pub async fn run_with_planner_max(
        &self,
        planner: &LlmTaskGraphPlanner,
        user_query: &str,
        trace_id: Option<&str>,
        max_replans: usize,
    ) -> anyhow::Result<Value> {
        let mut last_error: Option<String> = None;
        for attempt in 0..=max_replans {
            // Python places `planner.plan`/`replan` outside the validation try/except.
            let graph = if attempt > 0 {
                let err = last_error.as_deref().unwrap_or("");
                planner.replan(user_query, err, trace_id).await?
            } else {
                planner.plan(user_query, trace_id).await?
            };

            if let Err(errs) = validate_task_graph(&graph, None, 12, 6) {
                let msg = errs.join("; ");
                last_error = Some(msg.clone());
                if attempt >= max_replans {
                    anyhow::bail!("{msg}");
                }
                continue;
            }

            match self.execute(&graph, user_query, trace_id).await {
                Ok(mut result) => {
                    if let Some(obj) = result.as_object_mut() {
                        obj.insert("status".into(), Value::String("ok".into()));
                    }
                    return Ok(result);
                }
                Err(e) => {
                    let msg = e.to_string();
                    if is_replan_eligible_execution_error(&msg) {
                        last_error = Some(msg.clone());
                        if attempt >= max_replans {
                            return Err(e);
                        }
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        anyhow::bail!("Failed to plan a valid TaskGraph")
    }

    pub async fn execute(
        &self,
        graph: &TaskGraph,
        user_query: &str,
        trace_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let started = Instant::now();
        validate_task_graph(graph, None, 12, 6).map_err(|errs| anyhow::anyhow!(errs.join("; ")))?;
        let run_id = uuid::Uuid::new_v4().simple().to_string();
        let task_map: BTreeMap<String, &TaskNode> =
            graph.tasks.iter().map(|t| (t.id.clone(), t)).collect();
        let mut done: HashSet<String> = HashSet::new();
        let mut artifacts: HashMap<String, Value> = HashMap::new();
        let mut steps = Vec::new();
        let mut snapshots = Vec::new();
        let mut seq = 0usize;
        let mut status: BTreeMap<String, String> = task_map
            .keys()
            .map(|k| (k.clone(), "pending".into()))
            .collect();

        if self.tracking_enabled {
            if let Some(snap) = self.persist_snapshot(&run_id, graph, &status, seq).await {
                snapshots.push(snap);
            }
        }

        while done.len() < task_map.len() {
            let mut runnable: Vec<&TaskNode> = task_map
                .values()
                .copied()
                .filter(|t| !done.contains(&t.id) && t.depends_on.iter().all(|d| done.contains(d)))
                .collect();
            if runnable.is_empty() {
                anyhow::bail!("deadlock: remaining tasks not runnable");
            }
            runnable.sort_by_key(|t| (t.parallel_group.clone().unwrap_or_default(), t.id.clone()));
            let group_key = runnable[0].parallel_group.clone();
            let batch: Vec<&TaskNode> = runnable
                .into_iter()
                .filter(|t| t.parallel_group == group_key)
                .collect();
            for t in &batch {
                status.insert(t.id.clone(), "running".into());
            }
            seq += 1;
            if self.tracking_enabled {
                if let Some(snap) = self.persist_snapshot(&run_id, graph, &status, seq).await {
                    snapshots.push(snap);
                }
            }

            let t0 = Instant::now();
            let mut batch_tasks = Vec::new();
            for t in &batch {
                if !self.agents.contains_key(&t.agent_id) {
                    anyhow::bail!("unknown agent_id={:?}", t.agent_id);
                }
                batch_tasks.push((
                    t.id.clone(),
                    t.role.clone(),
                    t.agent_id.clone(),
                    self.task_prompt(graph, t, user_query, &artifacts),
                ));
            }
            let outputs = run_subagents_many(&batch_tasks, &self.agents, None).await?;
            let dt = t0.elapsed().as_secs_f64();
            for o in &outputs {
                let task = task_map[o.task_id.as_str()];
                let art = self.persist_artifact(&run_id, task, &o.output_text).await?;
                done.insert(task.id.clone());
                status.insert(task.id.clone(), "done".into());
                artifacts.insert(task.id.clone(), art.clone());
                steps.push(json!({
                    "task_id": task.id,
                    "role": task.role,
                    "agent_id": task.agent_id,
                    "depends_on": task.depends_on,
                    "parallel_group": task.parallel_group,
                    "duration_s": dt,
                    "artifact": {
                        "name": art["name"],
                        "entry_id": art["entry_id"],
                        "path": art["path"],
                        "line_start": art["line_start"],
                        "citation": art["citation"],
                    }
                }));
            }
            seq += 1;
            if self.tracking_enabled {
                if let Some(snap) = self.persist_snapshot(&run_id, graph, &status, seq).await {
                    snapshots.push(snap);
                }
            }
        }

        let final_task_id = if !graph.final_task_id.is_empty() {
            graph.final_task_id.clone()
        } else {
            let synth: Vec<String> = graph
                .tasks
                .iter()
                .filter(|t| t.role == "synthesize")
                .map(|t| t.id.clone())
                .collect();
            synth
                .last()
                .cloned()
                .unwrap_or_else(|| task_map.keys().next_back().cloned().unwrap_or_default())
        };
        let final_text = artifacts
            .get(&final_task_id)
            .and_then(|a| a.get("content").and_then(Value::as_str))
            .unwrap_or("")
            .to_string();
        let ordered_artifacts: Vec<Value> = {
            let mut sorted: Vec<_> = artifacts.into_values().collect();
            sorted.sort_by_key(|a| {
                a.get("task_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            });
            sorted
        };
        Ok(json!({
            "run_id": run_id,
            "goal": graph.goal,
            "final": final_text,
            "artifacts": ordered_artifacts,
            "steps": steps,
            "orchestration_trace": {
                "trace_id": trace_id,
                "isolation_mode": self.isolation_mode,
                "artifacts_enabled": self.artifacts_enabled,
                "tracking_enabled": self.tracking_enabled,
                "task_list_snapshots": snapshots,
                "tasks": task_map.len(),
                "duration_s": started.elapsed().as_secs_f64(),
            }
        }))
    }

    fn task_prompt(
        &self,
        graph: &TaskGraph,
        task: &TaskNode,
        user_query: &str,
        artifacts: &HashMap<String, Value>,
    ) -> String {
        let mut parts = vec![format!("Goal: {}", graph.goal)];
        if !graph.constraints.is_empty() {
            parts.push(format!(
                "Constraints:\n- {}",
                graph.constraints.join("\n- ")
            ));
        }
        parts.push(format!("Role: {}", task.role));
        parts.push(format!("Task: {}", task.id));
        parts.push(format!("Instructions:\n{}", task.instructions));
        let upstream: Vec<&Value> = task
            .artifacts_from
            .iter()
            .filter_map(|k| artifacts.get(k))
            .collect();
        if !upstream.is_empty() {
            parts.push("Upstream artifacts:".into());
            for a in upstream {
                let content = a.get("content").and_then(Value::as_str).unwrap_or("");
                let tid = a.get("task_id").and_then(Value::as_str).unwrap_or("");
                let name = a.get("name").and_then(Value::as_str).unwrap_or("");
                let cite = a
                    .get("citation")
                    .and_then(Value::as_str)
                    .map(|c| format!(" ({c})"))
                    .unwrap_or_default();
                parts.push(format!("- {tid}/{name}{cite}:\n{content}"));
            }
        }
        parts.push(format!("User query:\n{user_query}"));
        format!("{}\n", parts.join("\n\n"))
    }

    /// Persist a task artifact to local filesystem task-run state.
    ///
    /// Task orchestration artifacts and snapshots are TASK STATE, not memory.
    /// They MUST NOT be written to memory tiers (`wm`/`graph` are gone, and
    /// `semantic` recall must not be polluted with task artifacts). Artifacts
    /// are written as JSON files under the task artifact root
    /// (`AMF_TASK_ARTIFACT_DIR`, fallback `<temp_dir>/amf-task-artifacts`):
    /// `<root>/<safe_run_id>/artifacts/<safe_task_id>__<safe_name>.json`.
    /// `spec.tier` is accepted for JSON back-compat only and ignored.
    ///
    /// Returns `{"task_id", "name", "role", "agent_id", "content", "entry_id",
    /// "path", "line_start", "citation"}` where `"path"` is the absolute path
    /// of the written file (or `null` when nothing was persisted).
    async fn persist_artifact(
        &self,
        run_id: &str,
        task: &TaskNode,
        output: &str,
    ) -> anyhow::Result<Value> {
        let spec = task.artifact.clone().unwrap_or(TaskArtifactSpec {
            name: "artifact".into(),
            persist: false,
            tier: "task_state".into(),
            scope: "orchestration".into(),
        });
        let mut out = json!({
            "task_id": task.id,
            "name": spec.name,
            "role": task.role,
            "agent_id": task.agent_id,
            "content": output,
            "entry_id": Value::Null,
            "path": Value::Null,
            "line_start": Value::Null,
            "citation": Value::Null,
        });
        if self.artifacts_enabled && task.artifact.as_ref().map(|s| s.persist).unwrap_or(false) {
            let rel = format!(
                "{}/artifacts/{}__{}.json",
                sanitize_path_component(run_id),
                sanitize_path_component(&task.id),
                sanitize_path_component(&spec.name),
            );
            let payload = json!({
                "run_id": run_id,
                "task_id": task.id,
                "name": spec.name,
                "role": task.role,
                "agent_id": task.agent_id,
                "content": output,
            });
            let path = write_task_state_json(&rel, &payload)?;
            out["path"] = json!(path.to_string_lossy().to_string());
        }
        Ok(out)
    }

    /// Persist a task-run snapshot to local filesystem task-run state:
    /// `<root>/<safe_run_id>/snapshots/snapshot_<seq:04>.json` containing
    /// `{run_id, seq, goal, status, summary_markdown}`. Never calls the
    /// memory backend.
    async fn persist_snapshot(
        &self,
        run_id: &str,
        graph: &TaskGraph,
        status: &BTreeMap<String, String>,
        seq: usize,
    ) -> Option<Value> {
        let mut lines = vec![
            format!("# Task Run {run_id}"),
            String::new(),
            format!("Goal: {}", graph.goal),
        ];
        lines.push("".into());
        lines.push("## Tasks".into());
        for tid in status.keys() {
            if let Some(t) = graph.tasks.iter().find(|t| &t.id == tid) {
                let st = status.get(tid).map(String::as_str).unwrap_or("pending");
                let cb = match st {
                    "done" => "[x]",
                    "running" => "[~]",
                    _ => "[ ]",
                };
                lines.push(format!("- {cb} {} ({}/{})", tid, t.role, t.agent_id));
            }
        }
        let content = lines.join("\n");
        let rel = format!(
            "{}/snapshots/snapshot_{seq:04}.json",
            sanitize_path_component(run_id)
        );
        let payload = json!({
            "run_id": run_id,
            "seq": seq,
            "goal": graph.goal,
            "status": status,
            "summary_markdown": content,
        });
        let mut out = json!({
            "entry_id": Value::Null,
            "path": Value::Null,
            "line_start": Value::Null,
            "citation": Value::Null,
        });
        match write_task_state_json(&rel, &payload) {
            Ok(path) => {
                out["path"] = json!(path.to_string_lossy().to_string());
            }
            Err(e) => {
                tracing::warn!(error = %e, "failed to persist task snapshot to local task state");
            }
        }
        Some(out)
    }
}

/// Sanitize one path component: any char NOT in `[A-Za-z0-9_-]` becomes `_`
/// (prevents path traversal via run ids / task ids / artifact names).
pub(crate) fn sanitize_path_component(raw: &str) -> String {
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
    if s.is_empty() {
        "_".to_string()
    } else {
        s
    }
}

/// Task artifact root directory: `AMF_TASK_ARTIFACT_DIR` when set and
/// non-empty, else `<temp_dir>/amf-task-artifacts`.
pub(crate) fn task_artifact_root() -> std::path::PathBuf {
    match std::env::var("AMF_TASK_ARTIFACT_DIR") {
        Ok(v) if !v.trim().is_empty() => std::path::PathBuf::from(v.trim()),
        _ => std::env::temp_dir().join("amf-task-artifacts"),
    }
}

/// Atomically write `payload` as JSON at `<root>/<rel>` (temp file + rename)
/// and return the absolute path of the written file.
fn write_task_state_json(rel: &str, payload: &Value) -> anyhow::Result<std::path::PathBuf> {
    let root = task_artifact_root();
    let abs_root = if root.is_absolute() {
        root
    } else {
        std::env::current_dir()?.join(root)
    };
    let target = abs_root.join(rel);
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = target.with_extension(format!("json.tmp.{}", uuid::Uuid::new_v4().simple()));
    let bytes = serde_json::to_vec_pretty(payload)?;
    std::fs::write(&tmp, &bytes)?;
    if let Err(e) = std::fs::rename(&tmp, &target) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(target)
}

#[allow(dead_code)]
fn apply_entry_meta_to_artifact(out: &mut Value, res: &Value) {
    let data = res
        .get("data")
        .and_then(Value::as_object)
        .or_else(|| res.as_object());
    let Some(d) = data else { return };
    if let Some(eid) = d.get("entry_id").and_then(Value::as_str) {
        out["entry_id"] = json!(eid);
    }
    if let Some(p) = d.get("path").and_then(Value::as_str) {
        out["path"] = json!(p);
    }
    if let Some(ls) = d.get("line_start").and_then(Value::as_i64) {
        out["line_start"] = json!(ls);
    }
    if let (Some(p), Some(ls)) = (
        out.get("path").and_then(Value::as_str),
        out.get("line_start").and_then(Value::as_i64),
    ) {
        if ls > 0 {
            out["citation"] = json!(format!("{p}#L{ls}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{LlmClient, TokenStream};
    use amf_contract::{
        BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, SearchRequest,
        WriteRequest,
    };
    use async_trait::async_trait;
    use std::sync::Mutex;

    fn valid_graph_value() -> Value {
        json!({
            "version": "v1",
            "goal": "ship it",
            "constraints": ["must be deterministic"],
            "tasks": [
                {
                    "id": "t1", "role": "research", "agent_id": "researcher", "depends_on": [],
                    "instructions": "research", "inputs": {"artifacts_from": []},
                    "artifact": {"name": "research", "persist": true, "tier": "task_state", "scope": "orchestration"}
                },
                {
                    "id": "t2", "role": "implement", "agent_id": "implementer", "depends_on": ["t1"],
                    "instructions": "implement", "inputs": {"artifacts_from": ["t1"]},
                    "artifact": {"name": "impl", "persist": true, "tier": "task_state", "scope": "orchestration"}
                },
                {
                    "id": "t3", "role": "synthesize", "agent_id": "synthesizer", "depends_on": ["t2"],
                    "instructions": "final", "inputs": {"artifacts_from": ["t2"]},
                    "artifact": {"name": "final", "persist": true, "tier": "task_state", "scope": "orchestration"}
                }
            ],
            "final": {"task_id": "t3", "merge_tasks": ["t1", "t2"], "format": "report"}
        })
    }

    fn single_task_graph(id: &str, role: &str, deps: Vec<&str>) -> TaskGraph {
        TaskGraph::from_value(&json!({
            "version": "v1", "goal": "ship it", "constraints": [],
            "tasks": [{
                "id": id, "role": role, "agent_id": "a", "depends_on": deps,
                "instructions": "do it", "inputs": {"artifacts_from": []},
                "artifact": {"name": "a1"}
            }],
            "final": {"task_id": id, "merge_tasks": [], "format": "report"}
        }))
        .unwrap()
    }

    #[test]
    fn validator_rejects_unknown_role_dependency_and_cycles() {
        assert!(
            validate_task_graph(&single_task_graph("t1", "unknown", vec![]), None, 12, 6).is_err()
        );
        assert!(validate_task_graph(
            &single_task_graph("t1", "research", vec!["missing"]),
            None,
            12,
            6
        )
        .is_err());
        let cycle = TaskGraph::from_value(&json!({
            "version": "v1", "goal": "c",
            "tasks": [
                {"id": "a", "role": "research", "agent_id": "a", "depends_on": ["b"], "instructions": "x"},
                {"id": "b", "role": "research", "agent_id": "a", "depends_on": ["a"], "instructions": "y"}
            ],
            "final": {"task_id": "a"}
        }))
        .unwrap();
        let err = validate_task_graph(&cycle, None, 12, 6).unwrap_err();
        assert!(err.join(" ").contains("cycle"));
        assert!(
            validate_task_graph(&single_task_graph("t1", "research", vec![]), None, 12, 6).is_ok()
        );
    }

    struct MockLlm {
        responses: Mutex<Vec<String>>,
        calls: Mutex<Vec<Vec<Value>>>,
    }

    impl MockLlm {
        fn new(resps: Vec<String>) -> Self {
            Self {
                responses: Mutex::new(resps),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl LlmClient for MockLlm {
        async fn complete(
            &self,
            _model: &str,
            messages: Vec<Value>,
            _tools: &[Value],
            _temperature: f64,
        ) -> anyhow::Result<Value> {
            self.calls.lock().unwrap().push(messages);
            let mut q = self.responses.lock().unwrap();
            let text = if q.is_empty() {
                valid_graph_value().to_string()
            } else {
                q.remove(0)
            };
            Ok(json!({"choices": [{"message": {"content": text}}]}))
        }

        async fn stream(
            &self,
            _model: &str,
            _messages: Vec<Value>,
            _tools: &[Value],
            _temperature: f64,
        ) -> anyhow::Result<TokenStream> {
            anyhow::bail!("not used")
        }
    }

    #[derive(Default)]
    struct MemBackend {
        writes: Mutex<Vec<WriteRequest>>,
    }

    #[async_trait]
    impl MemoryBackend for MemBackend {
        fn name(&self) -> &str {
            "mock"
        }
        async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
            let idx = self.writes.lock().unwrap().len() + 1;
            let ws = req.workspace_id.clone();
            let task_id = req.task_id.clone();
            self.writes.lock().unwrap().push(req);
            Ok(json!({
                "status": "success",
                "data": {
                    "entry_id": format!("e_{idx}"),
                    "path": format!("wm/{ws}/{}.md", task_id.unwrap_or_default()),
                    "line_start": 1,
                }
            }))
        }
        async fn search(&self, _req: SearchRequest) -> Result<Value, BackendError> {
            Ok(json!({"hits": []}))
        }
        async fn read(&self, _req: ReadRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn get(&self, _req: GetRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn delete(&self, _req: DeleteRequest) -> Result<Value, BackendError> {
            Ok(json!({"status": "success"}))
        }
        async fn stats(&self, _t: &str, _w: &str) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn rebuild_index(&self, _t: &str, _w: &str) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn status(&self) -> Value {
            json!({})
        }
    }

    fn make_orch(
        backend: Arc<dyn MemoryBackend>,
        agents: HashMap<String, TurnFn>,
        artifacts_enabled: bool,
        tracking_enabled: bool,
        isolation: &str,
    ) -> TaskGraphOrchestrator {
        TaskGraphOrchestrator {
            backend,
            tenant_id: "t1".into(),
            workspace_id: "ws1".into(),
            actor_user_id: "u".into(),
            actor_role: "user".into(),
            agents,
            artifacts_enabled,
            tracking_enabled,
            isolation_mode: isolation.into(),
        }
    }

    fn echo_agent(agent_id: &str) -> TurnFn {
        let aid = agent_id.to_string();
        Arc::new(move |id: String, prompt: String, _trace: Option<String>| {
            let _ = id;
            let aid = aid.clone();
            Box::pin(async move {
                Ok(format!(
                    "{aid} OUTPUT for {}",
                    prompt.contains("researcher OUTPUT")
                ))
            })
        })
    }

    #[tokio::test]
    async fn planner_plan_extracts_fenced_json_and_replan_includes_error() {
        let bad = "```json\n{\"version\":\"v2\", broken\n```".to_string();
        let llm = Arc::new(MockLlm::new(vec![
            format!("Here is the graph:\n```json\n{}\n```", valid_graph_value()),
            bad,
        ]));
        let planner = LlmTaskGraphPlanner::new(llm.clone(), "SYS_INSTR".into());
        let g = planner.plan("build x", Some("trace_1")).await.unwrap();
        assert_eq!(g.goal, "do the thing".replace("do the thing", "ship it"));
        assert_eq!(g.tasks.len(), 3);

        let err = planner
            .replan("build x", "bad version", Some("trace_1"))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to parse TaskGraph JSON"));
        let calls = llm.calls.lock().unwrap();
        assert_eq!(calls[0][0]["content"], "SYS_INSTR");
        assert_eq!(calls[0][1]["content"], "build x");
        let replan_prompt = calls[1][1]["content"].as_str().unwrap();
        assert!(replan_prompt.contains("Planner error:\nbad version"));
        assert!(replan_prompt.contains("Return a corrected TaskGraph JSON only."));
    }

    #[tokio::test]
    async fn orchestrator_run_replans_on_validation_and_execution_errors() {
        let backend = Arc::new(MemBackend::default());
        let mut agents = HashMap::new();
        agents.insert("researcher".into(), echo_agent("researcher"));
        agents.insert("implementer".into(), echo_agent("implementer"));
        agents.insert("synthesizer".into(), echo_agent("synthesizer"));

        // Cycle first -> validation error -> replan -> success
        let cycle_json = json!({
            "version": "v1", "goal": "bad",
            "tasks": [
                {"id": "a", "role": "research", "agent_id": "researcher", "depends_on": ["b"], "instructions": "x"},
                {"id": "b", "role": "research", "agent_id": "researcher", "depends_on": ["a"], "instructions": "y"}
            ],
            "final": {"task_id": "a"}
        })
        .to_string();
        let llm = Arc::new(MockLlm::new(vec![
            cycle_json,
            valid_graph_value().to_string(),
        ]));
        let planner = LlmTaskGraphPlanner::new(llm.clone(), "sys".into());
        let orch = make_orch(backend.clone(), agents, false, false, "shared");
        let out = orch
            .run_with_planner(&planner, "do the thing", None)
            .await
            .unwrap();
        assert_eq!(out["status"], "ok");
        assert_eq!(out["goal"], "ship it");
        assert!(out["final"]
            .as_str()
            .unwrap()
            .contains("synthesizer OUTPUT"));
        assert_eq!(llm.calls.lock().unwrap().len(), 2);

        // Parse error on attempt 0 must NOT replan (Python TaskGraphPlanError outside try).
        let llm2 = Arc::new(MockLlm::new(vec!["not json at all".into()]));
        let planner2 = LlmTaskGraphPlanner::new(llm2.clone(), "sys".into());
        let err = orch
            .run_with_planner(&planner2, "x", None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to parse TaskGraph JSON"));
        assert_eq!(llm2.calls.lock().unwrap().len(), 1);

        // max_replans = 2 retries multiple validation failures
        let llm3 = Arc::new(MockLlm::new(vec![
            "{\"version\":\"bad\"}".into(),
            "{\"version\":\"bad\"}".into(),
            valid_graph_value().to_string(),
        ]));
        let planner3 = LlmTaskGraphPlanner::new(llm3.clone(), "sys".into());
        let out3 = orch
            .run_with_planner_max(&planner3, "x", None, 2)
            .await
            .unwrap();
        assert_eq!(out3["status"], "ok");
        assert_eq!(llm3.calls.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn orchestrator_execute_passes_upstream_artifacts_and_persists_local_task_state() {
        let backend = Arc::new(MemBackend::default());
        let prompts_seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let mut agents = HashMap::new();
        for aid in ["researcher", "implementer", "synthesizer"] {
            let prompts_c = prompts_seen.clone();
            let name = aid.to_string();
            let f: TurnFn = Arc::new(move |id: String, prompt: String, _t: Option<String>| {
                let prompts_c = prompts_c.clone();
                let name = name.clone();
                Box::pin(async move {
                    prompts_c.lock().unwrap().push((name.clone(), prompt));
                    Ok(format!("{id} OUTPUT"))
                })
            });
            agents.insert(aid.to_string(), f);
        }
        let orch = make_orch(backend.clone(), agents, true, true, "per_role");
        let g = TaskGraph::from_value(&valid_graph_value()).unwrap();
        let result = orch.execute(&g, "hi", None).await.unwrap();
        assert_eq!(result["final"], "synthesizer OUTPUT");
        let prompts_guard = prompts_seen.lock().unwrap();
        let impl_prompt = prompts_guard
            .iter()
            .find(|(a, _)| a == "implementer")
            .unwrap()
            .1
            .clone();
        assert!(impl_prompt.contains("Upstream artifacts"));
        assert!(impl_prompt.contains("researcher OUTPUT"));

        // Task state (artifacts + snapshots) NEVER goes to the memory backend.
        assert!(
            backend.writes.lock().unwrap().is_empty(),
            "task artifacts/snapshots must not issue MemoryBackend writes"
        );

        let run_id = result["run_id"].as_str().unwrap();
        let artifacts = result["artifacts"].as_array().unwrap();
        assert_eq!(artifacts.len(), 3);
        for a in artifacts {
            let p = a["path"].as_str().expect("artifact path must be set");
            let abs = std::path::Path::new(p);
            assert!(abs.is_absolute(), "path must be absolute: {p}");
            assert!(abs.exists(), "artifact file must exist: {p}");
            assert_eq!(a["entry_id"], Value::Null);
            let on_disk: Value =
                serde_json::from_str(&std::fs::read_to_string(abs).unwrap()).unwrap();
            assert_eq!(on_disk["run_id"], run_id);
            assert_eq!(on_disk["task_id"], a["task_id"]);
            assert_eq!(on_disk["content"], a["content"]);
            assert!(p.contains("/artifacts/"));
            assert!(p.ends_with(&format!(
                "/{}__{}.json",
                a["task_id"].as_str().unwrap(),
                a["name"].as_str().unwrap()
            )));
        }
        let snapshots = result["orchestration_trace"]["task_list_snapshots"]
            .as_array()
            .unwrap();
        assert!(!snapshots.is_empty());
        let last = snapshots.last().unwrap();
        let sp = last["path"].as_str().unwrap();
        assert!(std::path::Path::new(sp).is_absolute());
        assert!(sp.ends_with("snapshot_0006.json") || sp.contains("/snapshots/snapshot_"));
        let snap_disk: Value = serde_json::from_str(&std::fs::read_to_string(sp).unwrap()).unwrap();
        assert_eq!(snap_disk["run_id"], run_id);
        assert_eq!(snap_disk["goal"], "ship it");
        assert!(snap_disk["summary_markdown"]
            .as_str()
            .unwrap()
            .contains("- [x] t1"));
        assert!(snap_disk["summary_markdown"]
            .as_str()
            .unwrap()
            .contains("- [x] t3"));
        assert!(snap_disk["status"].is_object());
    }

    #[tokio::test]
    async fn persist_artifact_respects_persist_flag_and_sanitizes_paths() {
        let backend = Arc::new(MemBackend::default());
        let orch = make_orch(backend.clone(), HashMap::new(), true, false, "shared");
        // Leading dot in artifact name gets sanitized to `_`.
        let task = TaskNode {
            id: "../evil/id".into(),
            role: "research".into(),
            agent_id: "a".into(),
            depends_on: vec![],
            instructions: "x".into(),
            artifacts_from: vec![],
            parallel_group: None,
            artifact: Some(TaskArtifactSpec {
                name: "final report".into(),
                persist: true,
                tier: "anything-legacy".into(),
                scope: "orchestration".into(),
            }),
            limits: TaskLimits::default(),
        };
        let out = orch
            .persist_artifact("run/../x", &task, "payload")
            .await
            .unwrap();
        let p = out["path"].as_str().unwrap();
        assert!(std::path::Path::new(p).is_absolute(), "path={p}");
        assert!(
            p.ends_with("/run____x/artifacts/___evil_id__final_report.json"),
            "path={p}"
        );
        assert!(
            !p.split('/').any(|c| c == ".."),
            "sanitized components must not contain traversal segments: {p}"
        );
        let disk: Value = serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap();
        assert_eq!(disk["content"], "payload");
        assert_eq!(disk["run_id"], "run/../x");

        // persist=false -> no file, path null.
        let mut task2 = task.clone();
        task2.artifact.as_mut().unwrap().persist = false;
        let out2 = orch.persist_artifact("run2", &task2, "x").await.unwrap();
        assert_eq!(out2["path"], Value::Null);
        assert_eq!(out2["entry_id"], Value::Null);

        // artifacts_enabled=false -> no file, path null.
        let orch_off = make_orch(backend.clone(), HashMap::new(), false, false, "shared");
        let out3 = orch_off.persist_artifact("run3", &task, "x").await.unwrap();
        assert_eq!(out3["path"], Value::Null);

        // ArtifactSpec default tier is not a memory tier.
        let spec = TaskArtifactSpecHelper::build(&Map::new());
        assert_eq!(spec.tier, "task_state");
        assert!(backend.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn subagents_preserve_order_and_propagate_unknown_agent() {
        let mut agents: HashMap<String, TurnFn> = HashMap::new();
        agents.insert(
            "slow".into(),
            Arc::new(|_: String, _: String, _: Option<String>| {
                Box::pin(async {
                    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
                    Ok("slow-done".into())
                })
            }),
        );
        agents.insert(
            "fast".into(),
            Arc::new(|_: String, _: String, _: Option<String>| {
                Box::pin(async { Ok("fast-done".into()) })
            }),
        );
        let tasks = vec![
            ("t1".into(), "r".into(), "slow".into(), "p1".into()),
            ("t2".into(), "r".into(), "fast".into(), "p2".into()),
        ];
        let out = run_subagents_many(&tasks, &agents, None).await.unwrap();
        assert_eq!(out[0].task_id, "t1");
        assert_eq!(out[0].output_text, "slow-done");
        assert_eq!(out[1].task_id, "t2");

        let bad = vec![("t3".into(), "r".into(), "missing".into(), "p".into())];
        assert!(run_subagents_many(&bad, &agents, None).await.is_err());
    }

    #[tokio::test]
    async fn multi_agent_parallel_flag_forces_sequential_and_workers_cap_respected() {
        let _lock = crate::test_env_lock().lock().await;
        let saved_parallel = std::env::var("AGENT_MEMORY_ENABLE_PARALLEL").ok();
        let saved_workers = std::env::var("AGENT_MEMORY_PARALLEL_WORKERS").ok();
        struct Restore {
            p: Option<String>,
            w: Option<String>,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                match &self.p {
                    Some(v) => std::env::set_var("AGENT_MEMORY_ENABLE_PARALLEL", v),
                    None => std::env::remove_var("AGENT_MEMORY_ENABLE_PARALLEL"),
                }
                match &self.w {
                    Some(v) => std::env::set_var("AGENT_MEMORY_PARALLEL_WORKERS", v),
                    None => std::env::remove_var("AGENT_MEMORY_PARALLEL_WORKERS"),
                }
            }
        }
        let _restore = Restore {
            p: saved_parallel,
            w: saved_workers,
        };

        std::env::set_var("AGENT_MEMORY_ENABLE_PARALLEL", "0");
        let running = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let max_seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut agents = Vec::new();
        for id in ["a", "b"] {
            let r = running.clone();
            let m = max_seen.clone();
            let f: TurnFn = Arc::new(move |_aid: String, _q: String, _t: Option<String>| {
                let r = r.clone();
                let m = m.clone();
                Box::pin(async move {
                    let cur = r.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    m.fetch_max(cur, std::sync::atomic::Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(15)).await;
                    r.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    Ok("ok".into())
                })
            });
            agents.push((id.to_string(), f));
        }
        let roles = HashMap::new();
        let out = run_multi_agent(&agents, &roles, CoordinationStrategy::Parallel, "hi", None)
            .await
            .unwrap();
        assert_eq!(out["routing_trace"]["strategy"], "sequential");
        assert_eq!(out["strategy"], "sequential");
        assert_eq!(max_seen.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Enabled with workers=1 still reports parallel (Python `test_parallel_workers_cap_respected`)
        std::env::set_var("AGENT_MEMORY_ENABLE_PARALLEL", "1");
        std::env::set_var("AGENT_MEMORY_PARALLEL_WORKERS", "1");
        let out2 = run_multi_agent(&agents, &roles, CoordinationStrategy::Parallel, "hi", None)
            .await
            .unwrap();
        assert_eq!(out2["routing_trace"]["strategy"], "parallel");
    }
}

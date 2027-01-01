//! TaskGraph validation (`task_graph.py`), orchestrator (`orchestrator.py`),
//! `SubAgentRunner` (`subagents.py`), and `MultiAgentRuntime` (`multi_agent.py`).

use amf_contract::WriteRequest;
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
            tier: a
                .get("tier")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("wm")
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
    let workers = max_workers
        .or_else(|| {
            std::env::var("AGENT_MEMORY_PARALLEL_WORKERS")
                .ok()
                .and_then(|v| v.parse().ok())
        })
        .unwrap_or_else(|| tasks.len().min(8))
        .max(1)
        .min(tasks.len().max(1));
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
            let mut handles = Vec::new();
            for (aid, f) in agents {
                let h = tokio::spawn(run_one(
                    aid.clone(),
                    f.clone(),
                    user_query.to_string(),
                    trace_id.map(str::to_string),
                ));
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
// TaskGraphOrchestrator (orchestrator.py)
// ---------------------------------------------------------------------------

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

    async fn write_artifact(
        &self,
        workspace_id: &str,
        tier: &str,
        scope: &str,
        content: &str,
        meta: Map<String, Value>,
        wm_task_id: &str,
    ) -> Value {
        let res = self
            .backend
            .write(WriteRequest {
                tenant_id: self.tenant_id.clone(),
                workspace_id: workspace_id.to_string(),
                tier: tier.to_string(),
                scope: scope.to_string(),
                content: content.to_string(),
                metadata: meta,
                target: None,
                conversation_id: None,
                task_id: Some(wm_task_id.to_string()),
                user_id: Some(self.actor_user_id.clone()),
                key: None,
                value: None,
                subject: None,
                relation: None,
                obj: None,
                state: None,
                ttl_s: None,
                actor_user_id: Some(self.actor_user_id.clone()),
                actor_role: Some(self.actor_role.clone()),
            })
            .await;
        match res {
            Ok(v) => v,
            Err(_) => Value::Null,
        }
    }

    async fn persist_artifact(
        &self,
        run_id: &str,
        task: &TaskNode,
        output: &str,
    ) -> anyhow::Result<Value> {
        let spec = task.artifact.clone().unwrap_or(TaskArtifactSpec {
            name: "artifact".into(),
            persist: false,
            tier: "wm".into(),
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
            let ws = if self.isolation_mode == "per_role" {
                let base = self
                    .workspace_id
                    .split("__role__")
                    .next()
                    .unwrap_or(&self.workspace_id);
                format!("{base}__role__{}", task.agent_id)
            } else {
                self.workspace_id.clone()
            };
            let wm_task = format!("orchestr_{}__{}__{}", run_id, task.id, spec.name);
            let safe_task: String = wm_task
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .take(120)
                .collect();
            let meta = serde_json::from_value(json!({
                "kind": "task_artifact",
                "run_id": run_id,
                "task_id": task.id,
                "role": task.role,
                "agent_id": task.agent_id,
                "depends_on": task.depends_on,
                "artifact_name": spec.name,
            }))
            .unwrap_or_default();
            let res = self
                .write_artifact(&ws, &spec.tier, &spec.scope, output, meta, &safe_task)
                .await;
            apply_entry_meta_to_artifact(&mut out, &res);
        }
        Ok(out)
    }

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
        let wm_task = format!("orchestr_{run_id}__task_list__{seq:04}");
        let meta = serde_json::from_value(
            json!({"kind": "task_run_snapshot", "run_id": run_id, "seq": seq}),
        )
        .unwrap_or_default();
        let res = self
            .write_artifact(
                &self.workspace_id,
                "wm",
                "orchestration",
                &content,
                meta,
                &wm_task,
            )
            .await;
        let mut out = json!({"entry_id": Value::Null, "path": Value::Null, "line_start": Value::Null, "citation": Value::Null});
        apply_entry_meta_to_artifact(&mut out, &res);
        Some(out)
    }
}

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

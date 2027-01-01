use amf_contract::*;
use amf_index::clean_context_text;
use futures::join;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

pub const DEFAULT_BYRAG_RETRIEVE_TIMEOUT_MS: u64 = 900;
pub const MIN_BYRAG_RETRIEVE_TIMEOUT_MS: u64 = 100;
pub const MAX_BYRAG_RETRIEVE_TIMEOUT_MS: u64 = 1000;

pub fn clamp_context_retrieve_timeout_ms(raw: u64) -> u64 {
    raw.clamp(MIN_BYRAG_RETRIEVE_TIMEOUT_MS, MAX_BYRAG_RETRIEVE_TIMEOUT_MS)
}

pub fn context_retrieve_timeout_ms_from(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(clamp_context_retrieve_timeout_ms)
        .unwrap_or(DEFAULT_BYRAG_RETRIEVE_TIMEOUT_MS)
}

pub fn context_retrieve_timeout_ms() -> u64 {
    context_retrieve_timeout_ms_from(
        std::env::var("AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS")
            .ok()
            .as_deref(),
    )
}

pub fn build_degraded_shell(req: &ContextRequest, reason: &str) -> ContextData {
    amf_metrics::METRICS.inc_counter("context_degraded_shell");
    tracing::info!(
        reason,
        "returning context rules-only shell within context budget"
    );
    assemble_context(req, &ContextSlots::default(), 0, true)
}

fn byrag_retrieve_enabled_from(raw: Option<&str>) -> bool {
    raw.map(|v| {
        !matches!(
            v.trim().to_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        )
    })
    .unwrap_or(true)
}

fn byrag_retrieve_enabled() -> bool {
    byrag_retrieve_enabled_from(
        std::env::var("AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED")
            .ok()
            .as_deref(),
    )
}

pub fn clean_context_text_public(s: &str) -> String {
    clean_context_text(s)
}

pub fn format_context(sections: &[String], max_chars: usize) -> String {
    let mut content = sections
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    if max_chars > 0 && content.chars().count() > max_chars {
        content = truncate_chars(&content, max_chars);
    }
    content
}

fn truncate_chars(content: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if content.chars().count() <= max_chars {
        return content.to_string();
    }
    let suffix = "\n...";
    let suffix_len = suffix.chars().count();
    if max_chars <= suffix_len {
        return content.chars().take(max_chars).collect();
    }
    let head: String = content
        .chars()
        .take(max_chars - suffix_len)
        .collect::<String>()
        .trim_end()
        .to_string();
    format!("{head}{suffix}")
}

fn hit_context_text(hit: &Value) -> String {
    let meta = hit.get("metadata").and_then(|m| m.as_object());
    if let Some(m) = meta {
        let s = m
            .get("subject")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let r = m
            .get("relation")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let o = m.get("obj").and_then(|v| v.as_str()).unwrap_or("").trim();
        if !s.is_empty() && !r.is_empty() && !o.is_empty() {
            return format!("{s} -[{r}]-> {o}");
        }
    }
    for field in ["snippet", "content", "text"] {
        if let Some(s) = hit.get(field).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return clean_context_text(s);
            }
        }
    }
    String::new()
}

fn format_preferences_context(data: Option<&Value>) -> String {
    let Some(data) = data else {
        return String::new();
    };
    let mut lines = vec!["## User Preferences".to_string()];
    match data {
        Value::Object(map) => {
            // Explicit sort makes preference order deterministic even when
            // serde_json `preserve_order` keeps upstream insertion order.
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            for (k, v) in entries.into_iter().take(50) {
                let val = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                lines.push(format!("- {k}: {val}"));
            }
        }
        Value::Array(arr) => {
            for item in arr.iter().take(50) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let key = obj
                    .get("key")
                    .and_then(|v| v.as_str())
                    .or_else(|| obj.get("name").and_then(|v| v.as_str()));
                let value = obj.get("value").or_else(|| obj.get("content"));
                if let (Some(k), Some(v)) = (key, value) {
                    if !k.is_empty() && !v.is_null() {
                        let val = match v {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        };
                        lines.push(format!("- {k}: {val}"));
                    }
                }
            }
        }
        _ => {}
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

fn format_stm_context(data: Option<&Value>) -> String {
    let items = match data {
        Some(Value::Array(arr)) => Some(arr.clone()),
        Some(Value::Object(map)) => map
            .get("items")
            .or_else(|| map.get("summaries"))
            .or_else(|| map.get("results"))
            .and_then(|v| v.as_array())
            .cloned(),
        _ => None,
    };
    let Some(items) = items else {
        return String::new();
    };
    if items.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## Recent Conversation Memory".to_string()];
    for item in items.iter().take(10) {
        let raw = if let Some(obj) = item.as_object() {
            if let Some(s) = obj
                .get("stm_summary")
                .and_then(|v| v.get("final_answer").or_else(|| v.get("summary")))
                .and_then(|v| v.as_str())
            {
                Some(s)
            } else {
                [
                    "final_answer",
                    "summary",
                    "conversation_summary",
                    "content",
                    "snippet",
                ]
                .iter()
                .find_map(|k| obj.get(*k).and_then(|v| v.as_str()))
            }
        } else {
            item.as_str()
        };
        if let Some(s) = raw {
            let cleaned = clean_context_text(s);
            if !cleaned.is_empty() {
                lines.push(format!("- {cleaned}"));
            }
        }
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

fn format_hits_context(title: &str, data: Option<&Value>, include_sources: bool) -> String {
    let hits: Option<&Vec<Value>> = data.and_then(|d| {
        d.get("hits")
            .and_then(|h| h.as_array())
            .or_else(|| d.get("results").and_then(|h| h.as_array()))
            .or_else(|| d.as_array())
    });
    let Some(hits) = hits else {
        return String::new();
    };
    if hits.is_empty() {
        return String::new();
    }
    let mut lines = vec![format!("## {title}")];
    for hit in hits.iter().take(20) {
        let text = hit_context_text(hit);
        if text.is_empty() {
            continue;
        }
        let suffix = if include_sources {
            let path = hit
                .get("path")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            let line = hit
                .get("line")
                .or_else(|| hit.get("line_start"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            if !path.is_empty() && line != 0 {
                format!(" ({path}:{line})")
            } else if !path.is_empty() {
                format!(" ({path})")
            } else {
                String::new()
            }
        } else {
            String::new()
        };
        lines.push(format!("- {text}{suffix}"));
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

fn fill_scope<T: ScopeTarget>(
    mut req: T,
    base_t: &str,
    base_w: &str,
    actor: &Option<String>,
    role: &Option<String>,
) -> T {
    req.set_scope(
        base_t.to_string(),
        base_w.to_string(),
        actor.clone(),
        role.clone(),
    );
    req
}

trait ScopeTarget {
    fn set_scope(&mut self, t: String, w: String, actor: Option<String>, role: Option<String>);
}
impl ScopeTarget for ReadRequest {
    fn set_scope(&mut self, t: String, w: String, actor: Option<String>, role: Option<String>) {
        self.tenant_id = t;
        self.workspace_id = w;
        self.actor_user_id = actor;
        self.actor_role = role;
    }
}
impl ScopeTarget for SearchRequest {
    fn set_scope(&mut self, t: String, w: String, actor: Option<String>, role: Option<String>) {
        self.tenant_id = t;
        self.workspace_id = w;
        self.actor_user_id = actor;
        self.actor_role = role;
    }
}

#[derive(Default)]
struct ContextSlots {
    prefs: Option<Value>,
    stm: Option<Value>,
    sem: Option<Value>,
    graph: Option<Value>,
    wm: Option<Value>,
}

fn planned_counts(req: &ContextRequest) -> (bool, bool, bool, bool, bool) {
    let pref = req.include_preferences
        && !req
            .user_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        && req.preference_limit > 0;
    let stm = req.include_stm
        && !req
            .conversation_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        && req.stm_last_k > 0;
    let sem_top_k = req.semantic_top_k.unwrap_or(req.top_k);
    let sem = !req.query.trim().is_empty() && req.include_semantic && sem_top_k > 0;
    let graph_top_k = req.graph_top_k.unwrap_or(req.top_k);
    let graph = !req.query.trim().is_empty() && req.include_graph && graph_top_k > 0;
    let wm = req.include_wm
        && !req
            .conversation_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty();
    (pref, stm, sem, graph, wm)
}

fn build_retrieve_queries(req: &ContextRequest) -> Vec<RetrieveQuery> {
    let (want_pref, want_stm, want_sem, want_graph, want_wm) = planned_counts(req);
    let mut queries = Vec::new();
    if want_pref {
        let mut q = RetrieveQuery::new("preferences", "read");
        q.tier = Some("preferences".into());
        q.user_id = req.user_id.clone();
        q.limit = Some(req.preference_limit);
        queries.push(q);
    }
    if want_stm {
        let mut q = RetrieveQuery::new("stm", "read");
        q.tier = Some("stm".into());
        q.conversation_id = req.conversation_id.clone();
        q.limit = Some(req.stm_last_k);
        queries.push(q);
    }
    if want_wm {
        let mut q = RetrieveQuery::new("wm", "read");
        q.tier = Some("wm".into());
        q.conversation_id = req.conversation_id.clone();
        queries.push(q);
    }
    if want_sem {
        let mut q = RetrieveQuery::new("semantic", "search");
        q.tier = Some("semantic".into());
        q.tiers = Some(vec!["semantic".into()]);
        q.query = Some(req.query.trim().to_string());
        q.top_k = Some(req.semantic_top_k.unwrap_or(req.top_k));
        queries.push(q);
    }
    if want_graph {
        let mut q = RetrieveQuery::new("graph", "search");
        q.tier = Some("graph".into());
        q.tiers = Some(vec!["graph".into()]);
        q.query = Some(req.query.trim().to_string());
        q.top_k = Some(req.graph_top_k.unwrap_or(req.top_k));
        queries.push(q);
    }
    queries
}

fn fill_from_retrieve_results(results: Vec<RetrieveItemResult>) -> ContextSlots {
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    for item in results {
        // Per-query fail-open: ok=false or missing data leaves that section empty.
        if item.ok {
            if let Some(mut data) = item.data {
                if (item.name == "semantic" || item.name == "graph") && data.is_array() {
                    data = json!({"hits": data});
                }
                map.insert(item.name, data);
            }
        }
    }
    ContextSlots {
        prefs: map.remove("preferences"),
        stm: map.remove("stm"),
        sem: map.remove("semantic"),
        graph: map.remove("graph"),
        wm: map.remove("wm"),
    }
}

/// Build agent-ready context.
///
/// For `byrag_http` with `AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED=true` (default true),
/// issues ONE HTTP `/v1/memory/retrieve` round trip (at most ONE backend `retrieve()`
/// call, 0 fallback calls on success). On 404/501 or when disabled, falls back to
/// <=4 concurrent per-tier read/search calls. Never invokes an LLM.
///
/// Deterministic prefix order for SGLang prefix caching:
/// fixed system prompt + Memory Use Rules -> preferences -> semantic/graph ->
/// volatile STM/WM last. `max_chars` is strictly enforced on the final string.
pub async fn build_context_for(
    backend: &dyn MemoryBackend,
    req: ContextRequest,
) -> Result<ContextData, BackendError> {
    build_context_for_with_timeout_ms(backend, req, context_retrieve_timeout_ms()).await
}

pub async fn build_context_for_with_timeout_ms(
    backend: &dyn MemoryBackend,
    req: ContextRequest,
    raw_timeout_ms: u64,
) -> Result<ContextData, BackendError> {
    require_scope(&req.tenant_id, &req.workspace_id)?;

    let use_batch = backend.name() == "byrag_http" && byrag_retrieve_enabled();
    let timeout_ms = clamp_context_retrieve_timeout_ms(raw_timeout_ms);
    let budget = Duration::from_millis(timeout_ms);
    let start = std::time::Instant::now();

    if use_batch {
        let queries = build_retrieve_queries(&req);
        if queries.is_empty() {
            return Ok(assemble_context(&req, &ContextSlots::default(), 0, false));
        }
        let req_retrieve = RetrieveRequest {
            tenant_id: req.tenant_id.clone(),
            workspace_id: req.workspace_id.clone(),
            actor_user_id: req.actor_user_id.clone(),
            actor_role: req.actor_role.clone(),
            timeout_ms: Some(timeout_ms),
            queries,
        };
        match tokio::time::timeout(budget, backend.retrieve(req_retrieve)).await {
            Ok(Ok(data)) => {
                let slots = fill_from_retrieve_results(data.results);
                amf_metrics::METRICS.inc_counter("context_retrieve_batch_success");
                let partial_failed = slots_has_failure(&req, &slots);
                if partial_failed {
                    amf_metrics::METRICS.inc_counter("context_retrieve_partial_degraded");
                }
                return Ok(assemble_context(&req, &slots, 1, partial_failed));
            }
            Ok(Err(e)) if e.status == 404 || e.status == 501 => {
                amf_metrics::METRICS.inc_counter("context_retrieve_fanout_fallback");
                tracing::info!(
                    status = e.status,
                    "batch retrieve unavailable; using <=4 concurrent per-tier calls"
                );
            }
            Ok(Err(e)) => {
                if e.status == 401 || e.status == 403 {
                    return Err(e);
                }
                if req.fail_open {
                    amf_metrics::METRICS.inc_counter("context_retrieve_batch_failed_open");
                    tracing::warn!(status = e.status, "batch retrieve failed; failing open");
                    return Ok(assemble_context(&req, &ContextSlots::default(), 1, true));
                }
                return Err(e);
            }
            Err(_elapsed) => {
                if req.fail_open {
                    amf_metrics::METRICS.inc_counter("context_retrieve_timeout_failed_open");
                    tracing::warn!(timeout_ms, "batch retrieve timed out; failing open");
                    return Ok(assemble_context(&req, &ContextSlots::default(), 1, true));
                }
                return Err(BackendError::new(
                    504,
                    format!("BY_RAG retrieve timed out after {timeout_ms}ms"),
                ));
            }
        }
    }

    let remaining = budget
        .checked_sub(start.elapsed())
        .unwrap_or(Duration::ZERO);
    match tokio::time::timeout(remaining, build_context_fanout(backend, req.clone())).await {
        Ok(res) => res,
        Err(_) if req.fail_open => {
            amf_metrics::METRICS.inc_counter("context_fanout_timeout_failed_open");
            Ok(assemble_context(&req, &ContextSlots::default(), 0, true))
        }
        Err(_) => Err(BackendError::new(
            504,
            format!("BY_RAG context fan-out timed out after {timeout_ms}ms"),
        )),
    }
}

async fn build_context_fanout(
    backend: &dyn MemoryBackend,
    req: ContextRequest,
) -> Result<ContextData, BackendError> {
    let (want_pref, want_stm, want_sem, want_graph, _want_wm) = planned_counts(&req);

    let pref_fut = async {
        if !want_pref {
            return None;
        }
        Some(
            backend
                .read(fill_scope(
                    ReadRequest {
                        tenant_id: String::new(),
                        workspace_id: String::new(),
                        tier: "preferences".into(),
                        conversation_id: None,
                        task_id: None,
                        user_id: req.user_id.clone(),
                        key: None,
                        query: None,
                        limit: Some(req.preference_limit),
                        top_k: None,
                        scopes: None,
                        actor_user_id: None,
                        actor_role: None,
                    },
                    &req.tenant_id,
                    &req.workspace_id,
                    &req.actor_user_id,
                    &req.actor_role,
                ))
                .await,
        )
    };
    let stm_fut = async {
        if !want_stm {
            return None;
        }
        Some(
            backend
                .read(fill_scope(
                    ReadRequest {
                        tenant_id: String::new(),
                        workspace_id: String::new(),
                        tier: "stm".into(),
                        conversation_id: req.conversation_id.clone(),
                        task_id: None,
                        user_id: None,
                        key: None,
                        query: None,
                        limit: Some(req.stm_last_k),
                        top_k: None,
                        scopes: None,
                        actor_user_id: None,
                        actor_role: None,
                    },
                    &req.tenant_id,
                    &req.workspace_id,
                    &req.actor_user_id,
                    &req.actor_role,
                ))
                .await,
        )
    };
    let sem_top_k = req.semantic_top_k.unwrap_or(req.top_k);
    let sem_fut = async {
        if !want_sem {
            return None;
        }
        Some(
            backend
                .search(fill_scope(
                    SearchRequest {
                        tenant_id: String::new(),
                        workspace_id: String::new(),
                        query: req.query.trim().to_string(),
                        top_k: sem_top_k,
                        tiers: Some(vec!["semantic".into()]),
                        scopes: None,
                        memory_kinds: None,
                        path_prefixes: None,
                        actor_user_id: None,
                        actor_role: None,
                    },
                    &req.tenant_id,
                    &req.workspace_id,
                    &req.actor_user_id,
                    &req.actor_role,
                ))
                .await,
        )
    };
    let graph_top_k = req.graph_top_k.unwrap_or(req.top_k);
    let graph_fut = async {
        if !want_graph {
            return None;
        }
        Some(
            backend
                .search(fill_scope(
                    SearchRequest {
                        tenant_id: String::new(),
                        workspace_id: String::new(),
                        query: req.query.trim().to_string(),
                        top_k: graph_top_k,
                        tiers: Some(vec!["graph".into()]),
                        scopes: None,
                        memory_kinds: None,
                        path_prefixes: None,
                        actor_user_id: None,
                        actor_role: None,
                    },
                    &req.tenant_id,
                    &req.workspace_id,
                    &req.actor_user_id,
                    &req.actor_role,
                ))
                .await,
        )
    };

    // `join!` polls all four concurrently without spawning extra tasks (<=4 calls).
    let (pref, stm, sem, graph) = join!(pref_fut, stm_fut, sem_fut, graph_fut);
    let calls = [want_pref, want_stm, want_sem, want_graph]
        .into_iter()
        .filter(|x| *x)
        .count();
    let mut degraded = false;

    let unwrap_res = |r: Option<Result<Value, BackendError>>,
                      name: &str,
                      degraded: &mut bool|
     -> Result<Option<Value>, BackendError> {
        match r {
            Some(Ok(v)) => Ok(Some(v)),
            Some(Err(e)) => {
                if req.fail_open {
                    *degraded = true;
                    tracing::warn!(
                        section = name,
                        status = e.status,
                        "context fan-out failed open"
                    );
                    Ok(None)
                } else {
                    Err(e)
                }
            }
            None => Ok(None),
        }
    };

    let slots = ContextSlots {
        prefs: unwrap_res(pref, "preferences", &mut degraded)?,
        stm: unwrap_res(stm, "stm", &mut degraded)?,
        sem: unwrap_res(sem, "semantic", &mut degraded)?,
        graph: unwrap_res(graph, "graph", &mut degraded)?,
        wm: None,
    };
    Ok(assemble_context(&req, &slots, calls.min(4), degraded))
}

fn slots_have_degraded_flags(slots: &ContextSlots) -> bool {
    [
        &slots.prefs,
        &slots.stm,
        &slots.sem,
        &slots.graph,
        &slots.wm,
    ]
    .into_iter()
    .flatten()
    .any(|v| v.get("degraded").and_then(Value::as_bool).unwrap_or(false))
}

fn slots_has_failure(req: &ContextRequest, slots: &ContextSlots) -> bool {
    let (pref, stm, sem, graph, wm) = planned_counts(req);
    (pref && slots.prefs.is_none())
        || (stm && slots.stm.is_none())
        || (sem && slots.sem.is_none())
        || (graph && slots.graph.is_none())
        || (wm && slots.wm.is_none())
        || slots_have_degraded_flags(slots)
}

fn assemble_context(
    req: &ContextRequest,
    slots: &ContextSlots,
    backend_calls: usize,
    degraded: bool,
) -> ContextData {
    let mut sections: Vec<String> = Vec::new();
    if let Some(sp) = req
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(sp.to_string());
    }
    sections.push(SDK_MEMORY_CONTEXT_RULES.trim().to_string());

    // Stable memory prefix first (preferences, then semantic + graph).
    let pref_text = format_preferences_context(slots.prefs.as_ref());
    if !pref_text.is_empty() {
        sections.push(pref_text);
    }
    let sem_text = format_hits_context(
        "Relevant Semantic Facts",
        slots.sem.as_ref(),
        req.include_sources,
    );
    if !sem_text.is_empty() {
        sections.push(sem_text);
    }
    let graph_text =
        format_hits_context("Knowledge Graph", slots.graph.as_ref(), req.include_sources);
    if !graph_text.is_empty() {
        sections.push(graph_text);
    }
    // Volatile sections last so prefix cache blocks stay reusable.
    let stm_text = format_stm_context(slots.stm.as_ref());
    if !stm_text.is_empty() {
        sections.push(stm_text);
    }
    let wm_text = format_hits_context("Working Memory", slots.wm.as_ref(), false);
    if !wm_text.is_empty() {
        sections.push(wm_text);
    }

    let content = format_context(&sections, req.max_chars);
    let prompt_chars = content.chars().count();
    amf_metrics::METRICS.inc_counter("context_prefix_stable_total");
    if backend_calls == 1 {
        amf_metrics::METRICS.inc_counter("context_backend_calls_1_total");
    }
    ContextData {
        messages: messages_value(&content)
            .as_array()
            .cloned()
            .unwrap_or_default(),
        content,
        backend_calls,
        prefix_stable: true,
        prompt_chars,
        degraded,
    }
}

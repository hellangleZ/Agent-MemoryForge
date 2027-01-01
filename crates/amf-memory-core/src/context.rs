use crate::entry_expired;
use amf_contract::*;
use amf_index::clean_context_text;
use futures::join;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

/// Budget priority for deterministic section selection. Lower values survive
/// tighter `max_chars` budgets so stable rules/preferences/facts are not crowded
/// out by volatile STM/WM.
const SECTION_PRIORITY: [&str; 7] = [
    "rules",
    "preferences",
    "semantic",
    "graph",
    "stm",
    "wm",
    "sources",
];

fn section_priority(name: &str) -> usize {
    SECTION_PRIORITY
        .iter()
        .position(|v| *v == name)
        .unwrap_or(SECTION_PRIORITY.len())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SectionKind {
    Preferences,
    Semantic,
    Graph,
    Stm,
    Wm,
}

impl SectionKind {
    fn name(self) -> &'static str {
        match self {
            Self::Preferences => "preferences",
            Self::Semantic => "semantic",
            Self::Graph => "graph",
            Self::Stm => "stm",
            Self::Wm => "wm",
        }
    }
}

struct BudgetSection {
    kind: SectionKind,
    items: Vec<(String, String)>,
    priority: usize,
}

impl BudgetSection {
    fn new(kind: SectionKind, items: Vec<(String, String)>) -> Self {
        Self {
            priority: section_priority(kind.name()),
            kind,
            items,
        }
    }

    fn render_with_budget(&self, include_sources: bool, max_chars: Option<usize>) -> String {
        let mut lines = vec![format!("## {}", self.header())];
        for (text, cite) in &self.items {
            let line = if include_sources && !cite.is_empty() {
                format!("{text}{cite}")
            } else {
                text.clone()
            };
            if let Some(cap) = max_chars {
                let used: usize = lines.iter().map(|l: &String| l.chars().count() + 1).sum();
                let remaining = cap.saturating_sub(used);
                if line.chars().count() > remaining {
                    if remaining > 8 && !lines.is_empty() {
                        let take = remaining.saturating_sub(5);
                        let head: String = line.chars().take(take).collect();
                        lines.push(format!("{} ...", head.trim_end()));
                    }
                    break;
                }
            }
            lines.push(line);
        }
        if lines.len() > 1 {
            lines.join("\n")
        } else {
            String::new()
        }
    }

    fn render(&self, include_sources: bool) -> String {
        self.render_with_budget(include_sources, None)
    }

    fn header(&self) -> &'static str {
        match self.kind {
            SectionKind::Preferences => "User Preferences",
            SectionKind::Semantic => "Relevant Semantic Facts",
            SectionKind::Graph => "Relation Triple Memory",
            SectionKind::Stm => "Recent Conversation Memory",
            SectionKind::Wm => "Working Memory",
        }
    }
}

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
    if let Some(m) = meta {
        if let Some(content) = m.get("content").and_then(|v| v.as_str()) {
            let cleaned = clean_context_text(content);
            if !cleaned.is_empty() {
                return cleaned;
            }
        }
    }
    String::new()
}

fn stable_source_id(hit: &Value) -> String {
    if let Some(id) = hit
        .get("entry_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        return format!("am:entry:{id}");
    }
    if let Some(id) = hit
        .get("metadata")
        .and_then(|m| m.get("id"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
    {
        return format!("am:entry:{id}");
    }
    let path = hit
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let line = hit
        .get("line")
        .or_else(|| hit.get("line_start"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    format!("am:source:{path}:{line}")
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

fn preference_lines(data: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let pref_data = match data {
        Some(Value::Object(obj)) if obj.contains_key("hits") || obj.contains_key("results") => {
            let hits = obj
                .get("hits")
                .or_else(|| obj.get("results"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Value::Array(
                hits.into_iter()
                    .filter(|h| !entry_expired_value(h))
                    .collect(),
            )
        }
        Some(Value::Array(items)) => {
            let filtered: Vec<Value> = items
                .iter()
                .filter(|item| !entry_expired_value(item))
                .cloned()
                .collect();
            Value::Array(filtered)
        }
        Some(Value::Object(map)) => {
            let filtered: serde_json::Map<String, Value> = map
                .iter()
                .filter(|(k, _)| {
                    !k.ends_with("_at_s")
                        && !matches!(
                            k.as_str(),
                            "expires_at_s"
                                | "ttl_s"
                                | "degraded"
                                | "score"
                                | "path"
                                | "line"
                                | "entry_id"
                                | "snippet"
                                | "content"
                        )
                        && !k.starts_with("am:")
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            Value::Object(filtered)
        }
        other => other.cloned().unwrap_or(Value::Null),
    };
    if entry_expired_value(&pref_data) {
        return out;
    }
    let mut pref_out: Vec<String> = format_preferences_context(Some(&pref_data))
        .lines()
        .skip(1)
        .filter(|line| seen.insert(line.to_string()))
        .map(str::to_string)
        .collect();
    pref_out.sort_by(|a, b| {
        let ka = a.trim_start_matches("- ").split(':').next().unwrap_or("");
        let kb = b.trim_start_matches("- ").split(':').next().unwrap_or("");
        ka.cmp(kb)
    });
    out.extend(pref_out);
    out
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

fn stm_lines(data: Option<&Value>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let stm_data = match data {
        Some(Value::Array(items)) => Value::Array(
            items
                .iter()
                .filter(|item| !entry_expired_value(item))
                .cloned()
                .collect(),
        ),
        Some(Value::Object(map)) => {
            let mut copy = map.clone();
            for key in ["items", "summaries", "results"] {
                if let Some(Value::Array(items)) = copy.get(key).cloned() {
                    copy.insert(
                        key.to_string(),
                        Value::Array(
                            items
                                .iter()
                                .filter(|item| !entry_expired_value(item))
                                .cloned()
                                .collect(),
                        ),
                    );
                }
            }
            Value::Object(copy)
        }
        other => other.cloned().unwrap_or(Value::Null),
    };
    for line in format_stm_context(Some(&stm_data)).lines().skip(1) {
        if seen.insert(line.to_string()) {
            out.push(line.to_string());
        }
    }
    out
}

fn hit_lines(hits: &[Value], include_sources: bool) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut seen_text = std::collections::HashSet::new();
    let mut seen_ids = std::collections::HashSet::new();
    for hit in hits.iter().take(20) {
        let raw_text = hit_context_text(hit);
        if raw_text.is_empty() || entry_expired_value(hit) {
            continue;
        }
        let source_id = stable_source_id(hit);
        if !seen_text.insert(raw_text.clone()) || !seen_ids.insert(source_id.clone()) {
            continue;
        }
        let cite = if include_sources {
            format!(" [{source_id}]")
        } else {
            String::new()
        };
        out.push((format!("- {raw_text}"), cite));
    }
    out
}

fn wm_lines(data: Option<&Value>, include_sources: bool) -> Vec<(String, String)> {
    if let Some(obj) = data.and_then(Value::as_object) {
        if obj.contains_key("hits") || obj.contains_key("results") {
            let hits: Vec<Value> = obj
                .get("hits")
                .or_else(|| obj.get("results"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            return hit_lines(&hits, include_sources);
        }
        let inner = obj.get("state").and_then(Value::as_object).unwrap_or(obj);
        let mut entries: Vec<_> = inner
            .iter()
            .filter(|(k, v)| {
                !k.starts_with('_')
                    && !matches!(
                        k.as_str(),
                        "metadata"
                            | "expires_at_s"
                            | "ttl_s"
                            | "degraded"
                            | "created_at"
                            | "updated_at"
                    )
                    && !v.is_null()
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(b.0));
        return entries
            .into_iter()
            .take(50)
            .map(|(k, v)| {
                let val = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (format!("- {k}: {val}"), String::new())
            })
            .collect();
    }
    if let Some(arr) = data.and_then(Value::as_array) {
        return hit_lines(arr, include_sources);
    }
    Vec::new()
}

fn entry_expired_value(hit: &Value) -> bool {
    if let Some(meta) = hit.get("metadata").and_then(|m| m.as_object()) {
        if entry_expired(meta) {
            return true;
        }
    }
    hit.as_object().is_some_and(entry_expired)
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
            .task_id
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
        q.task_id = req.task_id.clone();
        q.user_id = req.user_id.clone();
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
/// volatile STM/WM last. `prefix_stable` is false whenever retrieval is degraded,
/// dynamic planner/volatile sections were selected, or sources were requested.
/// WM requires an explicit `task_id`; without it the WM lane is intentionally skipped.
/// `max_chars` is strictly enforced on the final string.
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
                let failed_names: Vec<String> = data
                    .results
                    .iter()
                    .filter(|r| !r.ok)
                    .map(|r| r.name.clone())
                    .collect();
                let slots = fill_from_retrieve_results(data.results);
                amf_metrics::METRICS.inc_counter("context_retrieve_batch_success");
                let partial_failed = !failed_names.is_empty() || slots_have_degraded_flags(&slots);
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
    let (want_pref, want_stm, want_sem, want_graph, want_wm) = planned_counts(&req);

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

    let wm_fut = async {
        if !want_wm {
            return None;
        }
        Some(
            backend
                .read(fill_scope(
                    ReadRequest {
                        tenant_id: String::new(),
                        workspace_id: String::new(),
                        tier: "wm".into(),
                        conversation_id: None,
                        task_id: req.task_id.clone(),
                        user_id: req.user_id.clone(),
                        key: None,
                        query: None,
                        limit: None,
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

    // `join!` polls all lanes concurrently without spawning extra tasks.
    let (pref, stm, sem, graph, wm) = join!(pref_fut, stm_fut, sem_fut, graph_fut, wm_fut);
    let calls = [want_pref, want_stm, want_sem, want_graph, want_wm]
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
                // Auth failures (401/403) must never fail open into degraded 200
                // context; only transient/5xx/timeouts fail open.
                if req.fail_open && e.status != 401 && e.status != 403 {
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
        wm: unwrap_res(wm, "wm", &mut degraded)?,
    };
    // WM is only read with an explicit task_id; record when it was skipped.
    let wm_intentionally_skipped = req.include_wm
        && req
            .task_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty();
    if wm_intentionally_skipped {
        tracing::info!("context WM lane skipped: include_wm=true requires task_id");
    }
    Ok(assemble_context(&req, &slots, calls, degraded))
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

fn assemble_context(
    req: &ContextRequest,
    slots: &ContextSlots,
    backend_calls: usize,
    degraded: bool,
) -> ContextData {
    let mut fixed_lines = Vec::new();
    if let Some(sp) = req
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        fixed_lines.push(sp.to_string());
    }
    fixed_lines.push(SDK_MEMORY_CONTEXT_RULES.trim().to_string());
    let fixed_prefix = fixed_lines.join("\n\n");

    let hits_of = |data: Option<&Value>| -> Vec<Value> {
        data.and_then(|d| {
            d.get("hits")
                .and_then(|h| h.as_array())
                .or_else(|| d.get("results").and_then(|h| h.as_array()))
                .or_else(|| d.as_array())
        })
        .cloned()
        .unwrap_or_default()
    };

    // Cross-section deduplication: keep first occurrence in canonical priority order
    // (preferences -> semantic -> graph -> STM -> WM) so repeated facts never crowd
    // out distinct memories under tight budgets.
    let mut seen_global = std::collections::HashSet::new();
    let mut dedup = |items: Vec<(String, String)>| -> Vec<(String, String)> {
        items
            .into_iter()
            .filter(|(text, _)| {
                let key = text.trim_start_matches('-').trim().to_lowercase();
                !key.is_empty() && seen_global.insert(key)
            })
            .collect()
    };

    let mut budget_sections: Vec<BudgetSection> = Vec::new();
    let pref_items = dedup(
        preference_lines(slots.prefs.as_ref())
            .into_iter()
            .map(|l| (l, String::new()))
            .collect(),
    );
    if !pref_items.is_empty() {
        budget_sections.push(BudgetSection::new(SectionKind::Preferences, pref_items));
    }
    let sem_items = dedup(hit_lines(&hits_of(slots.sem.as_ref()), req.include_sources));
    if !sem_items.is_empty() {
        budget_sections.push(BudgetSection::new(SectionKind::Semantic, sem_items));
    }
    let graph_items = dedup(hit_lines(
        &hits_of(slots.graph.as_ref()),
        req.include_sources,
    ));
    if !graph_items.is_empty() {
        budget_sections.push(BudgetSection::new(SectionKind::Graph, graph_items));
    }
    let stm_items = dedup(
        stm_lines(slots.stm.as_ref())
            .into_iter()
            .map(|l| (l, String::new()))
            .collect(),
    );
    if !stm_items.is_empty() {
        budget_sections.push(BudgetSection::new(SectionKind::Stm, stm_items));
    }
    let wm_items = dedup(wm_lines(slots.wm.as_ref(), req.include_sources));
    if !wm_items.is_empty() {
        budget_sections.push(BudgetSection::new(SectionKind::Wm, wm_items));
    }

    if req.max_chars == 0 {
        return ContextData {
            messages: messages_value("").as_array().cloned().unwrap_or_default(),
            content: String::new(),
            backend_calls,
            prefix_stable: false,
            prompt_chars: 0,
            degraded,
            state: "empty".to_string(),
        };
    }

    // Budget selection: stable sections (preferences, semantic, graph) are fitted
    // first in priority order so they are never crowded out by volatile STM/WM.
    // Volatile lanes are only admitted whole and only when they preserve at least
    // 10% budget headroom; any omitted or partially fitted content marks `truncated`.
    let fixed_chars = fixed_prefix.chars().count();
    let mut used = fixed_chars.min(req.max_chars);
    let mut chosen: Vec<Option<Vec<(String, String)>>> = vec![None; budget_sections.len()];
    let mut truncated = fixed_chars > req.max_chars;

    let candidates: Vec<usize> = (0..budget_sections.len()).collect();
    let mut ordered = candidates.clone();
    ordered.sort_by_key(|&i| {
        let sec = &budget_sections[i];
        let volatile = matches!(sec.kind, SectionKind::Stm | SectionKind::Wm);
        (volatile as usize, sec.priority, i)
    });

    for i in ordered {
        let sec = &budget_sections[i];
        let volatile = matches!(sec.kind, SectionKind::Stm | SectionKind::Wm);
        let remaining = req.max_chars.saturating_sub(used);
        let cap = if volatile {
            let headroom = (req.max_chars / 10).max(1);
            remaining.saturating_sub(headroom)
        } else {
            remaining
        };
        let sep = if used == 0 { 0 } else { 2 };
        let header_len: usize = format!("## {}", sec.header()).chars().count();
        if sep + header_len > cap {
            truncated = true;
            continue;
        }
        let full = sec.render(req.include_sources);
        let full_len = full.chars().count() + sep;
        let is_volatile_full_only = volatile;
        if full_len <= cap {
            used += full_len;
            chosen[i] = Some(sec.items.clone());
            continue;
        }
        if is_volatile_full_only {
            truncated = true;
            continue;
        }
        // Stable sections may be admitted as a line-bounded prefix that keeps the header.
        let mut keep: Vec<(String, String)> = Vec::new();
        let mut running = sep + header_len;
        let mut broke = false;
        for item in &sec.items {
            let mut line = item.0.clone();
            if req.include_sources && !item.1.is_empty() {
                let with_cite = format!("{}{}", item.0, item.1);
                if running + 1 + with_cite.chars().count() <= cap {
                    line = with_cite;
                }
            }
            let cost = 1 + line.chars().count();
            if running + cost <= cap {
                running += cost;
                keep.push((line, String::new()));
            } else {
                broke = true;
                break;
            }
        }
        if keep.is_empty() {
            // Try a bounded excerpt of the first item so semantic facts still surface.
            if let Some(first) = sec.items.first() {
                let avail = cap.saturating_sub(sep + header_len + 2);
                if avail >= 12 {
                    let head: String = first.0.chars().take(avail.saturating_sub(4)).collect();
                    keep.push((format!("{} ...", head.trim_end()), String::new()));
                    running = sep + header_len + 1 + keep[0].0.chars().count();
                    broke = true;
                }
            }
        }
        if !keep.is_empty() {
            used = running.min(req.max_chars);
            chosen[i] = Some(keep);
        }
        let _ = broke;
        truncated = true;
    }

    let mut sections = Vec::new();
    if used >= fixed_chars {
        sections.push(fixed_prefix.clone());
    } else {
        sections.push(truncate_chars(&fixed_prefix, used.max(1)));
    }
    // Render in canonical stable order regardless of fitting order.
    for (i, sec) in budget_sections.iter().enumerate() {
        if let Some(items) = &chosen[i] {
            let sec_view = BudgetSection::new(sec.kind, items.clone());
            let rendered = sec_view.render(req.include_sources);
            if !rendered.is_empty() {
                sections.push(rendered);
            }
        }
    }
    let content = format_context(&sections, req.max_chars);
    let prompt_chars = content.chars().count();
    let wm_intentionally_skipped = req.include_wm
        && req
            .task_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty();
    let volatile_requested = req.include_stm || req.include_wm;
    let all_sections_selected = chosen.iter().all(Option::is_some);
    let rendered_memory = budget_sections
        .iter()
        .enumerate()
        .any(|(i, _)| chosen[i].as_ref().is_some_and(|items| !items.is_empty()));
    let prefix_stable = !degraded
        && !volatile_requested
        && !req.include_sources
        && !wm_intentionally_skipped
        && !truncated
        && all_sections_selected
        && rendered_memory
        && prompt_chars > 0
        && prompt_chars <= req.max_chars;
    if prefix_stable {
        amf_metrics::METRICS.inc_counter("context_prefix_stable_total");
    }
    if backend_calls == 1 {
        amf_metrics::METRICS.inc_counter("context_backend_calls_1_total");
    }
    let state = if degraded {
        "degraded"
    } else if !rendered_memory || prompt_chars == 0 {
        "empty"
    } else {
        "ok"
    };
    ContextData {
        messages: messages_value(&content)
            .as_array()
            .cloned()
            .unwrap_or_default(),
        content,
        backend_calls,
        prefix_stable,
        prompt_chars,
        degraded,
        state: state.to_string(),
    }
}

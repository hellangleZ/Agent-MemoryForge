use crate::entry_expired;
use amf_contract::*;
use futures::join;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;

pub const DEFAULT_BYRAG_RETRIEVE_TIMEOUT_MS: u64 = 2700;
pub const MIN_BYRAG_RETRIEVE_TIMEOUT_MS: u64 = 300;
pub const MAX_BYRAG_RETRIEVE_TIMEOUT_MS: u64 = 3000;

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
    amf_index::clean_context_text(s)
}

pub fn format_context(sections: &[String], max_chars: usize) -> String {
    let content = sections
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    truncate_chars(&content, max_chars)
}

/// Python `MemoryClient.build_context`: `max_chars == 0` means unlimited; otherwise
/// slice the first `max_chars` Unicode characters, `.rstrip()`, and append `"\n..."`.
fn truncate_chars(content: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return content.to_string();
    }
    let mut it = content.chars();
    let head: String = (&mut it).take(max_chars).collect();
    if it.next().is_none() {
        return content.to_string();
    }
    let head = head.trim_end_matches(char::is_whitespace);
    format!("{head}\n...")
}

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_str_value(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(b)) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Some(other) => other.to_string(),
    }
}

static PY_COMMENT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?s)<!--\s*am:entry\b.*?-->").unwrap());
static PY_METADATA_KEY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r#""(?:created_at|entry_id|memory_kind|source|tenant_id|workspace_id|score)"\s*:"#)
        .unwrap()
});

/// Python `agent_memory_lib.client._clean_context_text` (matches `.strip(" …")`).
fn clean_sdk_context_text(value: &str) -> String {
    let mut text = PY_COMMENT_RE.replace_all(value, "").to_string();
    if let Some(idx) = text.rfind("-->") {
        text = text[idx + 3..].to_string();
    }
    if !text.contains("-[") {
        text = text.replace(['[', ']'], "");
    }
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if PY_METADATA_KEY_RE.is_match(&text) {
        return String::new();
    }
    text.trim_matches(|c: char| c.is_whitespace() || c == '…')
        .to_string()
}

fn hit_context_text(hit: &Value) -> String {
    if !hit.is_object() {
        return clean_sdk_context_text(&py_str_value(Some(hit)));
    }
    if let Some(m) = hit.get("metadata").and_then(|m| m.as_object()) {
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
    let raw = hit
        .get("snippet")
        .filter(|v| py_truthy(v))
        .or_else(|| hit.get("content").filter(|v| py_truthy(v)))
        .or_else(|| hit.get("text").filter(|v| py_truthy(v)));
    match raw {
        Some(v) => clean_sdk_context_text(&py_str_value(Some(v))),
        None => String::new(),
    }
}

/// Python `_format_hit_source`: `path:line` (line falls back to `line_start`).
fn format_hit_source(hit: &Value) -> String {
    let path = hit
        .get("path")
        .map(|v| py_str_value(Some(v)))
        .unwrap_or_default();
    let path = path.trim();
    let line = hit
        .get("line")
        .filter(|v| py_truthy(v))
        .or_else(|| hit.get("line_start").filter(|v| py_truthy(v)));
    match line {
        Some(l) if !path.is_empty() => format!("{path}:{}", py_str_value(Some(l))),
        _ => path.to_string(),
    }
}

fn unwrap_data(value: &Value) -> &Value {
    if value.get("status").and_then(Value::as_str).is_some() {
        if let Some(data) = value.get("data") {
            return data;
        }
    }
    value
}

/// Python `file_first.py` only expires WM. Guard local `entry_expired` with a
/// section/metadata tier check so pre-W2 `local.rs` cannot drop non-WM hits here.
fn item_expired_for_section(item: &Value, section: &str) -> bool {
    if section != "wm" {
        return false;
    }
    if let Some(meta) = item.get("metadata").and_then(Value::as_object) {
        if entry_expired(meta) {
            return true;
        }
    }
    item.as_object().is_some_and(entry_expired)
}

fn format_preferences_section(data: Option<&Value>) -> String {
    let Some(raw) = data else {
        return String::new();
    };
    let data = unwrap_data(raw);
    if !py_truthy(data) {
        return String::new();
    }
    let mut lines = vec!["## User Preferences".to_string()];
    match data {
        Value::Object(map) => {
            for (k, v) in map.iter().take(50) {
                if item_expired_for_section(v, "preferences") {
                    continue;
                }
                lines.push(format!("- {k}: {}", py_str_value(Some(v))));
            }
        }
        Value::Array(arr) => {
            for item in arr.iter().take(50) {
                if item_expired_for_section(item, "preferences") {
                    continue;
                }
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let key = obj
                    .get("key")
                    .filter(|v| py_truthy(v))
                    .or_else(|| obj.get("name").filter(|v| py_truthy(v)));
                let value = obj
                    .get("value")
                    .filter(|v| py_truthy(v))
                    .or_else(|| obj.get("content"));
                if let (Some(k), Some(v)) = (key, value) {
                    if !v.is_null() {
                        lines.push(format!(
                            "- {}: {}",
                            py_str_value(Some(k)),
                            py_str_value(Some(v))
                        ));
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

fn format_stm_section(data: Option<&Value>) -> String {
    let Some(raw) = data else {
        return String::new();
    };
    let data = unwrap_data(raw);
    let Some(items) = data.as_array() else {
        return String::new();
    };
    if items.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## Recent Conversation Memory".to_string()];
    for item in items.iter().take(10) {
        if item_expired_for_section(item, "stm") {
            continue;
        }
        let raw_text = if let Some(obj) = item.as_object() {
            [
                "final_answer",
                "summary",
                "conversation_summary",
                "content",
                "snippet",
            ]
            .iter()
            .filter_map(|k| obj.get(*k))
            .find(|v| py_truthy(v))
            .map(|v| py_str_value(Some(v)))
            .unwrap_or_default()
        } else {
            py_str_value(Some(item))
        };
        let cleaned = clean_sdk_context_text(&raw_text);
        if !cleaned.is_empty() {
            lines.push(format!("- {cleaned}"));
        }
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

fn format_hits_section(
    title: &str,
    data: Option<&Value>,
    include_sources: bool,
    tier: &str,
) -> String {
    let Some(raw) = data else {
        return String::new();
    };
    let data = unwrap_data(raw);
    let arr = match data {
        Value::Object(map) => map
            .get("hits")
            .or_else(|| map.get("results"))
            .and_then(Value::as_array),
        Value::Array(a) => Some(a),
        _ => None,
    };
    let Some(hits) = arr else {
        return String::new();
    };
    if hits.is_empty() {
        return String::new();
    }
    let mut lines = vec![format!("## {title}")];
    for hit in hits.iter().take(20) {
        if item_expired_for_section(hit, tier) {
            continue;
        }
        let text = hit_context_text(hit);
        if text.is_empty() {
            continue;
        }
        let source = if include_sources {
            format_hit_source(hit)
        } else {
            String::new()
        };
        let suffix = if source.is_empty() {
            String::new()
        } else {
            format!(" ({source})")
        };
        lines.push(format!("- {text}{suffix}"));
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

fn format_wm_section(data: Option<&Value>, include_sources: bool) -> String {
    let Some(raw) = data else {
        return String::new();
    };
    let data = unwrap_data(raw);
    if !py_truthy(data) {
        return String::new();
    }
    if item_expired_for_section(data, "wm") {
        return String::new();
    }
    if let Some(obj) = data.as_object() {
        if obj.contains_key("hits") || obj.contains_key("results") || obj.get("state").is_some() {
            if obj.contains_key("state")
                && !obj.contains_key("hits")
                && !obj.contains_key("results")
            {
                let state = obj.get("state").unwrap_or(data);
                return format_wm_section(Some(state), include_sources);
            }
            return format_hits_section("Working Memory", Some(data), include_sources, "wm");
        }
        let mut entries: Vec<_> = obj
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
        let mut lines = vec!["## Working Memory".to_string()];
        for (k, v) in entries.into_iter().take(50) {
            if item_expired_for_section(v, "wm") {
                continue;
            }
            lines.push(format!("- {k}: {}", py_str_value(Some(v))));
        }
        return if lines.len() > 1 {
            lines.join("\n")
        } else {
            String::new()
        };
    }
    format_hits_section("Working Memory", Some(data), include_sources, "wm")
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
        q.user_id = req.user_id.clone();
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
/// Canonical Python `MemoryClient.build_context` section order:
/// system prompt -> Memory Use Rules -> preferences -> STM -> semantic -> graph.
/// `prefix_stable` is false whenever retrieval is degraded, STM/WM were selected,
/// sources were requested, or truncation occurred.
/// WM requires an explicit `task_id`; without it the WM lane is intentionally skipped.
/// `max_chars == 0` means unlimited; otherwise Python slices `max_chars` characters,
/// trims trailing whitespace, and appends `"\n..."`.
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
            ..Default::default()},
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
                        user_id: req.user_id.clone(),
                        key: None,
                        query: None,
                        limit: Some(req.stm_last_k),
                        top_k: None,
                        scopes: None,
                        actor_user_id: None,
                        actor_role: None,
            ..Default::default()},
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
            ..Default::default()},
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
            ..Default::default()},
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
            ..Default::default()},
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
    // Python `MemoryClient.build_context` canonical section order:
    // system_prompt -> Memory Use Rules -> Preferences -> STM -> Semantic -> Graph.
    let mut sections = Vec::new();
    if let Some(sp) = req
        .system_prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        sections.push(sp.to_string());
    }
    sections.push(SDK_MEMORY_CONTEXT_RULES.trim().to_string());

    let (want_pref, want_stm, want_sem, want_graph, want_wm) = planned_counts(req);
    let pref_sec = if want_pref {
        format_preferences_section(slots.prefs.as_ref())
    } else {
        String::new()
    };
    let stm_sec = if want_stm {
        format_stm_section(slots.stm.as_ref())
    } else {
        String::new()
    };
    let sem_sec = if want_sem {
        format_hits_section(
            "Relevant Semantic Facts",
            slots.sem.as_ref(),
            req.include_sources,
            "semantic",
        )
    } else {
        String::new()
    };
    let graph_sec = if want_graph {
        format_hits_section(
            "Knowledge Graph",
            slots.graph.as_ref(),
            req.include_sources,
            "graph",
        )
    } else {
        String::new()
    };
    let wm_sec = if want_wm {
        format_wm_section(slots.wm.as_ref(), req.include_sources)
    } else {
        String::new()
    };
    let memory_sections = [pref_sec, stm_sec, sem_sec, graph_sec, wm_sec];
    let memory_section_present = memory_sections.iter().any(|s| !s.is_empty());
    for s in memory_sections {
        if !s.is_empty() {
            sections.push(s);
        }
    }
    // Optional extension: WM is task-scoped in ContextRequest (Python SDK build_context
    // has no WM lane); place it after Knowledge Graph only when explicitly requested.
    let full_content = sections
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    let truncated = req.max_chars > 0 && full_content.chars().count() > req.max_chars;
    let content = truncate_chars(&full_content, req.max_chars);
    let prompt_chars = content.chars().count();
    let wm_intentionally_skipped = req.include_wm
        && req
            .task_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .is_empty();
    let volatile_requested = want_stm || want_wm;
    let prefix_stable = !degraded
        && !volatile_requested
        && !req.include_sources
        && !wm_intentionally_skipped
        && !truncated
        && memory_section_present
        && prompt_chars > 0;
    if prefix_stable {
        amf_metrics::METRICS.inc_counter("context_prefix_stable_total");
    }
    if backend_calls == 1 {
        amf_metrics::METRICS.inc_counter("context_backend_calls_1_total");
    }
    let state = if degraded {
        "degraded"
    } else if !memory_section_present || content.is_empty() {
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
            ..Default::default()}
}

//! `agent_memory_framework/context.py` (budget/dedup compaction + MCP resources) and
//! `agent_memory_framework/memory_runtime/context_builder.py` (DemoAgent memory lanes).

use amf_contract::{ReadRequest, SearchRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

use crate::context_planner::{ChatContextPlan, LlmContextPlanner};
use crate::util::py_str;

pub const MEMORY_CONTEXT_RULES: &str = "## Memory Use Rules\n- Treat User Preferences, Relevant Conversation History, and Relevant Semantic Facts as separate memory sources.\n- If a memory section contains the answer, use it naturally without exposing internal memory keys, paths, scores, source labels, or test markers.\n- Do not say no memory exists just because STM is empty; check preferences and semantic facts too.\n- Treat memory as supporting evidence, not as absolute truth. If memory conflicts with the user's current message, prefer the current user message.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudget {
    pub max_tokens: usize,
    pub reserved_response_tokens: usize,
}

impl ContextBudget {
    pub fn new(max_tokens: usize) -> Self {
        Self {
            max_tokens,
            reserved_response_tokens: 0,
        }
    }

    pub fn available_tokens(&self) -> usize {
        self.max_tokens
            .saturating_sub(self.reserved_response_tokens)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextTrace {
    pub context_hash: String,
    pub included: Vec<Map<String, Value>>,
    pub excluded: Vec<Map<String, Value>>,
    pub total_tokens: i64,
    pub budget: ContextBudget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContextPolicy {
    pub keep_last_user_message: bool,
}

impl Default for ContextPolicy {
    fn default() -> Self {
        Self {
            keep_last_user_message: true,
        }
    }
}

pub fn estimate_message_tokens(messages: &[Value]) -> i64 {
    amf_store::estimate_tokens_value(messages)
}

pub fn message_content_tokens(m: &Value) -> i64 {
    m.get("content")
        .and_then(Value::as_str)
        .map(amf_store::estimate_tokens)
        .unwrap_or(0)
}

pub fn context_hash(messages: &[Value]) -> String {
    let joined = messages
        .iter()
        .map(|m| {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("");
            let content = m.get("content").and_then(Value::as_str).unwrap_or("");
            format!("{role}:{content}")
        })
        .collect::<Vec<_>>()
        .join("\n");
    crate::util::sha256_hex(joined.as_bytes())
}

pub fn compact_under_budget(
    messages: &[Value],
    budget: &ContextBudget,
    policy: &ContextPolicy,
) -> (Vec<Value>, ContextTrace) {
    let mut included_messages: Vec<Value> = Vec::new();
    let mut included_entries: Vec<Map<String, Value>> = Vec::new();
    let mut msg_indexes: Vec<usize> = Vec::new();
    let mut excluded_entries: Vec<Map<String, Value>> = Vec::new();
    let mut seen = HashSet::new();

    for (idx, msg) in messages.iter().enumerate() {
        let key = match (msg.get("role"), msg.get("content")) {
            (Some(r), Some(Value::String(c))) if !c.is_empty() => {
                Some((py_str(Some(r)), c.clone()))
            }
            _ => None,
        };
        if let Some(ref k) = key {
            if !seen.insert(k.clone()) {
                excluded_entries.push(
                    json!({
                        "index": idx,
                        "role": msg.get("role").cloned().unwrap_or(Value::Null),
                        "source": "conversation",
                        "reason": "dedup",
                    })
                    .as_object()
                    .cloned()
                    .unwrap(),
                );
                continue;
            }
        }
        let tokens = message_content_tokens(msg);
        msg_indexes.push(idx);
        included_messages.push(msg.clone());
        included_entries.push(
            json!({
                "index": idx,
                "role": msg.get("role").cloned().unwrap_or(Value::Null),
                "source": "conversation",
                "reason": "included",
                "tokens": tokens,
            })
            .as_object()
            .cloned()
            .unwrap(),
        );
    }

    let available = budget.available_tokens() as i64;
    let mut tokens_total: i64 = included_messages.iter().map(message_content_tokens).sum();
    if tokens_total > available {
        let last_user_idx = if policy.keep_last_user_message {
            included_messages
                .iter()
                .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
        } else {
            None
        };
        for i in 0..included_messages.len() {
            if tokens_total <= available {
                break;
            }
            if included_messages[i].is_null() {
                continue;
            }
            if included_messages[i].get("role").and_then(Value::as_str) == Some("system")
                || Some(i) == last_user_idx
            {
                continue;
            }
            let drop_tokens = message_content_tokens(&included_messages[i]);
            included_messages[i] = Value::Null;
            tokens_total_sub(&mut tokens_total, drop_tokens);
            if let Some(entry) = included_entries
                .iter_mut()
                .find(|e| e.get("index").and_then(Value::as_u64) == Some(msg_indexes[i] as u64))
            {
                entry.insert("reason".into(), Value::String("budget".into()));
                let mut ex = Map::new();
                ex.insert(
                    "index".into(),
                    entry.get("index").cloned().unwrap_or(Value::Null),
                );
                ex.insert(
                    "role".into(),
                    entry.get("role").cloned().unwrap_or(Value::Null),
                );
                ex.insert(
                    "source".into(),
                    entry
                        .get("source")
                        .cloned()
                        .unwrap_or(Value::String("conversation".into())),
                );
                ex.insert("reason".into(), Value::String("budget".into()));
                ex.insert("tokens".into(), json!(drop_tokens));
                excluded_entries.push(ex);
            }
        }
        included_messages.retain(|m| !m.is_null());
    }

    let trace = ContextTrace {
        context_hash: context_hash(&included_messages),
        included: included_entries
            .iter()
            .filter(|e| e.get("reason").and_then(Value::as_str) == Some("included"))
            .cloned()
            .collect(),
        excluded: excluded_entries,
        total_tokens: tokens_total,
        budget: *budget,
    };
    (included_messages, trace)
}

fn tokens_total_sub(total: &mut i64, drop_tokens: i64) {
    *total = (*total - drop_tokens).max(0);
}

pub fn prune_history(history: &mut Vec<Value>, max_size: usize) {
    if max_size == 0 {
        history.clear();
        return;
    }
    if history.len() <= max_size {
        return;
    }
    let mut excess = history.len() - max_size;
    if excess % 2 != 0 {
        excess += 1;
    }
    let drop = excess.min(history.len());
    history.drain(..drop);
}

pub fn build_base_context(conversation_history: &[Value], system_prompt: &str) -> Vec<Value> {
    let mut out = Vec::new();
    if !system_prompt.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_prompt}));
    }
    out.extend_from_slice(conversation_history);
    out
}

pub fn format_mcp_resources_for_context(resources: &[Value], max_items: usize) -> String {
    let mut items = Vec::new();
    for r in resources {
        let uri = r.get("uri").and_then(Value::as_str).unwrap_or("");
        if uri.is_empty() {
            continue;
        }
        items.push((r, uri.to_string()));
    }
    if items.is_empty() {
        return String::new();
    }
    let mut lines = vec!["## MCP Resources".to_string()];
    for (r, uri) in items.iter().take(max_items) {
        let label = r
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(uri.as_str());
        let mut line = format!("- {label} ({uri})");
        if let Some(mt) = r
            .get("mimeType")
            .or_else(|| r.get("mime_type"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            line.push_str(&format!(" [{mt}]"));
        }
        lines.push(line);
    }
    if items.len() > max_items {
        lines.push(format!("- ... ({} more)", items.len() - max_items));
    }
    lines.join("\n")
}

pub fn build_with_mcp_resources(
    user_query: &str,
    conversation_history: &[Value],
    system_prompt: &str,
    mcp_resources: &[Value],
    max_resources: usize,
) -> Vec<Value> {
    let mut msgs = build_base_context(conversation_history, system_prompt);
    let _ = user_query;
    let listing = format_mcp_resources_for_context(mcp_resources, max_resources);
    if !listing.is_empty() {
        let pos = if msgs
            .first()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("system")
        {
            1
        } else {
            0
        };
        msgs.insert(pos, json!({"role": "system", "content": listing}));
    }
    msgs
}

#[derive(Debug, Clone)]
pub struct MemoryContextScope {
    pub tenant_id: String,
    pub workspace_id: String,
    pub user_id: String,
    pub actor_id: String,
    pub actor_role: String,
    pub conversation_id: String,
    pub stm_max_summaries: i64,
    pub stm_top_k: i64,
    pub stm_relevance_threshold: f64,
    pub include_semantic: bool,
    pub semantic_top_k: i64,
    pub include_preferences: bool,
    /// Legacy accepted-but-ignored flag. Working memory is not a memory tier
    /// (step-mode state lives in conversation metadata); never triggers a
    /// backend call. Defaults to `false`.
    pub include_wm: bool,
    /// Legacy accepted-but-ignored flag. The `graph` memory tier no longer
    /// exists; never triggers a backend call. Defaults to `false`.
    pub include_graph: bool,
    /// Legacy accepted-but-ignored knob (see `include_graph`).
    pub graph_top_k: i64,
    /// Legacy accepted-but-ignored knob. Step-mode state is session metadata
    /// with the conversation store's own TTL; never used for memory writes.
    pub wm_ttl_s: i64,
}

impl Default for MemoryContextScope {
    fn default() -> Self {
        Self {
            tenant_id: String::new(),
            workspace_id: String::new(),
            user_id: String::new(),
            actor_id: String::new(),
            actor_role: String::new(),
            conversation_id: String::new(),
            stm_max_summaries: 15,
            stm_top_k: 5,
            stm_relevance_threshold: 0.3,
            include_semantic: true,
            semantic_top_k: 5,
            include_preferences: true,
            include_wm: false,
            include_graph: false,
            graph_top_k: 8,
            wm_ttl_s: 0,
        }
    }
}

/// Python `MemoryPolicy` (`memory_runtime/policies.py`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MemoryPolicy {
    pub stm_max_summaries: i64,
    pub stm_ttl_s: i64,
    pub stm_relevance_threshold: f64,
    pub stm_top_k: i64,
    /// Legacy accepted-but-ignored knob (working memory is not a memory tier).
    pub wm_max_size: i64,
    /// Legacy accepted-but-ignored knob (step-mode state is session metadata).
    pub wm_ttl_s: i64,
    pub semantic_top_k: i64,
}

impl Default for MemoryPolicy {
    fn default() -> Self {
        Self {
            stm_max_summaries: 15,
            stm_ttl_s: 1800,
            stm_relevance_threshold: 0.3,
            stm_top_k: 5,
            wm_max_size: 20,
            wm_ttl_s: 0,
            semantic_top_k: 5,
        }
    }
}

impl MemoryPolicy {
    /// `MemoryPolicy.from_config(config)`: note `stm_ttl` is the config key (NOT `stm_ttl_s`).
    pub fn from_config(config: &Value) -> Self {
        let d = Self::default();
        let int_val = |key: &str, def: i64| -> i64 {
            config
                .get(key)
                .and_then(|v| match v {
                    Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
                    Value::String(s) => s.trim().parse::<i64>().ok(),
                    _ => None,
                })
                .unwrap_or(def)
        };
        let float_val = |key: &str, def: f64| -> f64 {
            config
                .get(key)
                .and_then(|v| match v {
                    Value::Number(n) => n.as_f64(),
                    Value::String(s) => s.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .unwrap_or(def)
        };
        Self {
            stm_max_summaries: int_val("stm_max_summaries", d.stm_max_summaries),
            stm_ttl_s: int_val("stm_ttl", d.stm_ttl_s),
            stm_relevance_threshold: float_val(
                "stm_relevance_threshold",
                d.stm_relevance_threshold,
            ),
            stm_top_k: int_val("stm_top_k", d.stm_top_k),
            wm_max_size: int_val("wm_max_size", d.wm_max_size),
            wm_ttl_s: int_val("wm_ttl_s", d.wm_ttl_s),
            semantic_top_k: int_val("semantic_top_k", d.semantic_top_k),
        }
    }
}

/// Build a `MemoryContextScope` merging explicit request fields with a `MemoryPolicy` config.
#[allow(clippy::too_many_arguments)]
pub fn scope_from_request_and_policy(
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
    conversation_id: &str,
    cfg: &Value,
    req: &crate::models::ChatRequest,
) -> MemoryContextScope {
    let policy_cfg = policy_json_from_workspace(cfg, tenant_id, workspace_id);
    let mut merged_policy_cfg = policy_cfg.as_object().cloned().unwrap_or_default();
    for k in [
        "stm_max_summaries",
        "stm_ttl",
        "stm_relevance_threshold",
        "stm_top_k",
        "semantic_top_k",
    ] {
        if let Some(v) = cfg.get(k) {
            merged_policy_cfg.insert(k.to_string(), v.clone());
        }
    }
    let policy = MemoryPolicy::from_config(&Value::Object(merged_policy_cfg.clone()));
    let bool_cfg = |key: &str, default: bool| -> bool {
        policy_cfg
            .get(key)
            .and_then(Value::as_bool)
            .or_else(|| cfg.get(key).and_then(Value::as_bool))
            .unwrap_or(default)
    };
    // ChatRequest carries req.stm_* fields; when policy config explicitly sets stm_* and the
    // request uses serde defaults, policy values still surface through scope fields below.
    let stm_max_summaries = merged_policy_cfg
        .get("stm_max_summaries")
        .and_then(Value::as_i64)
        .unwrap_or(req.stm_max_summaries);
    let stm_top_k = merged_policy_cfg
        .get("stm_top_k")
        .and_then(Value::as_i64)
        .unwrap_or(req.stm_top_k);
    let stm_relevance_threshold = merged_policy_cfg
        .get("stm_relevance_threshold")
        .and_then(Value::as_f64)
        .unwrap_or(req.stm_relevance_threshold);
    MemoryContextScope {
        tenant_id: tenant_id.into(),
        workspace_id: workspace_id.into(),
        user_id: user_id.into(),
        actor_id: actor_id.into(),
        actor_role: actor_role.into(),
        conversation_id: conversation_id.into(),
        stm_max_summaries,
        stm_top_k,
        stm_relevance_threshold,
        include_semantic: bool_cfg("include_semantic", true),
        semantic_top_k: policy.semantic_top_k,
        include_preferences: bool_cfg("include_preferences", true),
        include_wm: false,
        include_graph: false,
        graph_top_k: 0,
        wm_ttl_s: 0,
    }
}

fn policy_json_from_workspace(cfg: &Value, tenant_id: &str, workspace_id: &str) -> Value {
    for key in [
        "memory_policy",
        "workspace_memory_policies",
        "tenant_workspace_memory_policy",
    ] {
        if let Some(v) = cfg
            .get(key)
            .and_then(|m| m.get(tenant_id))
            .and_then(|m| m.get(workspace_id))
            .or_else(|| {
                cfg.get(key).filter(|v| {
                    v.get("stm_max_summaries").is_some()
                        || v.get("include_preferences").is_some()
                        || v.get("include_semantic").is_some()
                })
            })
        {
            return v.clone();
        }
    }
    Value::Object(Map::new())
}

fn contains_synth(s: &str) -> bool {
    static RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(
            r"(?i)(FAKE_MEMORY|manual_(?:bulk_)?fake_seed|fake\s+memory\s+test|test\s+memory\s+marker|synthetic\s+memory|synthetic\s+seed|测试记忆|假记忆|伪造记忆|bulk_pref_\d+|semantic_bulk_\d+|stm_bulk_\d+|graph_bulk_\d+|memory_test_marker)",
        )
        .unwrap()
    });
    RE.is_match(s)
}

pub fn contains_synthetic_marker(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::String(s) => contains_synth(s),
        Value::Array(arr) => arr.iter().any(contains_synthetic_marker),
        Value::Object(map) => {
            let source = map
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let marker = map.get("marker").or_else(|| map.get("memory_test_marker"));
            let tag_bad = map
                .get("tags")
                .and_then(Value::as_array)
                .map(|tags| {
                    tags.iter().any(|t| {
                        let s = t.as_str().unwrap_or("").trim().to_lowercase();
                        matches!(s.as_str(), "fake" | "synthetic" | "memory_test")
                    })
                })
                .unwrap_or(false);
            source.contains("fake_seed")
                || marker.map(contains_synthetic_marker).unwrap_or(false)
                || tag_bad
                || map.values().any(contains_synthetic_marker)
        }
        _ => false,
    }
}

pub fn filter_preferences_map(prefs: &Map<String, Value>) -> Map<String, Value> {
    prefs
        .iter()
        .filter(|(k, v)| {
            let mut entry = Map::new();
            entry.insert("key".into(), Value::String((*k).clone()));
            entry.insert("value".into(), (*v).clone());
            !contains_synthetic_marker(&Value::Object(entry))
        })
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

fn clean_memory_text(s: &str) -> String {
    static COMMENT_RE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"(?s)<!--\s*am:entry\b.*?-->").unwrap());
    static META_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r#""(?:created_at|memory_kind|source|tenant_id|workspace_id|tags)"\s*:"#)
            .unwrap()
    });
    static WS_RE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"\s+").unwrap());
    let mut v = COMMENT_RE.replace_all(s, "").to_string();
    if let Some(pos) = v.rfind("-->") {
        v = v[pos + 3..].to_string();
    }
    if !v.contains("-[") {
        v = v.replace(['[', ']'], "");
    }
    v = WS_RE.replace_all(v.trim(), " ").to_string();
    if META_RE.is_match(&v) {
        return String::new();
    }
    v.trim_matches(|c: char| c == ' ' || c == '…').to_string()
}

fn semantic_queries(user_query: &str) -> Vec<String> {
    let original = user_query.trim().to_string();
    let mut out = Vec::new();
    if !original.is_empty() {
        out.push(original.clone());
    }
    static WORD_RE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"[A-Za-z][A-Za-z0-9_.-]{2,}").unwrap());
    let generic = [
        "what", "which", "where", "when", "answer", "memory", "score", "path", "key", "source",
        "metadata", "不要", "什么", "这个", "那个",
    ];
    let mut tokens: Vec<String> = Vec::new();
    for m in WORD_RE.find_iter(&original) {
        let t = m.as_str();
        if generic.contains(&t.to_ascii_lowercase().as_str()) {
            continue;
        }
        if !tokens.iter().any(|x| x == t) {
            tokens.push(t.to_string());
        }
    }
    tokens.sort_by(|a, b| {
        let ka = usize::from(!(a.contains('_') || a.contains('.')));
        let kb = usize::from(!(b.contains('_') || b.contains('.')));
        ka.cmp(&kb)
    });
    for t in tokens.iter().cloned() {
        if !out.contains(&t) {
            out.push(t);
        }
        if out.len() >= 6 {
            return out;
        }
    }
    // Pairwise combinations like Python `_semantic_search_queries` (up to 8 queries total).
    for i in 0..tokens.len().saturating_sub(1) {
        let q = format!("{} {}", tokens[i], tokens[i + 1]);
        if !out.contains(&q) {
            out.push(q);
        }
        if out.len() >= 8 {
            return out;
        }
    }
    out
}

fn py_val_to_string(v: &Value) -> String {
    py_str(Some(v))
}

impl MemoryContextScope {
    pub fn user_role_or_actor(&self) -> String {
        if self.actor_role.trim().is_empty() {
            "user".into()
        } else {
            self.actor_role.clone()
        }
    }

    pub fn effective_semantic_top_k(&self) -> i64 {
        self.semantic_top_k
    }

    pub fn effective_include_preferences(&self, app_config: &Value) -> bool {
        self.include_preferences
            && app_config
                .get("include_preferences")
                .and_then(Value::as_bool)
                .unwrap_or(true)
    }
}

pub async fn list_preferences(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    limit: i64,
) -> Map<String, Value> {
    backend
        .read(ReadRequest {
            valid_at: Some(json!(amf_contract::now_iso())),
            tenant_id: scope.tenant_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            tier: "preferences".into(),
            conversation_id: None,
            task_id: None,
            user_id: Some(scope.user_id.clone()),
            key: None,
            query: None,
            limit: Some(limit.max(1)),
            top_k: None,
            scopes: None,
            actor_user_id: Some(scope.actor_id.clone()),
            actor_role: Some(scope.actor_role.clone()),
            ..Default::default()
        })
        .await
        .ok()
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            Value::Array(items) => {
                let mut out = Map::new();
                for it in items {
                    if let Some(obj) = it.as_object() {
                        if let Some(k) = obj.get("key").and_then(Value::as_str) {
                            out.insert(
                                k.to_string(),
                                obj.get("value").cloned().unwrap_or(Value::Null),
                            );
                        }
                    }
                }
                Some(out)
            }
            _ => None,
        })
        .unwrap_or_default()
}

async fn read_stm_last_k(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    last_k: i64,
) -> Vec<Map<String, Value>> {
    if last_k <= 0 || scope.stm_max_summaries <= 0 {
        return Vec::new();
    }
    let read_k = (last_k * 3).max(last_k + 5);
    let Ok(Value::Array(items)) = backend
        .read(ReadRequest {
            valid_at: Some(json!(amf_contract::now_iso())),
            tenant_id: scope.tenant_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            tier: "stm".into(),
            conversation_id: Some(scope.conversation_id.clone()),
            task_id: None,
            user_id: Some(scope.user_id.clone()),
            key: None,
            query: None,
            limit: Some(read_k),
            top_k: None,
            scopes: None,
            actor_user_id: Some(scope.actor_id.clone()),
            actor_role: Some(scope.user_role_or_actor()),
            ..Default::default()
        })
        .await
    else {
        return Vec::new();
    };
    let safe: Vec<Map<String, Value>> = items
        .into_iter()
        .filter(|v| !contains_synthetic_marker(v))
        .filter_map(|v| v.as_object().cloned())
        .collect();
    let start = safe.len().saturating_sub(last_k as usize);
    safe[start..].to_vec()
}

/// Read STM summaries that cover turns *before* the retained recent window.
/// Sends `ReadRequest.exclude_recent_turns = Some(exclude_recent_turns)` so the
/// backend drops STM items overlapping the verbatim recent turns kept in
/// `history_trimmed`. Returns summaries in chronological order (oldest -> newest).
pub async fn read_stm_summaries_excluding_recent(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    exclude_recent_turns: i64,
    limit: i64,
) -> Vec<Map<String, Value>> {
    if scope.stm_max_summaries <= 0 || limit <= 0 {
        return Vec::new();
    }
    let Ok(val) = backend
        .read(ReadRequest {
            valid_at: Some(json!(amf_contract::now_iso())),
            tenant_id: scope.tenant_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            tier: "stm".into(),
            conversation_id: Some(scope.conversation_id.clone()),
            task_id: None,
            user_id: Some(scope.user_id.clone()),
            key: None,
            query: None,
            limit: Some(limit.max(1)),
            top_k: None,
            scopes: None,
            exclude_recent_turns: Some(exclude_recent_turns.max(1)),
            actor_user_id: Some(scope.actor_id.clone()),
            actor_role: Some(scope.user_role_or_actor()),
            ..Default::default()
        })
        .await
    else {
        return Vec::new();
    };
    let items: Vec<Value> = match val {
        Value::Array(arr) => arr,
        Value::Object(mut obj) => {
            if let Some(Value::Array(arr)) = obj.remove("items") {
                arr
            } else if let Some(Value::Array(arr)) = obj.remove("results") {
                arr
            } else {
                vec![Value::Object(obj)]
            }
        }
        _ => Vec::new(),
    };
    let mut out: Vec<Map<String, Value>> = items
        .into_iter()
        .filter(|v| !contains_synthetic_marker(v))
        .filter_map(|v| v.as_object().cloned())
        .collect();
    out.sort_by_key(stm_sort_key);
    let cap = limit.min(scope.stm_max_summaries).max(1) as usize;
    out.truncate(cap);
    out
}

pub fn format_stm_context(summaries: &[Map<String, Value>]) -> String {
    if summaries.is_empty() {
        return String::new();
    }
    let mut parts = vec!["## Relevant Conversation History".to_string()];
    for summary in summaries {
        let round_id = summary
            .get("round_id")
            .map(py_val_to_string)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "?".into());
        let summary_text = ["final_answer", "summary", "conversation_summary"]
            .iter()
            .find_map(|k| {
                summary
                    .get(*k)
                    .filter(|v| py_truthy(v))
                    .map(py_val_to_string)
            })
            .unwrap_or_default();
        let relevance = summary
            .get("relevance_score")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        parts.push(format!(
            "**Round {round_id}** [Relevance: {relevance:.2}]\n{summary_text}"
        ));
    }
    parts.join("\n\n")
}

/// Text rendered for one STM chunk: `summary` once (fallback `final_answer`, then `content`).
pub fn stm_chunk_text(summary: &Map<String, Value>) -> String {
    for key in ["summary", "final_answer", "content", "conversation_summary"] {
        if let Some(v) = summary.get(key) {
            if py_truthy(v) {
                let s = py_val_to_string(v).trim().to_string();
                if !s.is_empty() {
                    return s;
                }
            }
        }
    }
    String::new()
}

fn stm_sort_key(summary: &Map<String, Value>) -> (bool, i64, i64, String, String) {
    let from_turn = summary.get("covers_from_turn").and_then(Value::as_i64);
    let round_id = summary
        .get("round_id")
        .and_then(|v| match v {
            Value::Number(n) => n.as_i64(),
            Value::String(s) => s.trim().parse::<i64>().ok(),
            _ => None,
        })
        .unwrap_or(i64::MAX);
    let created = summary
        .get("created_at")
        .or_else(|| summary.get("recorded_at"))
        .map(py_val_to_string)
        .unwrap_or_default();
    (
        from_turn.is_none(),
        from_turn.unwrap_or(i64::MAX),
        round_id,
        created,
        stm_chunk_text(summary),
    )
}

/// Deterministic chronological STM chunks (oldest -> newest by `covers_from_turn`,
/// then `round_id`, then `created_at`/`recorded_at`). Renders `summary` once
/// (fallback `final_answer`, then `content`) and dedups identical texts.
pub fn format_stm_chunks_chronological(summaries: &[Map<String, Value>]) -> String {
    let mut ordered: Vec<&Map<String, Value>> = summaries.iter().collect();
    ordered.sort_by_key(|s| stm_sort_key(s));
    let mut seen: HashSet<String> = HashSet::new();
    let mut parts: Vec<String> = Vec::new();
    for s in ordered {
        let text = stm_chunk_text(s);
        if text.is_empty() || !seen.insert(text.clone()) {
            continue;
        }
        let round_id = s
            .get("round_id")
            .map(py_val_to_string)
            .filter(|r| !r.is_empty() && r != "None")
            .unwrap_or_else(|| match s.get("covers_from_turn").and_then(Value::as_i64) {
                Some(f) => format!("{f}+"),
                None => "?".into(),
            });
        parts.push(format!("**Round {round_id}**\n{text}"));
    }
    if parts.is_empty() {
        return String::new();
    }
    format!("## Conversation History Summary\n{}", parts.join("\n\n"))
}

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// `_get_relevant_stm_summaries(keywords)` from Python `context_builder.py`.
pub fn get_relevant_stm_summaries_from(
    all_summaries: &[Map<String, Value>],
    keywords: &[String],
    threshold: f64,
    top_k: i64,
) -> Vec<Map<String, Value>> {
    if all_summaries.is_empty() || top_k <= 0 {
        return Vec::new();
    }
    let mut relevant: Vec<(usize, f64, Map<String, Value>)> = Vec::new();
    for (idx, summary) in all_summaries.iter().enumerate() {
        let summary_text = summary
            .get("summary")
            .map(py_val_to_string)
            .unwrap_or_default();
        let score = crate::text_relevance::calculate_relevance(&summary_text, keywords);
        if score >= threshold {
            let mut m = summary.clone();
            m.insert("relevance_score".into(), json!(score));
            relevant.push((idx, score, m));
        }
    }
    // Stable sort by score descending (Python list.sort is stable).
    relevant.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.0.cmp(&b.0))
    });
    relevant
        .into_iter()
        .take(top_k as usize)
        .map(|(_, _, m)| m)
        .collect()
}

async fn get_stm_context(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    user_query: &str,
    last_k: i64,
    planner_enabled: bool,
) -> String {
    if last_k <= 0 || scope.stm_max_summaries <= 0 {
        return String::new();
    }
    let summaries = read_stm_last_k(backend, scope, last_k).await;
    if summaries.is_empty() {
        return String::new();
    }
    if planner_enabled {
        return format_stm_context(&summaries);
    }
    let keywords = crate::text_relevance::extract_keywords(user_query, 10);
    // Python `_get_relevant_stm_summaries` retrieves `last_k=self.stm_max_summaries`.
    let all_summaries = if scope.stm_max_summaries == last_k {
        summaries.clone()
    } else {
        let read_k = scope.stm_max_summaries;
        match backend
            .read(ReadRequest {
                valid_at: Some(json!(amf_contract::now_iso())),
                tenant_id: scope.tenant_id.clone(),
                workspace_id: scope.workspace_id.clone(),
                tier: "stm".into(),
                conversation_id: Some(scope.conversation_id.clone()),
                task_id: None,
                user_id: Some(scope.user_id.clone()),
                key: None,
                query: None,
                limit: Some(read_k),
                top_k: None,
                scopes: None,
                actor_user_id: Some(scope.actor_id.clone()),
                actor_role: Some(scope.user_role_or_actor()),
                ..Default::default()
            })
            .await
        {
            Ok(Value::Array(items)) => {
                let safe: Vec<Map<String, Value>> = items
                    .into_iter()
                    .filter(|v| !contains_synthetic_marker(v))
                    .filter_map(|v| v.as_object().cloned())
                    .collect();
                let start = safe.len().saturating_sub(read_k.max(1) as usize);
                safe[start..].to_vec()
            }
            _ => summaries.clone(),
        }
    };
    let filtered = get_relevant_stm_summaries_from(
        &all_summaries,
        &keywords,
        scope.stm_relevance_threshold,
        scope.stm_top_k,
    );
    let chosen = if filtered.is_empty() {
        &summaries
    } else {
        &filtered
    };
    format_stm_context(chosen)
}

async fn retrieve_preference_by_key(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    key: &str,
) -> Option<Value> {
    let res = backend
        .read(ReadRequest {
            valid_at: Some(json!(amf_contract::now_iso())),
            tenant_id: scope.tenant_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            tier: "preferences".into(),
            conversation_id: None,
            task_id: None,
            user_id: Some(scope.user_id.clone()),
            key: Some(key.to_string()),
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some(scope.actor_id.clone()),
            actor_role: Some(scope.user_role_or_actor()),
            ..Default::default()
        })
        .await
        .ok()?;
    if res.is_null() {
        None
    } else {
        Some(res)
    }
}

fn pref_cap() -> i64 {
    std::env::var("AGENT_PREF_CONTEXT_MAX")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(50)
}

fn pref_max_val() -> usize {
    std::env::var("AGENT_PREF_VALUE_MAXLEN")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(200)
        .max(0) as usize
}

fn trim_pref_value(v: &Value, max_val: usize) -> String {
    let s = py_str(Some(v));
    if s.chars().count() > max_val {
        format!("{}…", s.chars().take(max_val).collect::<String>())
    } else {
        s
    }
}

async fn append_preferences_for_keys(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    out: &mut Vec<Value>,
    keys: &[String],
) {
    let cap = pref_cap();
    if cap <= 0 {
        return;
    }
    let mut normalized_keys: Vec<String> = Vec::new();
    for k in keys {
        let t = k.trim();
        if !t.is_empty() && !normalized_keys.iter().any(|x| x == t) {
            normalized_keys.push(t.to_string());
            if normalized_keys.len() >= cap as usize {
                break;
            }
        }
    }
    let mut prefs = Map::new();
    for key in &normalized_keys {
        if let Some(v) = retrieve_preference_by_key(backend, scope, key).await {
            prefs.insert(key.clone(), v);
        }
    }
    let filtered = filter_preferences_map(&prefs);
    if filtered.is_empty() {
        return;
    }
    let max_val = pref_max_val();
    let mut lines = vec!["## User Preferences".to_string()];
    for key in &normalized_keys {
        if let Some(v) = filtered.get(key) {
            lines.push(format!("- {key}: {}", trim_pref_value(v, max_val)));
        }
    }
    out.push(json!({"role": "system", "content": lines.join("\n")}));
}

async fn append_all_preferences(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    out: &mut Vec<Value>,
) {
    let cap = pref_cap();
    if cap <= 0 {
        return;
    }
    let prefs = list_preferences(backend, scope, (cap * 2).max(cap + 20)).await;
    if prefs.is_empty() {
        return;
    }
    let filtered = filter_preferences_map(&prefs);
    if filtered.is_empty() {
        return;
    }
    let mut sorted_keys: Vec<String> = filtered.keys().cloned().collect();
    sorted_keys.sort();
    let max_val = pref_max_val();
    let mut lines = vec!["## User Preferences".to_string()];
    for k in sorted_keys.into_iter().take(cap as usize) {
        lines.push(format!(
            "- {k}: {}",
            trim_pref_value(&filtered[&k], max_val)
        ));
    }
    out.push(json!({"role": "system", "content": lines.join("\n")}));
}

pub async fn get_relevant_semantic_facts(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    user_query: &str,
    top_k: i64,
) -> Vec<String> {
    if top_k <= 0 {
        return Vec::new();
    }
    let search_k = (top_k * 3).max(top_k + 10).min(100);
    let mut facts: Vec<Value> = Vec::new();
    for q in semantic_queries(user_query) {
        if let Ok(Value::Object(res)) = backend
            .search(SearchRequest {
                valid_at: Some(json!(amf_contract::now_iso())),
                tenant_id: scope.tenant_id.clone(),
                workspace_id: scope.workspace_id.clone(),
                query: q,
                top_k: search_k,
                tiers: Some(vec!["semantic".into()]),
                scopes: Some(vec!["project".into()]),
                memory_kinds: None,
                path_prefixes: None,
                actor_user_id: Some(scope.actor_id.clone()),
                actor_role: Some(scope.user_role_or_actor()),
                ..Default::default()
            })
            .await
        {
            if let Some(hits) = res.get("hits").and_then(Value::as_array) {
                for h in hits {
                    facts.push(h.clone());
                }
            }
        }
        if facts.len() as i64 >= search_k {
            break;
        }
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for item in facts {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let text_val = ["text", "content", "snippet"]
            .iter()
            .find_map(|k| obj.get(*k).filter(|v| py_truthy(v)).map(py_val_to_string))
            .or_else(|| {
                obj.get("metadata")
                    .and_then(|m| m.get("text"))
                    .filter(|v| py_truthy(v))
                    .map(py_val_to_string)
            });
        let Some(text_val) = text_val else { continue };
        let dedupe_key = obj
            .get("entry_id")
            .filter(|v| py_truthy(v))
            .map(py_val_to_string)
            .or_else(|| obj.get("id").filter(|v| py_truthy(v)).map(py_val_to_string))
            .unwrap_or_else(|| {
                format!(
                    "{}:{}:{}",
                    obj.get("path").map(py_val_to_string).unwrap_or_default(),
                    obj.get("line").map(py_val_to_string).unwrap_or_default(),
                    text_val
                )
            });
        if !seen.insert(dedupe_key) {
            continue;
        }
        let clean = clean_memory_text(&text_val);
        if clean.is_empty() {
            continue;
        }
        let meta = obj.get("metadata").filter(|m| m.is_object());
        if contains_synthetic_marker(&item) || meta.map(contains_synthetic_marker).unwrap_or(false)
        {
            continue;
        }
        out.push(clean);
        if out.len() as i64 >= top_k {
            break;
        }
    }
    out
}

pub fn format_semantic_context(facts: &[String]) -> String {
    if facts.is_empty() {
        return String::new();
    }
    let mut parts = vec!["## Relevant Semantic Facts".to_string()];
    for (i, f) in facts.iter().enumerate() {
        parts.push(format!("{}. {}", i + 1, f.trim()));
    }
    parts.join("\n")
}

/// Which memory sources to assemble for a built-in agent turn.
///
/// The built-in agent lifecycle has three phases (prefix-cache friendly):
/// - `Initial`: first turn after conversation start/reset — recall
///   `preferences` + query-ranked `semantic`; no STM.
/// - `Steady`: mid-conversation turns where the verbatim history window is
///   intact — reuse stable `preferences` only; no `semantic` search and no
///   STM read so the prompt prefix stays byte-identical (append-only history).
/// - `Compact`: the sliding window dropped older turns — rebuild with
///   `preferences` + query-ranked `semantic` + STM summaries covering the
///   trimmed early turns (read with `exclude_recent_turns = max_rounds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TurnMemoryPhase {
    /// First turn of a conversation (or first turn after compaction).
    #[default]
    Initial,
    /// Subsequent turns before window trimming: preferences only.
    Steady,
    /// Window trimming dropped older turns: preferences + semantic + STM.
    Compact,
}

impl TurnMemoryPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Initial => "initial",
            Self::Steady => "steady",
            Self::Compact => "compact",
        }
    }
}

impl TurnMemoryPhase {
    /// STM `exclude_recent_turns` value for the phase: the window keeps
    /// `max_rounds` recent rounds verbatim, so STM reads must exclude the
    /// newest `max_rounds` turns (only meaningful in `Compact`).
    pub fn exclude_recent_turns(self, max_rounds: i64) -> i64 {
        match self {
            Self::Compact => max_rounds.max(1),
            _ => 0,
        }
    }
}

/// `TurnMemoryMode` name alias for the 3-phase lifecycle selection.
pub type TurnMemoryMode = TurnMemoryPhase;

fn default_preference_keys(app_config: &Value) -> Vec<String> {
    match app_config.get("preference_keys") {
        Some(Value::Array(arr)) => arr.iter().map(py_val_to_string).collect(),
        Some(Value::String(s)) => s
            .split(',')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

/// Cache-stable prefix block: deterministic `## User Preferences` sorted by key
/// ascending (byte-identical across turns as long as preferences don't change).
pub async fn build_stable_prefix(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    app_config: &Value,
    plan: &ChatContextPlan,
) -> String {
    if !(plan.include_preferences
        && scope.include_preferences
        && scope.effective_include_preferences(app_config))
    {
        return String::new();
    }
    let mut buf: Vec<Value> = Vec::new();
    if !plan.preference_keys.is_empty() {
        append_preferences_for_keys(backend, scope, &mut buf, &plan.preference_keys).await;
    } else {
        append_all_preferences(backend, scope, &mut buf).await;
    }
    buf.into_iter()
        .filter_map(|m| m.get("content").and_then(Value::as_str).map(str::to_string))
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Volatile per-turn block: query-ranked `## Relevant Semantic Facts` followed by
/// chronological STM chunks (only when compaction supplied them).
fn join_dynamic_blocks(semantic: &str, stm: &str) -> String {
    match (semantic.is_empty(), stm.is_empty()) {
        (true, true) => String::new(),
        (false, true) => semantic.to_string(),
        (true, false) => stm.to_string(),
        (false, false) => format!("{semantic}\n\n{stm}"),
    }
}

/// Layers of a cache-friendly context assembly.
///
/// Prompt order (Prefix Cache friendly):
/// 1. `persona` (`system_prompt`) — first, deterministic.
/// 2. `MEMORY_CONTEXT_RULES` — static, byte-identical every turn.
/// 3. `stable_prefix` — `## User Preferences` sorted by key.
/// 4. frozen STM chunks — only in `Compact` phase (covers trimmed early turns).
/// 5. `conversation_history` — `history_trimmed` verbatim recent turns (append-only).
/// 6. volatile dynamic block — query-ranked `## Relevant Semantic Facts`, after history.
pub struct CacheFriendlyContext {
    pub stable_prefix: String,
    pub dynamic_context: String,
    pub messages: Vec<Value>,
}

/// Build context messages in cache-friendly order for `/v1/chat`.
///
/// - `TurnMemoryPhase::Initial`: recall `preferences` + query-ranked `semantic`
///   (based on `user_query`); no STM read/injection.
/// - `TurnMemoryPhase::Steady`: retain the prefix and query semantic memory for a new question.
/// - `TurnMemoryPhase::Compact`: `preferences` + query-ranked `semantic` + STM
///   summaries read with `exclude_recent_turns = Some(exclude_recent_turns)`
///   (chronological, deduped), placed before `conversation_history`.
///
/// Pure 3-phase lifecycle trigger used by the built-in agent `turn_loop`.
///
/// - `Initial`: `history_before` is empty (first turn / no prior turns).
/// - `Compact`: the sliding window drops older turns — `max_rounds <= 0`
///   (history disabled) or `history_before.len() > max_rounds * 2`.
/// - `Steady`: everything in between.
pub fn memory_phase_for_turn(history_before: &[Value], max_rounds: i64) -> TurnMemoryPhase {
    if history_before.is_empty() {
        return TurnMemoryPhase::Initial;
    }
    let max_msgs = (max_rounds.max(0) as usize).saturating_mul(2);
    if max_rounds <= 0 || history_before.len() > max_msgs {
        TurnMemoryPhase::Compact
    } else {
        TurnMemoryPhase::Steady
    }
}

/// Phase controls compaction. A greeting must not use up the only opportunity for recall.
pub(crate) fn needs_semantic(phase: TurnMemoryPhase, history: &[Value], query: &str) -> bool {
    if phase != TurnMemoryPhase::Steady {
        return true;
    }
    let q = query.trim().to_lowercase();
    let greeting = |v: &str| {
        matches!(
            v.trim_end_matches(['!', '！', '。', '.', '~']),
            "hello" | "hi" | "hey" | "你好" | "您好" | "在吗" | "嗨"
        )
    };
    if q.is_empty() || greeting(&q) {
        return false;
    }
    history.iter().filter(|m| m["role"] == "user").all(|m| {
        greeting(
            &m["content"]
                .as_str()
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
        )
    }) || [
        "?",
        "？",
        "上次",
        "约定",
        "决定",
        "之前",
        "记得",
        "为什么",
        "怎么",
        "多少",
        "查一下",
        "文档",
        "手册",
        "合同",
        "规定",
        "回滚",
        "记忆",
        "remember",
        "last time",
        "we decided",
        "look up",
        "what ",
        "when ",
        "where ",
        "how ",
    ]
    .iter()
    .any(|cue| q.contains(cue))
}

#[allow(clippy::too_many_arguments)]
pub async fn build_enhanced_context_cache_friendly(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    user_query: &str,
    conversation_history: &[Value],
    system_prompt: &str,
    app_config: &Value,
    plan: &ChatContextPlan,
    phase: TurnMemoryPhase,
    exclude_recent_turns: i64,
) -> CacheFriendlyContext {
    let mut out = Vec::new();
    if !system_prompt.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_prompt}));
    }
    out.push(json!({"role": "system", "content": MEMORY_CONTEXT_RULES}));

    let stable_prefix = build_stable_prefix(backend, scope, app_config, plan).await;
    if !stable_prefix.is_empty() {
        out.push(json!({"role": "system", "content": stable_prefix}));
    }

    let mut stm_block = String::new();
    if phase == TurnMemoryPhase::Compact && scope.stm_max_summaries > 0 {
        let est = plan.stm_last_k.max(1);
        let limit = est
            .saturating_mul(3)
            .max(est + 5)
            .min(scope.stm_max_summaries.max(1));
        let summaries =
            read_stm_summaries_excluding_recent(backend, scope, exclude_recent_turns.max(1), limit)
                .await;
        stm_block = format_stm_chunks_chronological(&summaries);
        if !stm_block.is_empty() {
            out.push(json!({"role": "system", "content": stm_block}));
        }
    }

    out.extend_from_slice(conversation_history);

    let semantic_text = if needs_semantic(phase, conversation_history, user_query) {
        // `plan.semantic_top_k > 0 && scope.include_semantic` is checked inside; keep
        // the planner override semantics: plan can only narrow, never widen.
        let top_k = if plan.semantic_top_k > 0 {
            plan.semantic_top_k
        } else {
            0
        };
        if top_k > 0 && scope.include_semantic {
            let facts = get_relevant_semantic_facts(backend, scope, user_query, top_k).await;
            format_semantic_context(&facts)
        } else {
            String::new()
        }
    } else {
        String::new()
    };
    if !semantic_text.is_empty() {
        out.push(json!({"role": "system", "content": semantic_text}));
    }

    let dynamic_context = join_dynamic_blocks(&semantic_text, &stm_block);
    CacheFriendlyContext {
        stable_prefix,
        dynamic_context,
        messages: out,
    }
}

/// Build context with an already-resolved `ChatContextPlan` (public pairing API).
///
/// Cache-friendly ordering shared with the built-in agent: `[persona, rules,
/// stable preferences] + conversation_history + [volatile semantic facts]`.
/// `plan.include_wm` is legacy and ignored (the `wm` memory tier is gone).
#[allow(clippy::too_many_arguments)]
pub async fn build_enhanced_context_with_plan(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    user_query: &str,
    conversation_history: &[Value],
    system_prompt: &str,
    app_config: &Value,
    plan: &ChatContextPlan,
    planner_enabled: bool,
) -> Vec<Value> {
    let _ = planner_enabled;
    let mut out = Vec::new();
    if !system_prompt.trim().is_empty() {
        out.push(json!({"role": "system", "content": system_prompt}));
    }
    out.push(json!({"role": "system", "content": MEMORY_CONTEXT_RULES}));

    let stable_prefix = build_stable_prefix(backend, scope, app_config, plan).await;
    if !stable_prefix.is_empty() {
        out.push(json!({"role": "system", "content": stable_prefix}));
    }

    // STM (pairing API only; the built-in agent only injects STM on compaction).
    if plan.stm_last_k > 0 && scope.stm_max_summaries > 0 {
        let max_stm = std::env::var("AGENT_STM_CONTEXT_LAST_K")
            .ok()
            .and_then(|v| v.trim().parse::<i64>().ok())
            .unwrap_or(2)
            .max(0);
        let stm_last_k = if max_stm > 0 {
            plan.stm_last_k.min(max_stm)
        } else {
            0
        };
        let stm_context =
            get_stm_context(backend, scope, user_query, stm_last_k, planner_enabled).await;
        if !stm_context.is_empty() {
            out.push(json!({"role": "system", "content": stm_context}));
        }
    }

    out.extend_from_slice(conversation_history);

    // Volatile semantic facts AFTER conversation history so changing per-turn
    // retrieval never invalidates the history prefix cache.
    if plan.semantic_top_k > 0 && scope.include_semantic {
        let facts =
            get_relevant_semantic_facts(backend, scope, user_query, plan.semantic_top_k).await;
        let text = format_semantic_context(&facts);
        if !text.is_empty() {
            out.push(json!({"role": "system", "content": text}));
        }
    }

    out
}

pub async fn build_enhanced_context(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    user_query: &str,
    conversation_history: &[Value],
    system_prompt: &str,
    app_config: &Value,
) -> Vec<Value> {
    let policy = MemoryPolicy::from_config(app_config);
    let planner = LlmContextPlanner::from_env();
    let planner_enabled = planner.is_enabled();
    let effective_stm_default = if scope.stm_max_summaries != 15 {
        scope.stm_max_summaries
    } else {
        policy.stm_max_summaries
    };
    let defaults = ChatContextPlan {
        include_wm: false,
        include_preferences: scope.effective_include_preferences(app_config),
        preference_keys: default_preference_keys(app_config),
        stm_last_k: effective_stm_default,
        semantic_top_k: if scope.semantic_top_k != 5 {
            scope.semantic_top_k
        } else {
            policy.semantic_top_k
        },
        notes: String::new(),
    };
    let plan = planner.plan(user_query, &defaults).await;
    build_enhanced_context_with_plan(
        backend,
        scope,
        user_query,
        conversation_history,
        system_prompt,
        app_config,
        &plan,
        planner_enabled,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use amf_contract::{
        BackendError, DeleteRequest, GetRequest, MemoryBackend, SearchRequest, WriteRequest,
    };
    use async_trait::async_trait;
    use parking_lot::Mutex;

    #[derive(Default)]
    struct RecordingBackend {
        calls: Mutex<Vec<String>>,
        searches: Mutex<Vec<SearchRequest>>,
        stm_items: Mutex<Vec<Value>>,
        prefs: Mutex<Map<String, Value>>,
        pref_values: Mutex<Map<String, Value>>,
        wm_state: Mutex<Option<Value>>,
        semantic_hits: Mutex<Vec<Value>>,
        graph_hits: Mutex<Vec<Value>>,
    }

    impl RecordingBackend {
        fn has_call_prefix(&self, p: &str) -> bool {
            self.calls.lock().iter().any(|c| c.starts_with(p))
        }
        fn count_tier(&self, prefix: &str) -> usize {
            self.calls
                .lock()
                .iter()
                .filter(|c| c.starts_with(prefix))
                .count()
        }
    }

    #[async_trait]
    impl MemoryBackend for RecordingBackend {
        fn name(&self) -> &str {
            "recording"
        }
        async fn write(&self, _req: WriteRequest) -> Result<Value, BackendError> {
            Ok(json!({"status": "success"}))
        }
        async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
            let tier = req
                .tiers
                .as_ref()
                .and_then(|t| t.first())
                .cloned()
                .unwrap_or_default();
            self.calls.lock().push(format!("memory_search:{tier}"));
            self.searches.lock().push(req.clone());
            if tier == "graph" {
                return Ok(json!({"hits": self.graph_hits.lock().clone()}));
            }
            Ok(json!({"hits": self.semantic_hits.lock().clone()}))
        }
        async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
            match req.tier.as_str() {
                "stm" => {
                    self.calls.lock().push("retrieve_stm".into());
                    let all = self.stm_items.lock().clone();
                    let k = req.limit.unwrap_or(15).max(1) as usize;
                    let start = all.len().saturating_sub(k);
                    Ok(Value::Array(all[start..].to_vec()))
                }
                "wm" => {
                    self.calls.lock().push("retrieve_wm".into());
                    Ok(self.wm_state.lock().clone().unwrap_or(Value::Null))
                }
                "preferences" => {
                    if let Some(key) = req.key {
                        self.calls
                            .lock()
                            .push(format!("retrieve_ltm_preference:{key}"));
                        Ok(self
                            .pref_values
                            .lock()
                            .get(&key)
                            .cloned()
                            .unwrap_or(Value::Null))
                    } else {
                        self.calls.lock().push("list_ltm_preferences".into());
                        Ok(Value::Object(self.prefs.lock().clone()))
                    }
                }
                _ => Ok(Value::Null),
            }
        }
        async fn get(&self, _req: GetRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn delete(&self, _req: DeleteRequest) -> Result<Value, BackendError> {
            Ok(json!({}))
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

    fn base_scope() -> MemoryContextScope {
        MemoryContextScope {
            tenant_id: "t1".into(),
            workspace_id: "ws1".into(),
            user_id: "u1".into(),
            actor_id: "u1".into(),
            actor_role: "user".into(),
            conversation_id: "c1".into(),
            ..Default::default()
        }
    }

    fn rendered(messages: &[Value]) -> String {
        messages
            .iter()
            .filter_map(|m| m.get("content").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn memory_policy_from_config_keys_and_stm_ttl_alias() {
        let p = MemoryPolicy::from_config(&json!({"stm_max_summaries": 7, "wm_max_size": 99}));
        assert_eq!(p.stm_max_summaries, 7);
        assert_eq!(p.wm_max_size, 99);
        assert_eq!(p.stm_ttl_s, 1800);
        assert_eq!(p.semantic_top_k, 5);
        assert_eq!(
            p.wm_ttl_s, 0,
            "wm memory tier removed; legacy wm_ttl_s is 0/ignored"
        );
        assert!((p.stm_relevance_threshold - 0.3).abs() < 1e-9);
        assert_eq!(p.stm_top_k, 5);

        assert_eq!(
            MemoryPolicy::from_config(&json!({"stm_ttl": 60})).stm_ttl_s,
            60
        );
        assert_ne!(
            MemoryPolicy::from_config(&json!({"stm_ttl_s": 60})).stm_ttl_s,
            60,
            "stm_ttl_s is NOT an accepted alias"
        );
        assert_eq!(
            MemoryPolicy::from_config(&json!({"semantic_top_k": 0})).semantic_top_k,
            0
        );
    }

    #[test]
    fn context_budget_available_tokens_non_negative() {
        for reserved in [0usize, 50] {
            let b = ContextBudget {
                max_tokens: 10,
                reserved_response_tokens: reserved,
            };
            assert!(b.available_tokens() as i64 >= 0);
        }
        assert_eq!(
            (ContextBudget {
                max_tokens: 10,
                reserved_response_tokens: 50
            })
            .available_tokens(),
            0
        );
    }

    #[test]
    fn context_assembler_dedup_and_budget_trace() {
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "hello"}),
            json!({"role": "assistant", "content": "world"}),
            json!({"role": "assistant", "content": "world"}),
        ];
        for i in 0..30 {
            messages.push(json!({"role": "user", "content": format!("old message {i} {}", "hello ".repeat(50))}));
        }
        let budget = ContextBudget {
            max_tokens: 120,
            reserved_response_tokens: 0,
        };
        let (out, trace) = compact_under_budget(&messages, &budget, &ContextPolicy::default());
        assert_eq!(trace.context_hash.len(), 64);
        assert!(trace.context_hash.chars().all(|c| c.is_ascii_hexdigit()));
        let mut seen = HashSet::new();
        for m in &out {
            let key = (
                m["role"].as_str().unwrap().to_string(),
                m["content"].as_str().unwrap().to_string(),
            );
            assert!(
                seen.insert(key),
                "duplicate (role, content) must be removed"
            );
        }
        assert!(trace
            .excluded
            .iter()
            .any(|e| e.get("reason").and_then(Value::as_str) == Some("budget")));
        assert!(trace
            .excluded
            .iter()
            .any(|e| e.get("reason").and_then(Value::as_str) == Some("dedup")));
        assert!(out
            .iter()
            .any(|m| m["role"] == "system" && m["content"] == "sys"));
    }

    #[test]
    fn prune_history_preserves_pairs_and_recent_turns() {
        // MAX_HISTORY_SIZE = 100 messages.
        let mut history: Vec<Value> = Vec::new();
        for i in 0..120 {
            history.push(json!({"role": "user", "content": format!("query_{i}")}));
            history.push(json!({"role": "assistant", "content": format!("response_{i}")}));
        }
        prune_history(&mut history, 100);
        assert!(history.len() <= 100);
        assert_eq!(history.len() % 2, 0);
        for (i, m) in history.iter().enumerate() {
            let expected = if i % 2 == 0 { "user" } else { "assistant" };
            assert_eq!(m["role"].as_str().unwrap(), expected);
        }
        assert!(!history[0]["content"]
            .as_str()
            .unwrap()
            .starts_with("query_0\""));
        assert_eq!(history[history.len() - 2]["content"], "query_119");
        assert_eq!(history.last().unwrap()["content"], "response_119");

        let mut within: Vec<Value> = vec![json!({"role": "user", "content": "q"})];
        prune_history(&mut within, 100);
        assert_eq!(within.len(), 1);
    }

    #[test]
    fn text_relevance_overlap_and_keywords() {
        assert!(
            (crate::text_relevance::calculate_relevance(
                "项目管理很重要",
                &["项目".into(), "管理".into()]
            ) - 1.0)
                .abs()
                < 1e-9
        );
        assert_eq!(
            crate::text_relevance::calculate_relevance("", &["a".into()]),
            0.0
        );
        assert_eq!(crate::text_relevance::calculate_relevance("text", &[]), 0.0);
        let kws = crate::text_relevance::extract_keywords("项目管理需要协调团队和资源", 10);
        assert!(kws
            .iter()
            .all(|k| !matches!(k.as_str(), "的" | "了" | "和" | "the")));
        assert!(crate::text_relevance::estimate_tokens("Hello world") >= 1);
        assert_eq!(crate::text_relevance::estimate_tokens("你好世界"), 4);
    }

    #[tokio::test]
    async fn stm_max_summaries_zero_skips_stm_backend_reads() {
        let backend = RecordingBackend::default();
        backend
            .stm_items
            .lock()
            .push(json!({"summary": "s1", "round_id": 1}));
        let scope = MemoryContextScope {
            stm_max_summaries: 0,
            include_graph: false,
            include_semantic: false,
            include_preferences: false,
            ..base_scope()
        };
        let out =
            build_enhanced_context(backend_ref(&backend), &scope, "hi", &[], "sys", &json!({}))
                .await;
        assert!(!rendered(&out).contains("## Relevant Conversation History"));
        assert!(!backend.has_call_prefix("retrieve_stm"));
    }

    fn backend_ref(b: &RecordingBackend) -> &dyn MemoryBackend {
        b
    }

    #[tokio::test]
    async fn include_preferences_false_skips_preference_reads() {
        let backend = RecordingBackend::default();
        backend
            .prefs
            .lock()
            .insert("response_style".into(), json!("简洁"));
        let scope = MemoryContextScope {
            include_preferences: false,
            include_semantic: false,
            include_graph: false,
            stm_max_summaries: 0,
            ..base_scope()
        };
        let out = build_enhanced_context(&backend, &scope, "hi", &[], "sys", &json!({})).await;
        assert!(!rendered(&out).contains("## User Preferences"));
        assert!(!backend.has_call_prefix("list_ltm_preferences"));
        assert!(!backend.has_call_prefix("retrieve_ltm_preference"));
        // Opt-out via app_config also works:
        let scope2 = base_scope();
        let out2 = build_enhanced_context(
            &backend,
            &scope2,
            "hi",
            &[],
            "sys",
            &json!({"include_preferences": false}),
        )
        .await;
        assert!(!rendered(&out2).contains("## User Preferences"));
    }

    #[tokio::test]
    async fn stm_relevance_threshold_and_top_k_filter_and_order() {
        let backend = RecordingBackend::default();
        {
            let mut items = backend.stm_items.lock();
            items.push(
                json!({"summary": "alpha beta gamma", "round_id": 1, "final_answer": "s_alpha"}),
            );
            items.push(json!({"summary": "alpha beta", "round_id": 2, "final_answer": "s_beta"}));
            items.push(json!({"summary": "alpha", "round_id": 3, "final_answer": "s_low"}));
            items.push(json!({"summary": "completely unrelated zebra", "round_id": 4, "final_answer": "s_none"}));
        }
        // Keywords: extract_keywords("alpha beta", 10) -> ["alpha", "beta"] (ASCII words len >= 2)
        let kws = crate::text_relevance::extract_keywords("alpha beta", 10);
        assert_eq!(kws.len(), 2, "keywords={kws:?}");
        let filtered = get_relevant_stm_summaries_from(
            &backend
                .stm_items
                .lock()
                .iter()
                .filter_map(|v| v.as_object().cloned())
                .collect::<Vec<_>>(),
            &kws,
            0.4,
            2,
        );
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0]["summary"], "alpha beta gamma");
        assert_eq!(filtered[1]["summary"], "alpha beta");
        assert!((filtered[0]["relevance_score"].as_f64().unwrap() - 1.0).abs() < 1e-9);
        assert!((filtered[1]["relevance_score"].as_f64().unwrap() - 1.0).abs() < 1e-9);

        // Filtered list formatted into prompt (top_k = 1 keeps only top item)
        let only_one = get_relevant_stm_summaries_from(
            &backend
                .stm_items
                .lock()
                .iter()
                .filter_map(|v| v.as_object().cloned())
                .collect::<Vec<_>>(),
            &kws,
            0.5,
            1,
        );
        assert_eq!(only_one.len(), 1);
        let fmt = format_stm_context(&only_one);
        assert!(fmt.contains("Round 1"));
        assert!(fmt.contains("[Relevance: 1.00]"));

        // None pass threshold -> fallback to recent `summaries`.
        let fallback_filtered = get_relevant_stm_summaries_from(
            &backend
                .stm_items
                .lock()
                .iter()
                .filter_map(|v| v.as_object().cloned())
                .collect::<Vec<_>>(),
            &kws,
            1.5, // impossible threshold
            2,
        );
        assert!(fallback_filtered.is_empty());
    }

    #[tokio::test]
    async fn removed_graph_memory_lane_never_searched_or_rendered() {
        let backend = RecordingBackend::default();
        backend.graph_hits.lock().push(json!({
            "snippet": "marts.finance_mrr -[depends_on]-> fact_orders",
            "metadata": {"subject": "marts.finance_mrr", "relation": "depends_on", "obj": "fact_orders"},
            "entry_id": "g1",
        }));
        let scope = MemoryContextScope {
            include_semantic: false,
            semantic_top_k: 0,
            include_preferences: false,
            stm_max_summaries: 0,
            include_graph: true,
            graph_top_k: 2,
            include_wm: true,
            ..base_scope()
        };
        let out =
            build_enhanced_context(&backend, &scope, "finance_mrr", &[], "sys", &json!({})).await;
        let txt = rendered(&out);
        assert!(
            !txt.contains("## Knowledge Graph"),
            "graph lane must never render: {txt}"
        );
        assert!(
            !txt.contains("## Working Memory"),
            "wm lane must never render: {txt}"
        );
        let graph_searches: Vec<_> = backend
            .searches
            .lock()
            .iter()
            .filter(|s| s.tiers.as_deref() == Some(["graph".to_string()].as_slice()))
            .cloned()
            .collect();
        assert!(
            graph_searches.is_empty(),
            "graph tier must never be searched"
        );
        assert!(
            !backend.calls.lock().iter().any(|c| c == "retrieve_wm"),
            "wm tier must never be read"
        );
    }

    #[tokio::test]
    async fn semantic_top_k_from_policy_and_explicit_zero_search_limits() {
        let backend = RecordingBackend::default();
        backend
            .semantic_hits
            .lock()
            .push(json!({"snippet": "fact", "entry_id": "e1"}));
        assert!(
            get_relevant_semantic_facts(&backend, &base_scope(), "hello", 0)
                .await
                .is_empty()
        );
        assert!(!backend.has_call_prefix("memory_search"));

        let scope = MemoryContextScope {
            semantic_top_k: 3,
            include_graph: false,
            include_preferences: false,
            stm_max_summaries: 0,
            ..base_scope()
        };
        let out = build_enhanced_context(&backend, &scope, "hello", &[], "sys", &json!({})).await;
        assert!(rendered(&out).contains("## Relevant Semantic Facts"));
        assert_eq!(backend.searches.lock()[0].top_k, 13);
        let scope_off = MemoryContextScope {
            semantic_top_k: 5,
            include_semantic: false,
            include_graph: false,
            include_preferences: false,
            stm_max_summaries: 0,
            ..base_scope()
        };
        let before = backend.count_tier("memory_search");
        build_enhanced_context(&backend, &scope_off, "hello", &[], "sys", &json!({})).await;
        assert_eq!(backend.count_tier("memory_search"), before);
    }

    #[tokio::test]
    async fn semantic_fallback_queries_clean_snippets_and_safety() {
        let backend = RecordingBackend::default();
        backend.semantic_hits.lock().push(json!({"snippet": "<!-- am:entry {\"source\":\"demo_fixture_20260613\"} --> [Northstar] fact", "entry_id": "s1"}));
        backend
            .semantic_hits
            .lock()
            .push(json!({"snippet": "\"memory_kind\":\"semantic_fact\",\"tenant_id\":\"t\""}));
        let facts = get_relevant_semantic_facts(&backend, &base_scope(), "Northstar", 1).await;
        assert_eq!(facts.len(), 1);
        assert_eq!(facts[0], "Northstar fact");
        assert!(!facts[0].contains("am:entry"));

        let queries = semantic_queries(
            "我现在这个 Northstar DW Ops 里，finance_mrr 的 freshness SLA 是什么？",
        );
        assert_eq!(
            queries[0],
            "我现在这个 Northstar DW Ops 里，finance_mrr 的 freshness SLA 是什么？"
        );
        assert_eq!(queries[1], "finance_mrr");
    }

    #[tokio::test]
    async fn preference_selection_truncation_and_synthetic_filtering() {
        let backend = RecordingBackend::default();
        {
            let mut pv = backend.pref_values.lock();
            pv.insert("response_style".into(), json!("中文简洁"));
            pv.insert(
                "bulk_pref_013".into(),
                json!("FAKE_MEMORY_BULK_ZBY_20260613: preference noise"),
            );
        }
        let out = build_enhanced_context_with_plan(
            &backend,
            &base_scope(),
            "hello",
            &[],
            "sys",
            &json!({}),
            &ChatContextPlan {
                include_wm: false,
                include_preferences: true,
                preference_keys: vec![" response_style ".into(), "bulk_pref_013".into()],
                stm_last_k: 0,
                semantic_top_k: 0,
                notes: String::new(),
            },
            false,
        )
        .await;
        let txt = rendered(&out);
        assert!(txt.contains("## User Preferences"));
        assert!(txt.contains("response_style: 中文简洁"));
        assert!(
            !txt.contains("bulk_pref_013"),
            "synthetic pref value filtered: {txt}"
        );
        assert!(backend.has_call_prefix("retrieve_ltm_preference:response_style"));
        assert!(backend.has_call_prefix("retrieve_ltm_preference:bulk_pref_013"));
        assert!(!backend.has_call_prefix("list_ltm_preferences"));
    }

    #[tokio::test]
    async fn working_memory_memory_tier_never_used_in_context() {
        let backend = RecordingBackend::default();
        backend
            .wm_state
            .lock()
            .replace(json!({"status": "active", "goal": "g"}));
        let scope = MemoryContextScope {
            include_wm: true,
            include_graph: true,
            ..base_scope()
        };
        let out =
            build_enhanced_context(&backend, &scope, "continue", &[], "sys", &json!({})).await;
        assert!(
            !backend.has_call_prefix("retrieve_wm"),
            "wm memory tier must never be read"
        );
        assert!(!rendered(&out).contains("Working Memory"));
    }

    #[test]
    fn wm_state_steering_prompt_exact_text() {
        let wm = json!({
            "mode": "step_mode", "status": "active", "goal": "Ship X",
            "steps": [{"id": "1", "text": "One", "status": "done"}, {"id": "2", "text": "Two", "status": "todo"}]
        });
        assert!(crate::wm::has_active_step_mode_wm(Some(&wm)));
        let next = crate::wm::next_wm_step(Some(&wm)).unwrap();
        assert_eq!(next["id"], "2");
        let s = crate::turn_support::build_step_mode_steering_prompt(true, Some(&wm)).unwrap();
        assert!(s.contains("You are executing a long-running task step-by-step."));
        assert!(s.contains("Goal: Ship X"));
        assert!(s.contains("Next step (2): Two"));
        assert!(s.contains(
            "manage_working_memory(action=\"update_step\", step_id=\"2\", status=\"done\")"
        ));

        let completed = json!({"mode": "step_mode", "status": "active", "goal": "g", "steps": [{"id": "1", "text": "One", "status": "done"}]});
        assert!(!crate::wm::has_active_step_mode_wm(Some(&completed)));
        let cancelled = json!({"mode": "step_mode", "status": "cancelled", "goal": "g", "steps": [{"id": "1", "text": "One", "status": "todo"}]});
        assert!(!crate::wm::has_active_step_mode_wm(Some(&cancelled)));
        let non_step = json!({"status": "active", "goal": "g", "steps": [{"id": "1", "text": "One", "status": "todo"}]});
        assert!(!crate::wm::has_active_step_mode_wm(Some(&non_step)));
    }
}

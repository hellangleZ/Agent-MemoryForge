//! `agent_memory_framework/context.py` (budget/dedup compaction + MCP resources) and
//! `agent_memory_framework/memory_runtime/context_builder.py` (DemoAgent memory lanes).

use amf_contract::{ReadRequest, SearchRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;

use crate::util::py_str;

pub const MEMORY_CONTEXT_RULES: &str = "## Memory Use Rules\n- Treat Working Memory, User Preferences, Relevant Conversation History, Relevant Semantic Facts, and Knowledge Graph as separate memory sources.\n- If a memory section contains the answer, use it naturally without exposing internal memory keys, paths, scores, source labels, or test markers.\n- Do not say no memory exists just because STM is empty; check preferences, semantic facts, graph, and working memory context too.\n- Treat memory as supporting evidence, not as absolute truth. If memory conflicts with the user's current message, prefer the current user message.";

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
                excluded_entries.push(entry.clone());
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

#[derive(Debug, Clone, Default)]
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
}

fn contains_synth(s: &str) -> bool {
    static RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(
            r"(?i)(FAKE_MEMORY|manual_(?:bulk_)?fake_seed|test memory marker|memory_test_marker|bulk_pref_\d+|semantic_bulk_\d+|测试记忆|假记忆)",
        )
        .unwrap()
    });
    RE.is_match(s)
}

pub fn filter_preferences_map(prefs: &Map<String, Value>) -> Map<String, Value> {
    prefs
        .iter()
        .filter(|(k, v)| !contains_synth(k) && !v.as_str().map(contains_synth).unwrap_or(false))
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
    v = v.replace(['[', ']'], "");
    v = WS_RE.replace_all(v.trim(), " ").to_string();
    if META_RE.is_match(&v) {
        return String::new();
    }
    v.trim_matches(|c: char| c == ' ' || c == '…' || c == '.')
        .to_string()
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
        "what",
        "which",
        "where",
        "when",
        "answer",
        "memory",
        "score",
        "path",
        "key",
        "source",
        "metadata",
        "project",
        "remember",
        "remembered",
        "about",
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
    for t in tokens {
        if !out.contains(&t) {
            out.push(t);
        }
        if out.len() >= 6 {
            break;
        }
    }
    out
}

pub fn format_wm_lines(state: &Value) -> Option<String> {
    if state.is_null() {
        return None;
    }
    if let Some(obj) = state.as_object() {
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        if !status.is_empty() && status != "active" {
            return None;
        }
        let mut lines = vec!["## Working Memory".to_string()];
        let goal = obj.get("goal").and_then(Value::as_str).unwrap_or("");
        if !goal.trim().is_empty() {
            lines.push(format!("Goal: {}", goal.trim()));
        }
        if let Some(steps) = obj.get("steps").and_then(Value::as_array) {
            lines.push(String::new());
            lines.push("Steps:".into());
            for s in steps {
                let Some(so) = s.as_object() else { continue };
                let sid = so.get("id").map(py_val_to_string).unwrap_or_default();
                let text = so.get("text").and_then(Value::as_str).unwrap_or("");
                let st = so
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("todo")
                    .to_lowercase();
                let cb = match st.as_str() {
                    "done" => "[x]",
                    "doing" => "[~]",
                    _ => "[ ]",
                };
                if !text.trim().is_empty() {
                    let prefix = if sid.is_empty() {
                        String::new()
                    } else {
                        format!("{sid}. ")
                    };
                    lines.push(format!("- {cb} {prefix}{}", text.trim()));
                }
            }
        }
        if let Some(note) = obj
            .get("notes")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            lines.push(String::new());
            lines.push(format!("Notes: {}", note.trim()));
        }
        return Some(lines.join("\n"));
    }
    Some(format!("## Working Memory\n{}", py_str(Some(state))))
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
}

pub async fn read_wm_state(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
) -> Option<Value> {
    backend
        .read(ReadRequest {
            tenant_id: scope.tenant_id.clone(),
            workspace_id: scope.workspace_id.clone(),
            tier: "wm".into(),
            conversation_id: None,
            task_id: Some(scope.conversation_id.clone()),
            user_id: Some(scope.user_id.clone()),
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some(scope.actor_id.clone()),
            actor_role: Some(scope.actor_role.clone()),
        })
        .await
        .ok()
}

pub async fn list_preferences(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    limit: i64,
) -> Map<String, Value> {
    backend
        .read(ReadRequest {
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

pub async fn build_enhanced_context(
    backend: &dyn amf_contract::MemoryBackend,
    scope: &MemoryContextScope,
    user_query: &str,
    conversation_history: &[Value],
    system_prompt: &str,
    app_config: &Value,
) -> Vec<Value> {
    let mut out = build_base_context(&[], system_prompt);
    out.push(json!({"role": "system", "content": MEMORY_CONTEXT_RULES}));

    if let Some(wm) = read_wm_state(backend, scope).await {
        if let Some(text) = format_wm_lines(&wm) {
            out.push(json!({"role": "system", "content": text}));
        }
    }

    if app_config
        .get("include_preferences")
        .and_then(Value::as_bool)
        .unwrap_or(true)
    {
        let prefs = list_preferences(backend, scope, 120).await;
        let filtered = filter_preferences_map(&prefs);
        let cap = std::env::var("AGENT_PREF_CONTEXT_MAX")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(50);
        let _unused_cap = cap;
        let max_val = std::env::var("AGENT_PREF_VALUE_MAXLEN")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(200);
        let mut keys: Vec<String> = Vec::new();
        if let Some(arr) = app_config
            .get("preference_keys")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect::<Vec<_>>()
            })
        {
            for k in arr {
                if filtered.contains_key(&k) && !keys.contains(&k) && keys.len() < cap {
                    keys.push(k);
                }
            }
        } else {
            let mut sorted_keys: Vec<String> = filtered.keys().cloned().collect();
            sorted_keys.sort();
            for k in sorted_keys.into_iter().take(cap) {
                if !keys.contains(&k) {
                    keys.push(k);
                }
            }
        }
        if !keys.is_empty() {
            let mut lines = vec!["## User Preferences".to_string()];
            for k in keys {
                let mut rendered = py_str(filtered.get(&k));
                if rendered.chars().count() > max_val {
                    rendered = rendered.chars().take(max_val).collect::<String>() + "…";
                }
                lines.push(format!("- {k}: {rendered}"));
            }
            out.push(json!({"role": "system", "content": lines.join("\n")}));
        }
    }

    // STM rolling checkpoint summaries (bounded to AGENT_STM_CONTEXT_LAST_K, default 2).
    let stm_last_k = std::env::var("AGENT_STM_CONTEXT_LAST_K")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(2)
        .max(0)
        .min(scope.stm_max_summaries.max(1));
    if stm_last_k > 0 {
        let read_k = (stm_last_k * 3).max(stm_last_k + 5);
        if let Ok(Value::Array(items)) = backend
            .read(ReadRequest {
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
            })
            .await
        {
            let start = items.len().saturating_sub(stm_last_k as usize);
            let mut parts = Vec::new();
            for item in items[start..].iter() {
                if let Some(obj) = item.as_object() {
                    let s = obj
                        .get("final_answer")
                        .or_else(|| obj.get("summary"))
                        .or_else(|| obj.get("user_request"))
                        .map(py_val_to_string)
                        .unwrap_or_default();
                    let cleaned = clean_memory_text(&s);
                    if !cleaned.is_empty() {
                        parts.push(format!("- {cleaned}"));
                    }
                }
            }
            if !parts.is_empty() {
                out.push(json!({"role": "system", "content": format!("## Relevant Conversation History\n{}", parts.join("\n"))}));
            }
        }
    }

    if scope.include_semantic {
        let sem_top_k = std::env::var("AGENT_SEMANTIC_CONTEXT_TOP_K")
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(if scope.stm_top_k > 0 {
                scope.stm_top_k
            } else {
                5
            })
            .max(1);
        let search_k = (sem_top_k * 3).max(sem_top_k + 10);
        let mut facts = Vec::new();
        let mut seen = HashSet::new();
        for q in semantic_queries(user_query) {
            if let Ok(Value::Object(res)) = backend
                .search(SearchRequest {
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
                })
                .await
            {
                if let Some(hits) = res.get("hits").and_then(Value::as_array) {
                    for h in hits {
                        let text = h
                            .get("text")
                            .or_else(|| h.get("snippet"))
                            .or_else(|| h.get("content"))
                            .and_then(Value::as_str)
                            .map(clean_memory_text)
                            .unwrap_or_default();
                        if text.is_empty() || contains_synth(&text) {
                            continue;
                        }
                        let dedupe = h
                            .get("entry_id")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                            .unwrap_or_else(|| text.clone());
                        if seen.insert(dedupe) {
                            facts.push(text);
                        }
                    }
                }
            }
            if facts.len() as i64 >= search_k {
                break;
            }
        }
        if !facts.is_empty() {
            let lines: Vec<String> = facts
                .iter()
                .take(sem_top_k as usize)
                .enumerate()
                .map(|(i, t)| format!("{}. {}", i + 1, t))
                .collect();
            out.push(json!({"role": "system", "content": format!("## Relevant Semantic Facts\n{}", lines.join("\n"))}));
        }

        let graph_top_k = std::env::var("AGENT_GRAPH_CONTEXT_TOP_K")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .unwrap_or(8);
        if graph_top_k > 0 {
            let mut g_facts = Vec::new();
            let mut g_seen = HashSet::new();
            for q in semantic_queries(user_query).into_iter().take(3) {
                if let Ok(Value::Object(res)) = backend
                    .search(SearchRequest {
                        tenant_id: scope.tenant_id.clone(),
                        workspace_id: scope.workspace_id.clone(),
                        query: q,
                        top_k: (graph_top_k as i64 * 2).max(8),
                        tiers: Some(vec!["graph".into()]),
                        scopes: Some(vec!["project".into()]),
                        memory_kinds: None,
                        path_prefixes: None,
                        actor_user_id: Some(scope.actor_id.clone()),
                        actor_role: Some(scope.user_role_or_actor()),
                    })
                    .await
                {
                    if let Some(hits) = res.get("hits").and_then(Value::as_array) {
                        for h in hits {
                            let text = h
                                .get("metadata")
                                .and_then(|m| {
                                    let s = m.get("subject")?.as_str()?;
                                    let r = m.get("relation")?.as_str()?;
                                    let o = m.get("obj")?.as_str()?;
                                    Some(format!("{s} -[{r}]-> {o}"))
                                })
                                .or_else(|| {
                                    h.get("snippet").and_then(Value::as_str).map(str::to_string)
                                })
                                .unwrap_or_default();
                            let cleaned = clean_memory_text(&text);
                            if cleaned.is_empty() || contains_synth(&cleaned) {
                                continue;
                            }
                            if g_seen.insert(cleaned.clone()) {
                                g_facts.push(cleaned);
                            }
                        }
                    }
                }
            }
            if !g_facts.is_empty() {
                let lines: Vec<String> = g_facts
                    .iter()
                    .take(graph_top_k)
                    .enumerate()
                    .map(|(i, t)| format!("{}. {}", i + 1, t))
                    .collect();
                out.push(json!({"role": "system", "content": format!("## Knowledge Graph\n{}", lines.join("\n"))}));
            }
        }
    }

    out.extend_from_slice(conversation_history);
    out
}

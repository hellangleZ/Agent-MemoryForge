//! Deterministic first-pass tool routing (`agent_memory_framework/tool_intent.py`).

use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;

static TOKEN_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[a-z0-9]+").unwrap());

const DOCUMENTATION_TOOL_NAMESPACES: &[&str] = &["context7"];
const DATABASE_TOOL_NAMESPACES: &[&str] = &["neon", "supabase"];
const DOCUMENTATION_LOOKUP_HINTS: &[&str] = &[
    "api doc",
    "api docs",
    "api reference",
    "documentation",
    "docs",
    "framework",
    "library",
    "official doc",
    "package",
    "reference",
    "sdk",
    "文档",
    "官方文档",
    "库",
    "框架",
    "包",
];
const DATABASE_TOOL_LOOKUP_HINTS: &[&str] = &[
    "database",
    "db",
    "delete",
    "insert",
    "migration",
    "pgvector",
    "postgres",
    "postgresql",
    "query",
    "rls",
    "schema",
    "select",
    "sql",
    "table",
    "update",
    "upsert",
    "数据库",
    "数据表",
    "表",
    "表结构",
    "迁移",
    "查询",
    "索引",
    "向量库",
];
const GENERIC_EXTERNAL_TOOL_HINTS: &[&str] = &[
    "mcp",
    "tool",
    "tools",
    "call tool",
    "use tool",
    "调用工具",
    "使用工具",
    "外部工具",
];
const TOOL_NAME_STOPWORDS: &[&str] = &[
    "api", "call", "create", "delete", "execute", "fetch", "find", "get", "id", "list", "read",
    "resolve", "run", "search", "set", "tool", "update", "write",
];

pub fn normalize_query(q: &str) -> String {
    q.trim().to_lowercase()
}

pub fn is_external_tool_name(name: &str) -> bool {
    name.trim().contains('.')
}

pub fn tool_namespace(name: &str) -> String {
    let raw = name.trim().to_lowercase();
    raw.split_once('.')
        .map(|(ns, _)| ns.to_string())
        .unwrap_or_default()
}

pub fn query_mentions_tool_name(namespace: &str, raw_tool_name: &str, lowered_query: &str) -> bool {
    if !namespace.is_empty() && lowered_query.contains(namespace) {
        return true;
    }
    for token in TOKEN_RE.find_iter(raw_tool_name).map(|m| m.as_str()) {
        if token.len() < 3 || TOOL_NAME_STOPWORDS.contains(&token) {
            continue;
        }
        let re = Regex::new(&format!(
            r"(?<![a-z0-9]){}(?![a-z0-9])",
            regex::escape(token)
        ))
        .ok();
        if re.map(|r| r.is_match(lowered_query)).unwrap_or(false) {
            return true;
        }
    }
    false
}

pub fn query_matches_tool_description(
    raw_tool_name: &str,
    description: &str,
    lowered_query: &str,
) -> bool {
    let query_tokens: HashSet<&str> = TOKEN_RE
        .find_iter(lowered_query)
        .map(|m| m.as_str())
        .filter(|t| t.len() >= 3 && !TOOL_NAME_STOPWORDS.contains(t))
        .collect();
    if query_tokens.is_empty() {
        return false;
    }
    let hay = format!("{raw_tool_name} {description}");
    let tool_tokens: HashSet<&str> = TOKEN_RE
        .find_iter(&hay)
        .map(|m| m.as_str())
        .filter(|t| t.len() >= 3 && !TOOL_NAME_STOPWORDS.contains(t))
        .collect();
    query_tokens.intersection(&tool_tokens).count() >= 2
}

pub fn should_discover_namespace(namespace: &str, user_query: &str) -> bool {
    let lowered = normalize_query(user_query);
    let ns = namespace.trim().to_lowercase();
    if lowered.is_empty() || ns.is_empty() {
        return false;
    }
    if lowered.contains(&ns) {
        return true;
    }
    if DOCUMENTATION_TOOL_NAMESPACES.contains(&ns.as_str()) {
        return DOCUMENTATION_LOOKUP_HINTS
            .iter()
            .any(|h| lowered.contains(h));
    }
    if DATABASE_TOOL_NAMESPACES.contains(&ns.as_str()) {
        return DATABASE_TOOL_LOOKUP_HINTS
            .iter()
            .any(|h| lowered.contains(h));
    }
    GENERIC_EXTERNAL_TOOL_HINTS
        .iter()
        .any(|h| lowered.contains(h))
}

pub fn should_discover_external_tools(user_query: &str, namespaces: Option<&[String]>) -> bool {
    let lowered = normalize_query(user_query);
    if lowered.is_empty() {
        return false;
    }
    if let Some(list) = namespaces {
        if !list.is_empty() {
            return list
                .iter()
                .any(|ns| should_discover_namespace(ns, &lowered));
        }
    }
    DOCUMENTATION_LOOKUP_HINTS
        .iter()
        .chain(DATABASE_TOOL_LOOKUP_HINTS.iter())
        .chain(GENERIC_EXTERNAL_TOOL_HINTS.iter())
        .any(|h| lowered.contains(h))
}

pub fn should_expose_tool(tool: &Value, user_query: &str) -> bool {
    let name = tool
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() || !is_external_tool_name(name) {
        return true;
    }
    let lowered = normalize_query(user_query);
    if lowered.is_empty() {
        return false;
    }
    let lower_name = name.to_lowercase();
    let (namespace, raw_tool_name) = lower_name.split_once('.').unwrap_or((name, ""));
    if query_mentions_tool_name(namespace, raw_tool_name, &lowered) {
        return true;
    }
    if DOCUMENTATION_TOOL_NAMESPACES.contains(&namespace) {
        return DOCUMENTATION_LOOKUP_HINTS
            .iter()
            .any(|h| lowered.contains(h));
    }
    if DATABASE_TOOL_NAMESPACES.contains(&namespace) {
        return DATABASE_TOOL_LOOKUP_HINTS
            .iter()
            .any(|h| lowered.contains(h));
    }
    let description = tool
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    query_matches_tool_description(raw_tool_name, &description, &lowered)
}

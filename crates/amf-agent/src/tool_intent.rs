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
        // Python `(?<![a-z0-9])token(?![a-z0-9])` — equivalent manual boundary scan
        // since Rust's `regex` crate intentionally omits look-around.
        let bytes = lowered_query.as_bytes();
        let tb = token.as_bytes();
        let mut start = 0usize;
        while let Some(rel) = lowered_query[start..].find(token) {
            let pos = start + rel;
            let left_ok = pos == 0 || {
                let prev = bytes[pos - 1];
                !(prev.is_ascii_lowercase() || prev.is_ascii_digit())
            };
            let end = pos + tb.len();
            let right_ok = end >= bytes.len()
                || !(bytes[end].is_ascii_lowercase() || bytes[end].is_ascii_digit());
            if left_ok && right_ok {
                return true;
            }
            start = pos + 1;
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn business_memory_question_does_not_discover_context7_or_database_tools() {
        let query =
            "我现在这个 Northstar DW Ops 里，finance_mrr 的 freshness SLA 是什么？它上游依赖什么？";
        assert!(!should_discover_namespace("context7", query));
        assert!(!should_discover_namespace("supabase", query));
        let ns = vec!["context7".to_string(), "supabase".to_string()];
        assert!(!should_discover_external_tools(query, Some(&ns)));
        assert!(!should_expose_tool(
            &json!({"name": "context7.resolve-library-id"}),
            query
        ));
    }

    #[test]
    fn documentation_question_discovers_context7_only() {
        let query = "查一下 React useEffect 的官方文档";
        assert!(should_discover_namespace("context7", query));
        assert!(!should_discover_namespace("supabase", query));
        let ns = vec!["context7".to_string(), "supabase".to_string()];
        assert!(should_discover_external_tools(query, Some(&ns)));
        assert!(should_expose_tool(
            &json!({"name": "context7.resolve-library-id"}),
            query
        ));
    }

    #[test]
    fn database_question_discovers_database_tools_only() {
        let query = "帮我查一下 Supabase 的表结构和 SQL";
        assert!(!should_discover_namespace("context7", query));
        assert!(should_discover_namespace("supabase", query));
        let ns = vec!["context7".to_string(), "supabase".to_string()];
        assert!(should_discover_external_tools(query, Some(&ns)));
        assert!(should_expose_tool(
            &json!({"name": "supabase.execute-sql"}),
            query
        ));
    }

    #[test]
    fn unknown_tool_requires_explicit_namespace_or_description_match() {
        let tool = json!({
            "name": "warehouse.lookup-lineage",
            "description": "Lookup data warehouse table lineage and upstream dependencies.",
        });
        assert!(!should_discover_namespace(
            "warehouse",
            "finance_mrr 上游依赖是什么？"
        ));
        assert!(should_discover_namespace(
            "warehouse",
            "用 warehouse 查 finance_mrr 上游依赖"
        ));
        assert!(!should_expose_tool(&tool, "finance_mrr 上游依赖是什么？"));
        assert!(should_expose_tool(
            &tool,
            "用 warehouse 查 finance_mrr 上游依赖"
        ));
        // Word-boundary matching for non-stopword tool token (previously broken regex lookaround).
        assert!(query_mentions_tool_name(
            "foo",
            "lookup-bar",
            "please lookup this"
        ));
        assert!(!query_mentions_tool_name(
            "foo",
            "lookup-bar",
            "mylookupxyz"
        ));
    }
}

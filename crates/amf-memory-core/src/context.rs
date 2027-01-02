//! Agent-ready `/context` assembly over the 3-tier memory model
//! (`preferences`, `semantic`, `stm`).
//!
//! # Three-tier lanes
//!
//! Only three memory lanes exist: `preferences` (`## User Preferences`),
//! `semantic` (`## Relevant Semantic Facts`) and `stm`
//! (`## Recent Conversation Memory`). The legacy `wm` and `graph` tiers are
//! removed; `ContextRequest::include_graph`, `ContextRequest::include_wm`,
//! `ContextRequest::graph_top_k` and `ContextRequest::task_id` are accepted for
//! JSON compatibility and ignored — `/context` never issues a `wm` or `graph`
//! backend call, even with the defaults (`include_graph` defaults to `true`).
//!
//! # Prefix Cache separation
//!
//! The response is split into two independently usable blocks:
//!
//! * `stable_prefix` — only the deterministic `## User Preferences` block (keys
//!   sorted ascending so the bytes never depend on map insertion order;
//!   preferences are upsert-only, so it only changes when a preference does).
//!   Place it in the cacheable `system` prompt.
//! * `dynamic_context` — per-turn block: `## Relevant Semantic Facts`
//!   (query-ranked) followed by `## Recent Conversation Memory` (STM chunk
//!   summaries oldest → newest). Place it after the conversation history.
//!
//! `content` is the legacy combined prompt:
//! `system_prompt` (if non-blank, trimmed) → `SDK_MEMORY_CONTEXT_RULES.trim()`
//! → `stable_prefix` (if non-empty) → `dynamic_context` (if non-empty), joined
//! with `"\n\n"` and truncated by `max_chars` (`0` = unlimited; Python slice +
//! `.rstrip()` + `"\n..."`). `max_chars` bounds `content` only: `stable_prefix`
//! and `dynamic_context` are the unbudgeted section strings so callers that
//! place them independently do not inherit an arbitrary cut. `messages` is a
//! single system message carrying `content`.
//!
//! `prefix_stable` is honest: it is `true` iff the returned legacy `content`
//! itself is byte-stable across turns — i.e. `!degraded && !truncated &&
//! !include_sources && !want_sem && !want_stm && memory_section_present &&
//! prompt_chars > 0` (only system prompt/rules + deterministic preferences are
//! present; no query-ranked semantic and no volatile STM). `stable_prefix` is
//! separately always cache-stable whenever preferences are returned; for
//! Prefix Cache placement of `stable_prefix` there is no further condition.
//!
//! # STM summary semantics
//!
//! `## Recent Conversation Memory` renders **chunk summaries** (one entry per
//! conversation chunk: `summary` → `final_answer` → `text` → `content`), not
//! raw turns. Each summary is rendered once (deduplicated by cleaned text),
//! chronologically oldest → newest (`covers_from_turn`, then
//! `(recorded_at, created_at)`), and carries concise inline hints only when
//! present: `（发生于 YYYY-MM-DD HH:MM UTC）`, `[有效自 ...]`, `(关系: s r o)`.
//!
//! # `exclude_recent_turns`
//!
//! When set (`Some(n)`, `n > 0`) the STM lane runs even if `stm_last_k == 0`;
//! the outbound `ReadRequest`/`RetrieveQuery` carries `exclude_recent_turns = n`
//! and a `limit` of `max(stm_last_k, 50)` so non-overlapping summary chunks are
//! returned instead of only the newest few. Filtering is trusted to the backend
//! (both `local.rs` and `byrag.rs` apply/forward it) and is **not** re-applied
//! here because re-deriving `max_turn` from an already-filtered list would drop
//! additional chunks.
//!
//! # Bitemporal filters
//!
//! `as_of`, `valid_at` and `include_superseded` are validated up front
//! (`canonical::TimeFilters::from_context`; invalid timestamps → 422) and
//! forwarded to all three lanes. Retrieved items are defensively re-checked
//! with `canonical::item_passes_filters`.

use crate::canonical::{self, TimeFilters};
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

/// Fixed page size used when `exclude_recent_turns` is set so the backend
/// returns every non-overlapping summary chunk instead of the newest few.
const EXCLUDE_RECENT_TURNS_STM_LIMIT: i64 = 50;

pub const PREFERENCES_SECTION_HEADER: &str = "## User Preferences";
pub const SEMANTIC_SECTION_HEADER: &str = "## Relevant Semantic Facts";
/// STM section header kept stable for existing client parsers; the lines under
/// it are chunk summaries (see module docs).
pub const STM_SECTION_HEADER: &str = "## Recent Conversation Memory";

fn stm_limit(req: &ContextRequest) -> i64 {
    if exclude_turns(req).is_some() {
        req.stm_last_k.max(EXCLUDE_RECENT_TURNS_STM_LIMIT)
    } else {
        req.stm_last_k
    }
}

fn exclude_turns(req: &ContextRequest) -> Option<i64> {
    req.exclude_recent_turns.filter(|n| *n > 0)
}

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

fn value_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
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

/// Clean a candidate text field; blank / metadata-only strings become `None`.
fn clean_opt_text(v: Option<&Value>) -> Option<String> {
    let s = v.and_then(Value::as_str)?;
    let cleaned = clean_sdk_context_text(s);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Unwrap a `{status, data}` envelope. A preferences map that merely contains
/// a `"status"` preference key has no `data` key and is returned unchanged.
fn unwrap_data(value: &Value) -> &Value {
    if value.get("status").and_then(Value::as_str).is_some() {
        if let Some(data) = value.get("data") {
            return data;
        }
    }
    value
}

/// Item view: the canonical per-item `data` object when present, else the item.
fn item_view(item: &Value) -> &Value {
    item.get("data").filter(|d| d.is_object()).unwrap_or(item)
}

fn view_str<'a>(item: &'a Value, key: &str) -> Option<&'a str> {
    item_view(item)
        .get(key)
        .or_else(|| item.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn view_val<'a>(item: &'a Value, key: &str) -> Option<&'a Value> {
    item_view(item)
        .get(key)
        .filter(|v| !v.is_null())
        .or_else(|| item.get(key).filter(|v| !v.is_null()))
}

fn view_i64(item: &Value, key: &str) -> Option<i64> {
    match view_val(item, key)? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f.trunc() as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// Defensive lifecycle filter applied in addition to `canonical::item_passes_filters`.
///
/// `item_passes_filters` inspects `superseded_by` / `expires_at_s` only inside
/// `metadata` / `data`; bare canonical or legacy items may carry them at the
/// top level. We re-check those top-level keys with the same
/// `metadata_passes_filters` rules (`include_superseded` and TTL).
fn item_passes_context_filters(item: &Value, filters: &TimeFilters) -> bool {
    if !canonical::item_passes_filters(item, filters) {
        return false;
    }
    let mut top = serde_json::Map::new();
    for k in [
        "superseded_by",
        "superseded_at",
        "superseded_from",
        "expires_at_s",
    ] {
        if let Some(v) = item.get(k).filter(|v| !v.is_null()) {
            top.insert(k.to_string(), v.clone());
        }
    }
    if top.is_empty() {
        true
    } else {
        canonical::metadata_passes_filters(&top, filters)
    }
}

/// Normalize a timestamp value to the canonical `YYYY-MM-DDTHH:MM:SSZ` string.
fn iso_z(v: &Value) -> Option<String> {
    canonical::parse_timestamp_value(v).map(|(iso, _)| iso)
}

fn format_ts_minute(iso_z: &str) -> Option<String> {
    let dt = chrono::DateTime::parse_from_rfc3339(iso_z).ok()?;
    Some(dt.format("%Y-%m-%d %H:%M UTC").to_string())
}

fn format_ts_date(iso_z: &str) -> Option<String> {
    let dt = chrono::DateTime::parse_from_rfc3339(iso_z).ok()?;
    Some(dt.format("%Y-%m-%d").to_string())
}

fn hint_occurred(item: &Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(iso) = view_val(item, k).and_then(iso_z) {
            if let Some(display) = format_ts_minute(&iso) {
                return format!(" （发生于 {display}）");
            }
        }
    }
    String::new()
}

/// Occurred hint for STM chunks: `occurred_at` → `occurred_from` → `occurred_to`.
fn hint_occurred_stm(item: &Value) -> String {
    let direct = hint_occurred(item, &["occurred_at", "occurred_from"]);
    if !direct.is_empty() {
        return direct;
    }
    hint_occurred(item, &["occurred_to"])
}

fn hint_valid(item: &Value) -> String {
    let from = view_val(item, "valid_from").and_then(iso_z);
    let until = view_val(item, "valid_until").and_then(iso_z);
    match (from, until) {
        (Some(f), Some(u)) => match (format_ts_date(&f), format_ts_date(&u)) {
            (Some(fd), Some(ud)) => format!(" [有效自 {fd} 至 {ud}]"),
            _ => String::new(),
        },
        (Some(f), None) => format_ts_date(&f)
            .map(|fd| format!(" [有效自 {fd}]"))
            .unwrap_or_default(),
        (None, Some(u)) => format_ts_date(&u)
            .map(|ud| format!(" [有效至 {ud}]"))
            .unwrap_or_default(),
        (None, None) => String::new(),
    }
}

fn hint_relationship(item: &Value) -> String {
    let Some(rel) = view_val(item, "relationship").and_then(Value::as_object) else {
        return String::new();
    };
    let s = rel
        .get("subject")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let r = rel
        .get("relation")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let o = rel
        .get("object")
        .or_else(|| rel.get("obj"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if s.is_empty() || o.is_empty() {
        return String::new();
    }
    if r.is_empty() {
        format!(" (关系: {s} {o})")
    } else {
        format!(" (关系: {s} {r} {o})")
    }
}

/// Short inline suffixes for a rendered line: no suffixes at all when every
/// time/relationship field is null.
fn inline_hints(item: &Value, occurred_keys: &[&str]) -> String {
    let mut out = String::new();
    out.push_str(&hint_occurred(item, occurred_keys));
    out.push_str(&hint_valid(item));
    out.push_str(&hint_relationship(item));
    out
}

fn hit_context_text(hit: &Value) -> String {
    let view = item_view(hit);
    for cand in [view.get("text"), hit.get("text")] {
        if let Some(cleaned) = clean_opt_text(cand) {
            return cleaned;
        }
    }
    // Legacy shape: relationship triple `metadata.subject/relation/obj` (no `text`).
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
        .or_else(|| hit.get("content").filter(|v| py_truthy(v)));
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

fn preference_item_entry(item: &Value) -> Option<(String, Value)> {
    let view = item_view(item);
    let key = view
        .get("key")
        .or_else(|| view.get("name"))
        .or_else(|| item.get("key"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())?
        .to_string();
    let value = view
        .get("value")
        .or_else(|| view.get("content"))
        .or_else(|| item.get("value"))
        .cloned()
        .unwrap_or(Value::Null);
    Some((key, value))
}

/// True when a preferences object is a single canonical 11-key preference item
/// (`{key, value, type, recorded_at, ...}`) rather than a `{name: native}` map.
fn is_canonical_preference_item(map: &serde_json::Map<String, Value>) -> bool {
    map.get("key").and_then(Value::as_str).is_some()
        && (map.contains_key("type")
            || map.contains_key("recorded_at")
            || map.contains_key("valid_from")
            || map.len() >= 4)
}

/// Deterministic preferences block: `- {key}: {value}` sorted by `key`
/// ascending (the only user-level memory placed in `stable_prefix`).
///
/// Accepts the `/read` map shape `{name: native}` (no per-key timestamps),
/// a single canonical 11-key item, or an array of canonical items (later
/// entries win on duplicate keys). Values are never JSON-encoded unless they
/// are non-string (string values render as-is).
fn format_preferences_section(
    data: Option<&Value>,
    filters: &TimeFilters,
    choices: &mut Choices,
) -> String {
    let Some(raw) = data else {
        return String::new();
    };
    let data = unwrap_data(raw);
    if !py_truthy(data) {
        return String::new();
    }
    let entries: Vec<(String, Value)> = match data {
        Value::Array(arr) => {
            let mut by_key: BTreeMap<String, Value> = BTreeMap::new();
            for item in arr {
                if !item_passes_context_filters(item, filters) {
                    continue;
                }
                if let Some((k, v)) = preference_item_entry(item) {
                    by_key.insert(k, v);
                }
            }
            by_key.into_iter().collect()
        }
        Value::Object(map) if is_canonical_preference_item(map) => {
            if !item_passes_context_filters(data, filters) {
                Vec::new()
            } else {
                preference_item_entry(data).into_iter().collect()
            }
        }
        Value::Object(map) => {
            let mut entries: Vec<(String, Value)> = map
                .iter()
                .filter(|(k, _)| {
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
                })
                .filter(|(_, v)| !v.is_null())
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            entries.sort_by_key(|(k, _)| k.clone());
            entries
        }
        _ => Vec::new(),
    };
    let mut lines = vec![PREFERENCES_SECTION_HEADER.to_string()];
    for (k, v) in entries {
        if v.is_null() {
            continue;
        }
        let line = format!("- {k}: {}", value_display(&v));
        let item = data
            .as_array()
            .and_then(|arr| arr.iter().rev().find(|it| view_str(it, "key") == Some(&k)))
            .or_else(|| {
                view_str(data, "key")
                    .filter(|name| *name == k)
                    .map(|_| data)
            })
            .unwrap_or(&Value::Null);
        choices.record("preferences", item, &line, "included");
        if let Some(choice) = choices.rows.last_mut() {
            choice["key"] = json!(k);
        }
        lines.push(line);
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

fn stm_item_text(item: &Value) -> Option<String> {
    if !item.is_object() {
        return clean_opt_text(Some(item));
    }
    for cand in [
        item_view(item).get("summary"),
        item_view(item).get("final_answer"),
        item_view(item).get("text"),
        item_view(item).get("conversation_summary"),
        item.get("summary"),
        item.get("final_answer"),
        item.get("text"),
        item.get("conversation_summary"),
        item.get("content"),
        item.get("snippet"),
    ] {
        if let Some(cleaned) = clean_opt_text(cand) {
            return Some(cleaned);
        }
    }
    None
}

fn stm_sort_key(item: &Value) -> (bool, i64, String, String) {
    let from_turn = view_i64(item, "covers_from_turn");
    let recorded = view_str(item, "recorded_at").unwrap_or("").to_string();
    let created = view_str(item, "created_at").unwrap_or("").to_string();
    (
        from_turn.is_none(),
        from_turn.unwrap_or(0),
        recorded,
        created,
    )
}

/// Chronological (oldest → newest) STM chunk summaries, each rendered ONCE.
fn format_stm_section(
    data: Option<&Value>,
    filters: &TimeFilters,
    choices: &mut Choices,
) -> String {
    let Some(raw) = data else {
        return String::new();
    };
    let data = unwrap_data(raw);
    let items: Vec<Value> = match data {
        Value::Array(arr) => arr
            .iter()
            .filter(|it| item_passes_context_filters(it, filters))
            .cloned()
            .collect(),
        Value::Object(obj) => {
            if let Some(Value::Array(arr)) = obj.get("items").or_else(|| obj.get("results")) {
                arr.iter()
                    .filter(|it| item_passes_context_filters(it, filters))
                    .cloned()
                    .collect()
            } else if item_passes_context_filters(data, filters) {
                vec![data.clone()]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    };
    if items.is_empty() {
        return String::new();
    }
    let mut sorted = items;
    sorted.sort_by_key(stm_sort_key);
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut lines = vec![STM_SECTION_HEADER.to_string()];
    for item in &sorted {
        let Some(text) = stm_item_text(item) else {
            continue;
        };
        if let Some(reason) = choices.suppression(item, &text) {
            choices.record("stm", item, "", reason);
            continue;
        }
        if !seen.insert(text.clone()) {
            choices.record("stm", item, "", "duplicate");
            continue;
        }
        let mut hints = hint_occurred_stm(item);
        hints.push_str(&hint_valid(item));
        hints.push_str(&hint_relationship(item));
        let line = format!("- {text}{hints}");
        choices.record("stm", item, &line, "included");
        lines.push(line);
    }
    if lines.len() > 1 {
        lines.join("\n")
    } else {
        String::new()
    }
}

/// Semantic hits: `hit.data.text` (fallback `hit_context_text`) with concise
/// time/relationship suffixes and optional `(path:line)` sources.
fn format_hits_section(
    data: Option<&Value>,
    include_sources: bool,
    filters: &TimeFilters,
    choices: &mut Choices,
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
    let mut lines = vec![SEMANTIC_SECTION_HEADER.to_string()];
    let mut seen = std::collections::HashSet::new();
    for hit in hits.iter().take(20) {
        if !item_passes_context_filters(hit, filters) {
            choices.record("semantic", hit, "", "inactive");
            continue;
        }
        let text = hit_context_text(hit);
        if text.is_empty() {
            continue;
        }
        let hints = inline_hints(hit, &["occurred_at"]);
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
        // Merge equal assertions in the prompt, retaining each source's separate ID.
        if choices.whole && !seen.insert((text.clone(), hints.clone())) {
            choices.record("semantic", hit, "", "duplicate");
            continue;
        }
        let line = format!("- {text}{hints}{suffix}");
        choices.record("semantic", hit, &line, "included");
        lines.push(line);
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
}

/// Which of the 3 memory lanes are selected for this request.
/// Legacy `include_graph` / `include_wm` / `graph_top_k` / `task_id` are never
/// consulted: there is no `graph` or `wm` lane.
fn planned_counts(req: &ContextRequest) -> (bool, bool, bool) {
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
        && (req.stm_last_k > 0 || exclude_turns(req).is_some());
    let sem_top_k = req.semantic_top_k.unwrap_or(req.top_k);
    let sem = !req.query.trim().is_empty() && req.include_semantic && sem_top_k > 0;
    (pref, stm, sem)
}

/// Outbound batch-retrieve queries for the `byrag_http` single-round-trip path.
/// Lane names are exactly `preferences`, `stm`, `semantic`.
fn build_retrieve_queries(req: &ContextRequest) -> Vec<RetrieveQuery> {
    let (want_pref, want_stm, want_sem) = planned_counts(req);
    let mut queries = Vec::new();
    if want_pref {
        let mut q = RetrieveQuery::new("preferences", "read");
        q.tier = Some("preferences".into());
        q.user_id = req.user_id.clone();
        q.limit = Some(req.preference_limit);
        q.extra.insert("include_provenance".into(), json!(true));
        apply_query_time_filters(&mut q, req);
        queries.push(q);
    }
    if want_stm {
        let mut q = RetrieveQuery::new("stm", "read");
        q.tier = Some("stm".into());
        q.conversation_id = req.conversation_id.clone();
        q.user_id = req.user_id.clone();
        q.limit = Some(stm_limit(req));
        q.exclude_recent_turns = exclude_turns(req);
        apply_query_time_filters(&mut q, req);
        queries.push(q);
    }
    if want_sem {
        let mut q = RetrieveQuery::new("semantic", "search");
        q.tier = Some("semantic".into());
        q.tiers = Some(vec!["semantic".into()]);
        q.query = Some(req.query.trim().to_string());
        q.top_k = Some(req.semantic_top_k.unwrap_or(req.top_k));
        apply_query_time_filters(&mut q, req);
        queries.push(q);
    }
    queries
}

fn apply_query_time_filters(q: &mut RetrieveQuery, req: &ContextRequest) {
    q.as_of = req.as_of.clone();
    q.valid_at = req.valid_at.clone();
    q.include_superseded = Some(req.include_superseded);
}

fn fill_from_retrieve_results(results: Vec<RetrieveItemResult>) -> ContextSlots {
    let mut map: BTreeMap<String, Value> = BTreeMap::new();
    for item in results {
        // Per-query fail-open: ok=false or missing data leaves that section empty.
        // Only the 3 canonical lane names are accepted.
        if !item.ok || !matches!(item.name.as_str(), "preferences" | "stm" | "semantic") {
            continue;
        }
        if let Some(mut data) = item.data {
            if item.name == "semantic" && data.is_array() {
                data = json!({"hits": data});
            }
            map.insert(item.name, data);
        }
    }
    ContextSlots {
        prefs: map.remove("preferences"),
        stm: map.remove("stm"),
        sem: map.remove("semantic"),
    }
}

/// Build agent-ready context over the 3 memory lanes (`preferences`,
/// `semantic`, `stm`).
///
/// For `byrag_http` with `AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED=true` (default true),
/// issues ONE HTTP `/v1/memory/retrieve` round trip (at most ONE backend `retrieve()`
/// call, 0 fallback calls on success). On 404/501 or when disabled, falls back to
/// <=3 concurrent per-tier read/search calls. Never invokes an LLM, never fetches
/// `wm`/`graph`/`task_id` lanes.
///
/// `content` section order: system prompt → Memory Use Rules → `stable_prefix`
/// (preferences) → `dynamic_context` (semantic → STM). See the module docs for
/// the exact `stable_prefix` / `dynamic_context` / `prefix_stable` definitions.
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
    mut req: ContextRequest,
    raw_timeout_ms: u64,
) -> Result<ContextData, BackendError> {
    require_scope(&req.tenant_id, &req.workspace_id)?;
    // Invalid `as_of`/`valid_at` is an explicit bad query parameter: 422, never
    // silently degraded, even when `fail_open` is true.
    let filters = TimeFilters::from_context(&req)?;
    // Runtime context selects actionable facts. Search/read remain explicit archive tools.
    if filters.valid_at.is_none()
        && !filters.include_superseded
        && req.extra.get("time_policy").and_then(Value::as_str) != Some("archive")
    {
        req.valid_at = Some(json!(filters
            .as_of
            .map(|(iso, _)| iso)
            .unwrap_or_else(canonical::now_z)));
    }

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
                    "batch retrieve unavailable; using <=3 concurrent per-tier calls"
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
    let (want_pref, want_stm, want_sem) = planned_counts(&req);
    let stm_read_limit = stm_limit(&req);
    let stm_exclude = exclude_turns(&req);
    let sem_top_k = req.semantic_top_k.unwrap_or(req.top_k);

    let pref_fut = async {
        if !want_pref {
            return None;
        }
        Some(
            backend
                .read(fill_scope(
                    ReadRequest {
                        tier: "preferences".into(),
                        user_id: req.user_id.clone(),
                        limit: Some(req.preference_limit),
                        extra: [("include_provenance".into(), json!(true))]
                            .into_iter()
                            .collect(),
                        as_of: req.as_of.clone(),
                        valid_at: req.valid_at.clone(),
                        include_superseded: req.include_superseded,
                        ..Default::default()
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
                        tier: "stm".into(),
                        conversation_id: req.conversation_id.clone(),
                        user_id: req.user_id.clone(),
                        limit: Some(stm_read_limit),
                        exclude_recent_turns: stm_exclude,
                        as_of: req.as_of.clone(),
                        valid_at: req.valid_at.clone(),
                        include_superseded: req.include_superseded,
                        ..Default::default()
                    },
                    &req.tenant_id,
                    &req.workspace_id,
                    &req.actor_user_id,
                    &req.actor_role,
                ))
                .await,
        )
    };
    let sem_fut = async {
        if !want_sem {
            return None;
        }
        Some(
            backend
                .search(fill_scope(
                    SearchRequest {
                        query: req.query.trim().to_string(),
                        top_k: sem_top_k,
                        tiers: Some(vec!["semantic".into()]),
                        as_of: req.as_of.clone(),
                        valid_at: req.valid_at.clone(),
                        include_superseded: req.include_superseded,
                        ..Default::default()
                    },
                    &req.tenant_id,
                    &req.workspace_id,
                    &req.actor_user_id,
                    &req.actor_role,
                ))
                .await,
        )
    };

    // `join!` polls all three lanes concurrently without spawning extra tasks.
    let (pref, stm, sem) = join!(pref_fut, stm_fut, sem_fut);
    let calls = [want_pref, want_stm, want_sem]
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
    };
    Ok(assemble_context(&req, &slots, calls, degraded))
}

fn slots_have_degraded_flags(slots: &ContextSlots) -> bool {
    [&slots.prefs, &slots.stm, &slots.sem]
        .into_iter()
        .flatten()
        .any(|v| v.get("degraded").and_then(Value::as_bool).unwrap_or(false))
}

#[derive(Default)]
struct Choices {
    rows: Vec<Value>,
    blocked: Vec<String>,
    archive: bool,
    whole: bool,
}

impl Choices {
    fn record(&mut self, tier: &str, item: &Value, line: &str, reason: &str) {
        let field = |name: &str| view_val(item, name).or_else(|| item["metadata"].get(name));
        let id = field("entry_id").or_else(|| field("id"));
        self.rows.push(json!({
            "tier":tier, "scope":if tier=="semantic" {"workspace"} else {"personal"},
            "entry_id":id, "revision_id":field("revision_id"), "reason":reason, "line":line,
            "recorded_at":field("recorded_at"), "valid_from":field("valid_from"),
            "valid_until":field("valid_until"),"source":field("source"),
            "source_event_id":field("source_event_id"),"supersedes":field("supersedes"),
        }));
    }

    fn suppression(&self, item: &Value, text: &str) -> Option<&'static str> {
        if self.archive {
            return None;
        }
        let id = view_str(item, "entry_id").or_else(|| item["metadata"]["id"].as_str());
        if id.is_some_and(|id| self.blocked.iter().any(|b| b == id)) {
            return Some("review_summary");
        }
        // Retain historical summaries for audit. A superseded origin is no longer current evidence.
        let origins = item["metadata"]["derived_from"]
            .as_array()
            .or_else(|| item["derived_from"].as_array());
        for fact in self
            .rows
            .iter()
            .filter(|r| r["tier"] == "semantic" && r["reason"] == "included")
        {
            let Some(replaced) = fact["supersedes"].as_array().filter(|v| !v.is_empty()) else {
                continue;
            };
            if origins.is_some_and(|ids| ids.iter().any(|v| replaced.contains(v))) {
                return Some("superseded_origin");
            }
            if let Some(line) = fact["line"].as_str() {
                if conflicting_measure(line, text) {
                    return Some("review_summary");
                }
            }
        }
        None
    }
}

// A legacy summary without lineage can be held for review, never erased by a heuristic.
// Require a common named subject and incompatible quantities in the same unit.
pub fn conflicting_measure(fact: &str, summary: &str) -> bool {
    static LABEL: Lazy<Regex> = Lazy::new(|| Regex::new(r"[A-Za-z][A-Za-z0-9_-]{3,}").unwrap());
    static MEASURE: Lazy<Regex> = Lazy::new(|| {
        Regex::new(r"(\d+(?:\.\d+)?)\s*(小时|分钟|秒|天|个月|元|%|ms\b|minutes?\b|hours?\b)")
            .unwrap()
    });
    if !LABEL.find_iter(fact).any(|m| {
        m.as_str().chars().any(|c| c.is_ascii_uppercase())
            && LABEL.find_iter(summary).any(|x| x.as_str() == m.as_str())
    }) {
        return false;
    }
    MEASURE.captures_iter(fact).any(|a| {
        MEASURE
            .captures_iter(summary)
            .any(|b| a[2] == b[2] && a[1] != b[1])
    })
}

fn assemble_context(
    req: &ContextRequest,
    slots: &ContextSlots,
    backend_calls: usize,
    degraded: bool,
) -> ContextData {
    // `TimeFilters::default()` is only reachable when `from_context` failed in
    // `build_context_for_with_timeout_ms` (invalid timestamps are rejected
    // before any assembly), so no filter is applied to the degraded shell.
    let filters = TimeFilters::from_context(req).unwrap_or_default();
    let (want_pref, want_stm, want_sem) = planned_counts(req);

    let mut choices = Choices {
        whole: req.extra.get("packing").and_then(Value::as_str) == Some("whole"),
        archive: req.include_superseded
            || req.extra.get("time_policy").and_then(Value::as_str) == Some("archive"),
        blocked: req
            .extra
            .get("_review_summaries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect(),
        ..Default::default()
    };
    // 1. Cache-stable prefix: preferences only (sorted by key).
    let stable_prefix = if want_pref {
        format_preferences_section(slots.prefs.as_ref(), &filters, &mut choices)
    } else {
        String::new()
    };
    // 2. Per-turn dynamic block: semantic (first) then STM (second).
    let sem_sec = if want_sem {
        format_hits_section(
            slots.sem.as_ref(),
            req.include_sources,
            &filters,
            &mut choices,
        )
    } else {
        String::new()
    };
    let stm_sec = if want_stm {
        format_stm_section(slots.stm.as_ref(), &filters, &mut choices)
    } else {
        String::new()
    };
    let dynamic_parts: Vec<&str> = [sem_sec.as_str(), stm_sec.as_str()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    let dynamic_context = dynamic_parts.join("\n\n");

    // 3. Legacy combined content:
    //    system_prompt -> rules -> stable_prefix -> dynamic_context.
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
    let preamble = sections.join("\n\n");
    if !stable_prefix.is_empty() {
        sections.push(stable_prefix.clone());
    }
    if !dynamic_context.is_empty() {
        sections.push(dynamic_context.clone());
    }
    let full_content = sections
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect::<Vec<_>>()
        .join("\n\n");
    let truncated = req.max_chars > 0 && full_content.chars().count() > req.max_chars;
    // Legacy SDK callers can opt into the original Python character slice. The API
    // requests whole items so a cut cannot reverse the meaning of a condition.
    let whole = choices.whole;
    let mut cursor = preamble.len();
    let mut last_complete = cursor;
    let cut = if truncated {
        full_content
            .char_indices()
            .nth(req.max_chars)
            .map_or(full_content.len(), |x| x.0)
    } else {
        full_content.len()
    };
    let mut included = 0;
    for row in &mut choices.rows {
        if row["reason"] != "included" {
            row.as_object_mut().unwrap().remove("line");
            continue;
        }
        let line = row["line"].as_str().unwrap_or_default();
        if let Some(at) = full_content[cursor..].find(line) {
            cursor += at + line.len();
            if cursor <= cut {
                last_complete = cursor;
                included += 1;
                continue;
            }
        }
        row["reason"] = json!("budget");
        row.as_object_mut().unwrap().remove("line");
    }
    let content = if whole && truncated {
        if last_complete > cut {
            String::new()
        } else {
            full_content[..last_complete].to_owned()
        }
    } else {
        truncate_chars(&full_content, req.max_chars)
    };
    let prompt_chars = content.chars().count();

    let memory_section_present = !stable_prefix.is_empty() || !dynamic_context.is_empty();
    // Honest `prefix_stable`: the legacy combined `content` is byte-stable
    // across turns only when no query-ranked semantic and no volatile STM lane
    // is included, retrieval is not degraded, nothing was truncated/changed by
    // sources, and at least one memory section is present.
    let prefix_stable = !degraded
        && !truncated
        && !req.include_sources
        && !want_sem
        && !want_stm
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
    } else if !memory_section_present || content.is_empty() || included == 0 {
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
        selections: choices.rows,
        truncated,
        stable_prefix,
        dynamic_context,
    }
}

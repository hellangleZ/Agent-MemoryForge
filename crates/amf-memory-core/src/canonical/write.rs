//! Tolerant field-level write normalization + strict diagnostics (`validate_data_for_tier`).
//!
//! Exact port of BY_RAG `byrag-types/src/canonical.rs` + `byrag-memory/src/write.rs` (`e4ee8c3`)
//! so `local.rs` (`profile=simple`) and `byrag-mem` (`profile=byrag` upstream) produce
//! byte-identical canonical fields and `metadata.format_repaired`/`format_notes` on identical inputs.
//!
//! Hard 422 rules (ONLY these):
//!   - removed tier `wm` / `graph` (or `target: "wm"` / `"graph"`), or unknown tier
//!   - `ttl_s` provided and non-positive / non-integer (`"ttl_s must be a positive integer"`)
//!   - totally missing/blank memory text after every fallback, or `stm` missing/invalid `conversation_id`,
//!     or `preferences` missing `key` after every fallback
//!   - private tier owner missing or cross-user spoof on non-privileged caller (403 / 422 per owner rule)

use super::*;
use amf_contract::WriteRequest;

const MAX_FORMAT_NOTES: usize = 5;

#[derive(Debug, Clone)]
pub struct NormalizedWrite {
    pub tier: String,
    pub scope: String,
    pub content: String,
    pub data: Map<String, Value>,
    pub metadata: Map<String, Value>,
    pub supersedes: Vec<String>,
    pub auto_supersede: bool,
    pub owner: String,
    pub key: Option<String>,
    pub conversation_id: Option<String>,
    pub expires_epoch_s: Option<i64>,
    pub ttl_s: Option<i64>,
}

pub fn push_note_once(notes: &mut Vec<String>, note: String) {
    if notes.len() < MAX_FORMAT_NOTES && !notes.contains(&note) {
        notes.push(note);
    }
}

fn non_blank_str(v: Option<&Value>) -> Option<&str> {
    v.and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn is_valid_time(v: &Value) -> bool {
    if v.is_null() {
        return true;
    }
    if let Value::String(s) = v {
        if s.trim().is_empty() {
            return true;
        }
    }
    parse_timestamp_value(v).is_some()
}

fn iso_z_opt_to_val(v: &Option<String>) -> Value {
    v.as_ref()
        .map(|s| Value::String(s.clone()))
        .unwrap_or(Value::Null)
}

fn parse_ttl_s(
    metadata: &Map<String, Value>,
    top_ttl: Option<i64>,
) -> Result<Option<i64>, BackendError> {
    let raw = match top_ttl {
        Some(t) => Some(json!(t)),
        None => metadata.get("ttl_s").filter(|v| !v.is_null()).cloned(),
    };
    let Some(raw) = raw else { return Ok(None) };
    let parsed = match &raw {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match parsed {
        Some(sec) if sec > 0 => Ok(Some(sec)),
        _ => Err(BackendError::unprocessable(
            "ttl_s must be a positive integer",
        )),
    }
}

/// Exact BY_RAG `fold_write_metadata`: metadata keys win over folded top-level keys, and folded
/// `metadata` wins over folded `data` keys (all `or_insert`).
pub fn fold_write_metadata(req: &WriteRequest) -> Map<String, Value> {
    let mut metadata = req.metadata.clone();
    let mut ins = |k: &str, v: Value| {
        metadata.entry(k.to_string()).or_insert(v);
    };
    if let Some(k) = &req.key {
        ins("key", Value::String(k.clone()));
    }
    if let Some(v) = &req.value {
        ins("value", v.clone());
    }
    if let Some(t) = &req.task_id {
        ins("task_id", Value::String(t.clone()));
    }
    if let Some(t) = req.ttl_s {
        ins("ttl_s", json!(t));
    }
    if let Some(s) = &req.supersedes {
        ins("supersedes", json!(s));
    }
    if let Some(obj) = req.data.as_ref().and_then(Value::as_object) {
        for (k, v) in obj {
            ins(k, v.clone());
        }
    }
    for (k, v) in [
        ("occurred_at", &req.occurred_at),
        ("occurred_from", &req.occurred_from),
        ("occurred_to", &req.occurred_to),
        ("valid_from", &req.valid_from),
        ("valid_until", &req.valid_until),
        ("expires_at", &req.expires_at),
    ] {
        if let Some(val) = v {
            ins(k, val.clone());
        }
    }
    metadata
}

fn time_input(
    data_obj: Option<&Map<String, Value>>,
    metadata: &Map<String, Value>,
    top: Option<&Value>,
    field: &str,
) -> Option<String> {
    let raw = data_obj
        .and_then(|obj| obj.get(field))
        .filter(|v| !v.is_null())
        .or_else(|| top.filter(|v| !v.is_null()))
        .or_else(|| metadata.get(field).filter(|v| !v.is_null()))
        .or_else(|| {
            metadata
                .get("stm_summary")
                .and_then(Value::as_object)
                .and_then(|obj| obj.get(field))
                .filter(|v| !v.is_null())
        });
    raw.and_then(parse_timestamp_value).map(|(s, _)| s)
}

fn insert_time_opt(metadata: &mut Map<String, Value>, field: &str, value: Option<String>) {
    metadata.insert(field.to_string(), iso_z_opt_to_val(&value));
}

fn resolve_expiry(
    metadata: &mut Map<String, Value>,
    ttl_s: Option<i64>,
    explicit_expires_at: Option<&String>,
) {
    if let Some(iso) = explicit_expires_at {
        metadata.insert("expires_at".to_string(), Value::String(iso.clone()));
        if let Some((_, ep)) = parse_timestamp_value(&Value::String(iso.clone())) {
            metadata.insert("expires_at_s".to_string(), json!(ep as f64));
        }
        metadata.remove("ttl_s");
    } else if let Some(ttl) = ttl_s {
        metadata.insert("ttl_s".to_string(), json!(ttl));
        metadata.remove("expires_at_s");
        metadata.insert("expires_at".to_string(), Value::Null);
    } else {
        metadata.remove("ttl_s");
        metadata.remove("expires_at_s");
        metadata.insert("expires_at".to_string(), Value::Null);
    }
}

fn compute_expiry_values(
    metadata: &Map<String, Value>,
    ttl_s: Option<i64>,
    now_epoch: i64,
) -> (Value, Option<i64>) {
    if let Some((iso, ep)) = metadata.get("expires_at").and_then(parse_timestamp_value) {
        return (Value::String(iso), Some(ep));
    }
    if let Some(ttl) = ttl_s {
        let ep = now_epoch + ttl;
        return (Value::String(epoch_to_z(ep)), Some(ep));
    }
    (Value::Null, None)
}

fn salvage_key_points(v: Option<&Value>) -> Vec<Value> {
    v.and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .take(30)
                .map(|s| Value::String(s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn salvage_supersedes_lenient(raw: Option<&Value>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    match raw {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(id) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    if !out.iter().any(|seen| seen == id) {
                        out.push(id.to_string());
                    }
                }
            }
        }
        Some(Value::String(text)) if !text.trim().is_empty() => {
            out.push(text.trim().to_string());
        }
        _ => {}
    }
    out
}

/// Exact port of BY_RAG `salvage_turn_range` (`data.covers_*` > `metadata.covers_*` > `stm_summary.covers_*`,
/// `round_id` + `chunk_rounds`/`covered_turns`).
pub fn salvage_turn_range(
    data_obj: Option<&Map<String, Value>>,
    metadata: &Map<String, Value>,
) -> (Option<i64>, Option<i64>, Option<String>) {
    let nested = metadata.get("stm_summary").and_then(Value::as_object);
    let read_u64 = |key: &str| -> Option<u64> {
        data_obj
            .and_then(|obj| obj.get(key))
            .and_then(Value::as_u64)
            .or_else(|| metadata.get(key).and_then(Value::as_u64))
            .or_else(|| nested.and_then(|obj| obj.get(key)).and_then(Value::as_u64))
    };
    let explicit_from = read_u64("covers_from_turn");
    let explicit_to = read_u64("covers_to_turn");
    let round_val = data_obj
        .and_then(|obj| obj.get("round_id"))
        .or_else(|| metadata.get("round_id"))
        .or_else(|| nested.and_then(|obj| obj.get("round_id")));
    let round_num = round_val.and_then(|v| {
        v.as_u64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
    });
    let (from, to) = if explicit_from.is_some() || explicit_to.is_some() {
        match (explicit_from, explicit_to.or(explicit_from)) {
            (Some(f), Some(t)) if f >= 1 && t >= f => (Some(f as i64), Some(t as i64)),
            _ => (None, None),
        }
    } else if let Some(r) = round_num.filter(|r| *r >= 1) {
        let chunk = read_u64("chunk_rounds").or_else(|| read_u64("covered_turns"));
        let start = chunk
            .filter(|c| *c >= 1)
            .map_or(r, |c| r.saturating_sub(c - 1).max(1));
        (Some(start as i64), Some(r as i64))
    } else {
        (None, None)
    };
    let round_str = match round_val {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    };
    (from, to, round_str)
}

pub fn validate_opaque_id(value: &str, field: &str) -> Result<String, BackendError> {
    let trimmed = value.trim();
    let invalid = || BackendError::unprocessable(format!("Invalid {field}"));
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.starts_with('.') {
        return Err(invalid());
    }
    if trimmed
        .chars()
        .any(|ch| ch == '/' || ch == '\\' || ch.is_control())
    {
        return Err(invalid());
    }
    Ok(trimmed.to_string())
}

fn validate_strict_relationship_all(rel: &Value) -> Vec<String> {
    if rel.is_null() {
        return Vec::new();
    }
    let mut issues = Vec::new();
    let Some(obj) = rel.as_object() else {
        return vec!["relationship not an object or null".to_string()];
    };
    if non_blank_str(obj.get("subject")).is_none() {
        issues.push("relationship.subject missing or empty".to_string());
    } else if non_blank_str(obj.get("subject")).is_some_and(|s| s.chars().count() > 256) {
        issues.push("relationship.subject exceeds 256 characters".to_string());
    }
    if non_blank_str(obj.get("object")).is_none() {
        issues.push("relationship.object missing or empty".to_string());
    } else if non_blank_str(obj.get("object")).is_some_and(|s| s.chars().count() > 256) {
        issues.push("relationship.object exceeds 256 characters".to_string());
    }
    match obj.get("relation") {
        None | Some(Value::Null) => {
            issues.push("relationship.relation missing; defaulted to related_to".to_string());
        }
        Some(Value::String(raw)) => {
            if raw.trim().is_empty() {
                issues.push("relationship.relation missing; defaulted to related_to".to_string());
            } else if canonicalize_relation(raw).ok().as_deref() != Some(raw.trim()) {
                issues.push("relationship.relation not canonical snake_case".to_string());
            }
        }
        Some(_) => issues.push("relationship.relation not a string".to_string()),
    }
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "subject" | "relation" | "object"))
    {
        issues.push(
            "relationship contains non-canonical keys (only subject, relation, object allowed)"
                .to_string(),
        );
    }
    issues
}

/// Strict `data` schema inspection (exact port of BY_RAG `validate_data_for_tier`).
pub fn validate_data_for_tier(tier: &str, data: &Value) -> Vec<String> {
    let t = tier.trim().to_ascii_lowercase();
    if data.is_null() {
        return Vec::new();
    }
    if !is_canonical_tier(&t) {
        return vec![format!("Unsupported tier '{t}'")];
    }
    let mut issues = Vec::new();
    let Some(obj) = data.as_object() else {
        issues.push(format!("{t} data is not a JSON object"));
        return issues;
    };

    let check_time = |field: &str, issues: &mut Vec<String>| {
        if let Some(v) = obj.get(field) {
            if !is_valid_time(v) {
                issues.push(format!("{field} not valid ISO 8601 or unix epoch"));
            }
        }
    };
    let check_window = |fk: &str, tk: &str, issues: &mut Vec<String>| {
        if let (Some(f_iso), Some(t_iso)) = (
            obj.get(fk).and_then(parse_timestamp_value).map(|x| x.0),
            obj.get(tk).and_then(parse_timestamp_value).map(|x| x.0),
        ) {
            if f_iso >= t_iso {
                issues.push(format!("{fk} >= {tk}"));
            }
        }
    };

    match t.as_str() {
        "preferences" => {
            if non_blank_str(obj.get("key")).is_none() {
                issues.push("preferences.key missing or not a non-empty string".to_string());
            }
            if !obj.contains_key("value") {
                issues.push("preferences.value missing".to_string());
            } else if let Some(declared) = obj.get("type").and_then(Value::as_str) {
                let actual = value_type_name(&obj["value"]);
                if declared.trim() != actual {
                    issues.push(format!(
                        "preferences.type '{declared}' != actual '{actual}'"
                    ));
                }
            }
            check_time("valid_from", &mut issues);
            check_time("valid_until", &mut issues);
            check_time("expires_at", &mut issues);
            check_window("valid_from", "valid_until", &mut issues);
        }
        "semantic" => {
            if non_blank_str(obj.get("text")).is_none() {
                issues.push("semantic.text missing or not a non-blank string".to_string());
            }
            if let Some(cat) = obj.get("category") {
                if !cat.is_null() {
                    let ok = cat.as_str().is_some_and(|s| {
                        matches!(s, "fact" | "decision" | "constraint" | "contract")
                    });
                    if !ok {
                        issues.push(format!(
                            "category {cat} not in enum [fact, decision, constraint, contract]"
                        ));
                    }
                }
            }
            if let Some(tags) = obj.get("tags") {
                if !tags.is_null() {
                    let ok = tags.as_array().is_some_and(|arr| {
                        arr.len() <= 20
                            && arr.iter().all(|t| {
                                t.as_str().is_some_and(|s| {
                                    !s.trim().is_empty() && s.trim().chars().count() <= 64
                                })
                            })
                    });
                    if !ok {
                        issues.push(
                            "tags not an array of <=20 non-empty strings (<=64 chars)".to_string(),
                        );
                    }
                }
            }
            if let Some(imp) = obj.get("importance") {
                if !imp.is_null() {
                    let ok = imp
                        .as_f64()
                        .is_some_and(|n| n.is_finite() && (0.0..=1.0).contains(&n));
                    if !ok {
                        issues.push(format!("importance {imp} outside 0.0..=1.0"));
                    }
                }
            }
            check_time("occurred_at", &mut issues);
            check_time("valid_from", &mut issues);
            check_time("valid_until", &mut issues);
            check_time("expires_at", &mut issues);
            check_window("valid_from", "valid_until", &mut issues);
            if let Some(rel) = obj.get("relationship") {
                issues.extend(validate_strict_relationship_all(rel));
            }
            if let Some(src) = obj.get("source") {
                if !src.is_null() && non_blank_str(Some(src)).is_none() {
                    issues.push("source is not a non-empty string".to_string());
                }
            }
        }
        _ => {
            let has_summary = non_blank_str(obj.get("summary")).is_some()
                || non_blank_str(obj.get("text")).is_some();
            if !has_summary {
                issues.push("stm.summary missing or blank".to_string());
            }
            let from_u = obj
                .get("covers_from_turn")
                .filter(|v| !v.is_null())
                .and_then(Value::as_u64);
            let to_u = obj
                .get("covers_to_turn")
                .filter(|v| !v.is_null())
                .and_then(Value::as_u64);
            if let Some(f) = obj.get("covers_from_turn").filter(|v| !v.is_null()) {
                if from_u.filter(|n| *n >= 1).is_none() {
                    issues.push(format!(
                        "covers_from_turn {f} invalid (expected integer >= 1)"
                    ));
                }
            }
            if let Some(to) = obj.get("covers_to_turn").filter(|v| !v.is_null()) {
                if to_u.filter(|n| *n >= 1).is_none() {
                    issues.push(format!(
                        "covers_to_turn {to} invalid (expected integer >= 1)"
                    ));
                }
            }
            if let (Some(f), Some(to)) = (from_u, to_u) {
                if to < f {
                    issues.push("covers_to_turn < covers_from_turn".to_string());
                }
            }
            check_time("occurred_at", &mut issues);
            check_time("occurred_from", &mut issues);
            check_time("occurred_to", &mut issues);
            check_time("expires_at", &mut issues);
            if let (Some(f), Some(to)) = (
                obj.get("occurred_from")
                    .and_then(parse_timestamp_value)
                    .map(|x| x.0),
                obj.get("occurred_to")
                    .and_then(parse_timestamp_value)
                    .map(|x| x.0),
            ) {
                if f > to {
                    issues.push("occurred_from > occurred_to".to_string());
                }
            }
            if let Some(kp) = obj.get("key_points") {
                if !kp.is_null() {
                    let ok = kp
                        .as_array()
                        .is_some_and(|arr| arr.len() <= 30 && arr.iter().all(Value::is_string));
                    if !ok {
                        issues.push("key_points not an array of <=30 strings".to_string());
                    }
                }
            }
            if let Some(rel) = obj.get("relationship") {
                issues.extend(validate_strict_relationship_all(rel));
            }
        }
    }
    issues.truncate(MAX_FORMAT_NOTES);
    issues
}

fn validate_non_data_fields(
    metadata: &Map<String, Value>,
    time_fields: &[&str],
    content: &str,
    check_semantic_extras: bool,
) -> Vec<String> {
    let mut issues = Vec::new();
    for field in time_fields {
        if let Some(v) = metadata.get(*field) {
            if !is_valid_time(v) {
                issues.push(format!("{field} not valid ISO 8601 or unix epoch"));
            }
        }
    }
    if check_semantic_extras {
        let synthetic = json!({
            "text": if content.trim().is_empty() { "fallback" } else { content.trim() },
            "category": metadata.get("category").cloned().unwrap_or(Value::Null),
            "tags": metadata.get("tags").cloned().unwrap_or(Value::Null),
            "importance": metadata.get("importance").cloned().unwrap_or(Value::Null),
            "relationship": metadata.get("relationship").cloned().unwrap_or(Value::Null),
        });
        issues.extend(validate_data_for_tier("semantic", &synthetic));
    } else if let Some(rel) = metadata.get("relationship") {
        issues.extend(validate_strict_relationship_all(rel));
    }
    issues.truncate(MAX_FORMAT_NOTES);
    issues
}

/// Exact port of BY_RAG `validate_write_input` (legacy fallback when `data` omitted).
pub fn validate_write_input(
    tier: &str,
    data: Option<&Value>,
    metadata: &Map<String, Value>,
    content: &str,
) -> Vec<String> {
    let mut issues = Vec::new();
    match tier {
        "preferences" => {
            if let Some(d) = data.filter(|d| !d.is_null()) {
                issues.extend(validate_data_for_tier("preferences", d));
            } else {
                for field in ["valid_from", "valid_until", "expires_at"] {
                    if let Some(v) = metadata.get(field) {
                        if !is_valid_time(v) {
                            issues.push(format!("{field} not valid ISO 8601 or unix epoch"));
                        }
                    }
                }
            }
        }
        "semantic" => {
            if let Some(d) = data.filter(|d| !d.is_null()) {
                issues.extend(validate_data_for_tier("semantic", d));
            } else {
                issues.extend(validate_non_data_fields(
                    metadata,
                    &["occurred_at", "valid_from", "valid_until", "expires_at"],
                    content,
                    true,
                ));
            }
        }
        _ => {
            if let Some(d) = data.filter(|d| !d.is_null()) {
                issues.extend(validate_data_for_tier("stm", d));
            } else {
                issues.extend(validate_non_data_fields(
                    metadata,
                    &["occurred_at", "occurred_from", "occurred_to", "expires_at"],
                    content,
                    false,
                ));
            }
        }
    }
    issues.truncate(MAX_FORMAT_NOTES);
    issues
}

fn stamp_format_audit(metadata: &mut Map<String, Value>, notes: &[String]) {
    metadata.insert(
        "format_repaired".to_string(),
        Value::Bool(!notes.is_empty()),
    );
    if !notes.is_empty() {
        let capped: Vec<Value> = notes
            .iter()
            .take(MAX_FORMAT_NOTES)
            .map(|s| Value::String(s.clone()))
            .collect();
        metadata.insert("format_notes".to_string(), Value::Array(capped));
    } else {
        metadata.remove("format_notes");
    }
}

fn semantic_audit_notes(
    req: &WriteRequest,
    folded: &Map<String, Value>,
    text: &str,
) -> Vec<String> {
    let mut issues = match &req.data {
        Some(d) if !d.is_null() => validate_data_for_tier("semantic", d),
        _ => {
            let mut m = folded.clone();
            m.insert("text".into(), Value::String(text.to_string()));
            validate_data_for_tier("semantic", &Value::Object(m))
        }
    };
    if let Some(Value::String(s)) = &req.data {
        if s.trim().is_empty() && !text.is_empty() {
            push_note_once(
                &mut issues,
                "data string was blank; fell back to content".to_string(),
            );
        }
    }
    for (field, raw) in [
        ("occurred_at", &req.occurred_at),
        ("valid_from", &req.valid_from),
        ("valid_until", &req.valid_until),
        ("expires_at", &req.expires_at),
    ] {
        if let Some(v) = raw {
            if !v.is_null()
                && !(v.as_str().is_some_and(|s| s.trim().is_empty()))
                && parse_timestamp_value(v).is_none()
            {
                push_note_once(
                    &mut issues,
                    format!("{field} not valid ISO 8601 or unix epoch"),
                );
            }
        }
    }
    issues.truncate(MAX_FORMAT_NOTES);
    issues
}

fn stm_audit_notes(req: &WriteRequest, folded: &Map<String, Value>, summary: &str) -> Vec<String> {
    let mut issues = match &req.data {
        Some(d) if !d.is_null() => validate_data_for_tier("stm", d),
        _ => {
            let mut m = folded.clone();
            m.insert("summary".into(), Value::String(summary.to_string()));
            validate_data_for_tier("stm", &Value::Object(m))
        }
    };
    for (field, raw) in [
        ("occurred_at", &req.occurred_at),
        ("occurred_from", &req.occurred_from),
        ("occurred_to", &req.occurred_to),
        ("expires_at", &req.expires_at),
    ] {
        if let Some(v) = raw {
            if !v.is_null()
                && !(v.as_str().is_some_and(|s| s.trim().is_empty()))
                && parse_timestamp_value(v).is_none()
            {
                push_note_once(
                    &mut issues,
                    format!("{field} not valid ISO 8601 or unix epoch"),
                );
            }
        }
    }
    issues.truncate(MAX_FORMAT_NOTES);
    issues
}

fn legacy_rel_fallback(
    req: &WriteRequest,
    metadata: &Map<String, Value>,
    data_obj: Option<&Map<String, Value>>,
) -> Value {
    let s = data_obj
        .and_then(|o| o.get("subject"))
        .and_then(Value::as_str)
        .or(req.subject.as_deref())
        .or_else(|| metadata.get("subject").and_then(Value::as_str))
        .map(str::trim)
        .unwrap_or("");
    let r = data_obj
        .and_then(|o| o.get("relation"))
        .and_then(Value::as_str)
        .or(req.relation.as_deref())
        .or_else(|| metadata.get("relation").and_then(Value::as_str))
        .map(str::trim)
        .unwrap_or("");
    let o = data_obj
        .and_then(|o| o.get("object").or_else(|| o.get("obj")))
        .and_then(Value::as_str)
        .or(req.obj.as_deref())
        .or_else(|| {
            metadata
                .get("object")
                .or_else(|| metadata.get("obj"))
                .and_then(Value::as_str)
        })
        .map(str::trim)
        .unwrap_or("");
    if !s.is_empty() && !o.is_empty() {
        json!({"subject": s, "relation": if r.is_empty() { "related_to" } else { r }, "object": o})
    } else {
        Value::Null
    }
}

fn value_display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Canonical write normalization (pure, sync) — exact parity with BY_RAG `prepare_write`.
pub fn normalize_write(req: &WriteRequest) -> Result<NormalizedWrite, BackendError> {
    let tier = assert_supported_tier(&req.tier)?;
    assert_target_matches(&tier, &req.target)?;

    let mut metadata = fold_write_metadata(req);
    // Parse ttl from folded metadata (top-level folded via or_insert above, data.ttl_s only if metadata absent).
    let ttl_s = parse_ttl_s(&req.metadata, req.ttl_s)?;

    let scope = req.scope.trim().to_string();
    let scope = if scope.is_empty() {
        "project".to_string()
    } else {
        // Scope is open string label (BY_RAG supports open scope labels); default mapping above when blank.
        scope
    };

    let data_obj = req.data.as_ref().and_then(Value::as_object);
    let now_epoch = now_epoch_s();
    let now_iso = now_z();

    match tier.as_str() {
        "preferences" => {
            let data_pair = req
                .data
                .as_ref()
                .and_then(Value::as_str)
                .and_then(|s| s.split_once(':'))
                .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()));
            let raw_key = data_obj
                .and_then(|o| o.get("key"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| {
                    metadata
                        .get("key")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                })
                .or_else(|| req.key.clone())
                .or_else(|| data_pair.as_ref().map(|(k, _)| k.clone()))
                .unwrap_or_default();
            let key = normalize_pref_key(&raw_key);
            if key.is_empty() {
                return Err(BackendError::unprocessable(
                    "preferences write requires key",
                ));
            }
            let requested_user = metadata
                .get("user_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    req.user_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let owner = resolve_private_owner(
                &req.actor_user_id,
                req.actor_role.as_deref(),
                requested_user.as_deref(),
                true,
            )?;

            let value = data_obj
                .and_then(|o| o.get("value"))
                .cloned()
                .or_else(|| metadata.get("value").cloned())
                .or_else(|| req.value.clone())
                .or_else(|| {
                    data_pair.as_ref().and_then(|(_, v)| {
                        if req.content.trim().is_empty() {
                            Some(Value::String(v.clone()))
                        } else {
                            None
                        }
                    })
                })
                .or_else(|| {
                    let c = req.content.trim();
                    if c.is_empty() {
                        None
                    } else {
                        Some(Value::String(c.to_string()))
                    }
                })
                .unwrap_or(Value::Null);

            let valid_from = time_input(data_obj, &metadata, req.valid_from.as_ref(), "valid_from");
            let valid_until =
                time_input(data_obj, &metadata, req.valid_until.as_ref(), "valid_until");
            let (valid_from, valid_until) = match (&valid_from, &valid_until) {
                (Some(f), Some(u)) if f >= u => (None, None),
                _ => (valid_from, valid_until),
            };
            let explicit_expiry =
                time_input(data_obj, &metadata, req.expires_at.as_ref(), "expires_at");
            resolve_expiry(&mut metadata, ttl_s, explicit_expiry.as_ref());

            metadata.insert("key".into(), Value::String(key.clone()));
            metadata.insert("value".into(), value.clone());
            metadata.insert("type".into(), json!(value_type_name(&value)));
            metadata.insert("user_id".into(), Value::String(owner.clone()));
            insert_time_opt(&mut metadata, "valid_from", valid_from.clone());
            insert_time_opt(&mut metadata, "valid_until", valid_until.clone());
            metadata.insert("recorded_at".into(), Value::String(now_iso.clone()));
            metadata.insert("updated_at".into(), Value::String(now_iso.clone()));
            metadata
                .entry("created_at".to_string())
                .or_insert_with(|| Value::String(now_iso.clone()));
            let notes =
                validate_write_input("preferences", req.data.as_ref(), &metadata, &req.content);
            stamp_format_audit(&mut metadata, &notes);
            metadata.insert("memory_kind".into(), Value::String("preference".into()));
            metadata.insert("tier".into(), Value::String("preferences".into()));
            let val_text = value_display(&value);
            let content_trimmed = req.content.trim();
            let body = if content_trimmed.is_empty()
                || content_trimmed == val_text
                || data_obj.is_some()
                || data_pair.is_some()
            {
                format!("{key}: {val_text}")
            } else {
                content_trimmed.to_string()
            };

            let (expires_iso, expires_ep) = compute_expiry_values(&metadata, ttl_s, now_epoch);
            let mut data_out = Map::new();
            data_out.insert("key".into(), Value::String(key.clone()));
            data_out.insert("value".into(), value);
            data_out.insert("type".into(), json!(value_type_name(&metadata["value"])));
            data_out.insert("user_id".into(), Value::String(owner.clone()));
            data_out.insert("valid_from".into(), iso_z_opt_to_val(&valid_from));
            data_out.insert("valid_until".into(), iso_z_opt_to_val(&valid_until));
            data_out.insert("recorded_at".into(), Value::String(now_iso.clone()));
            data_out.insert(
                "created_at".into(),
                metadata
                    .get("created_at")
                    .cloned()
                    .unwrap_or_else(|| Value::String(now_iso.clone())),
            );
            data_out.insert("updated_at".into(), Value::String(now_iso.clone()));
            data_out.insert("expires_at".into(), expires_iso);
            data_out.insert("entry_id".into(), Value::Null);

            Ok(NormalizedWrite {
                tier,
                scope,
                content: body,
                data: data_out,
                metadata,
                supersedes: Vec::new(),
                auto_supersede: false,
                owner,
                key: Some(key),
                conversation_id: None,
                expires_epoch_s: expires_ep,
                ttl_s,
            })
        }
        "semantic" => {
            let data_ref = req.data.as_ref().filter(|v| !v.is_null());
            let raw_text = data_obj
                .and_then(|o| o.get("text"))
                .and_then(Value::as_str)
                .or_else(|| data_ref.and_then(Value::as_str))
                .or_else(|| {
                    data_obj
                        .and_then(|o| o.get("summary"))
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    let c = req.content.trim();
                    if c.is_empty() {
                        None
                    } else {
                        Some(c)
                    }
                })
                .map(str::to_string)
                .unwrap_or_else(|| match data_ref {
                    Some(other) => serde_json::to_string(other).unwrap_or_default(),
                    None => String::new(),
                });
            let text = raw_text.trim().to_string();
            if text.is_empty() {
                return Err(BackendError::unprocessable(
                    "semantic write requires text/content",
                ));
            }

            let category = category_lenient(
                data_obj
                    .and_then(|o| o.get("category"))
                    .or_else(|| metadata.get("category")),
            );
            let tags = tags_lenient(
                data_obj
                    .and_then(|o| o.get("tags"))
                    .or_else(|| metadata.get("tags")),
            );
            let importance = importance_lenient(
                data_obj
                    .and_then(|o| o.get("importance"))
                    .or_else(|| metadata.get("importance")),
            );
            let source = data_obj
                .and_then(|o| o.get("source"))
                .or_else(|| metadata.get("source"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("api")
                .to_string();

            let provenance_user = data_obj
                .and_then(|o| o.get("user_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| {
                    metadata
                        .get("user_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    req.user_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .or_else(|| {
                    req.actor_user_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                })
                .unwrap_or_default();

            let occurred_at =
                time_input(data_obj, &metadata, req.occurred_at.as_ref(), "occurred_at");
            let valid_from = time_input(data_obj, &metadata, req.valid_from.as_ref(), "valid_from");
            let valid_until =
                time_input(data_obj, &metadata, req.valid_until.as_ref(), "valid_until");
            let (valid_from, valid_until) = match (&valid_from, &valid_until) {
                (Some(f), Some(u)) if f >= u => (None, None),
                _ => (valid_from, valid_until),
            };
            let explicit_expiry =
                time_input(data_obj, &metadata, req.expires_at.as_ref(), "expires_at");
            resolve_expiry(&mut metadata, ttl_s, explicit_expiry.as_ref());

            let supersedes = salvage_supersedes_lenient(
                data_obj
                    .and_then(|o| o.get("supersedes"))
                    .or_else(|| metadata.get("supersedes")),
            );
            let rel_raw = match data_obj.and_then(|o| o.get("relationship")) {
                Some(v) => v.clone(),
                None => match metadata.get("relationship") {
                    Some(v) => v.clone(),
                    None => legacy_rel_fallback(req, &metadata, data_obj),
                },
            };
            let (relationship, relationship_text) = salvage_relationship(&rel_raw);
            metadata.insert("relationship".into(), relationship.clone());
            if let Some(raw_rel) = relationship_text {
                metadata.insert("relationship_text".into(), Value::String(raw_rel));
            }

            metadata.insert("text".into(), Value::String(text.clone()));
            metadata.insert("category".into(), Value::String(category.clone()));
            metadata.insert("tags".into(), json!(tags));
            metadata.insert("importance".into(), json!(importance));
            metadata.insert("source".into(), Value::String(source.clone()));
            if provenance_user.is_empty() {
                metadata.remove("user_id");
            } else {
                metadata.insert("user_id".into(), Value::String(provenance_user.clone()));
            }
            insert_time_opt(&mut metadata, "occurred_at", occurred_at.clone());
            insert_time_opt(&mut metadata, "valid_from", valid_from.clone());
            insert_time_opt(&mut metadata, "valid_until", valid_until.clone());
            metadata.insert("recorded_at".into(), Value::String(now_iso.clone()));
            metadata.insert("supersedes".into(), json!(supersedes));
            metadata
                .entry("created_at".to_string())
                .or_insert_with(|| Value::String(now_iso.clone()));
            let notes = semantic_audit_notes(req, &fold_write_metadata(req), &text);
            stamp_format_audit(&mut metadata, &notes);
            metadata.insert("memory_kind".into(), Value::String("semantic_fact".into()));
            metadata.insert("tier".into(), Value::String("semantic".into()));

            let (expires_iso, expires_ep) = compute_expiry_values(&metadata, ttl_s, now_epoch);
            let mut data_out = Map::new();
            data_out.insert("text".into(), Value::String(text.clone()));
            data_out.insert("category".into(), Value::String(category));
            data_out.insert("tags".into(), json!(tags));
            data_out.insert("importance".into(), json!(importance));
            data_out.insert("source".into(), Value::String(source));
            data_out.insert("user_id".into(), Value::String(provenance_user));
            data_out.insert("occurred_at".into(), iso_z_opt_to_val(&occurred_at));
            data_out.insert("valid_from".into(), iso_z_opt_to_val(&valid_from));
            data_out.insert("valid_until".into(), iso_z_opt_to_val(&valid_until));
            data_out.insert("recorded_at".into(), Value::String(now_iso.clone()));
            data_out.insert(
                "created_at".into(),
                metadata
                    .get("created_at")
                    .cloned()
                    .unwrap_or_else(|| Value::String(now_iso.clone())),
            );
            data_out.insert("expires_at".into(), expires_iso);
            data_out.insert("supersedes".into(), json!(supersedes));
            data_out.insert("relationship".into(), relationship);
            data_out.insert("entry_id".into(), Value::Null);

            Ok(NormalizedWrite {
                tier,
                scope,
                content: text,
                data: data_out,
                metadata,
                supersedes,
                auto_supersede: req.auto_supersede.unwrap_or(false),
                owner: String::new(),
                key: None,
                conversation_id: None,
                expires_epoch_s: expires_ep,
                ttl_s,
            })
        }
        _ => {
            // stm
            let data_ref = req.data.as_ref().filter(|v| !v.is_null());
            let nested_ref = metadata
                .get("stm_summary")
                .and_then(Value::as_object)
                .cloned();
            let nested = nested_ref.as_ref();

            let raw_conv = data_obj
                .and_then(|o| o.get("conversation_id"))
                .and_then(Value::as_str)
                .or_else(|| metadata.get("conversation_id").and_then(Value::as_str))
                .map(str::to_string)
                .or_else(|| req.conversation_id.clone())
                .unwrap_or_default();
            let conversation_id = validate_opaque_id(&raw_conv, "conversation_id")
                .map_err(|_| BackendError::unprocessable("stm write requires conversation_id"))?;

            let requested_user = metadata
                .get("user_id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(str::to_string)
                .or_else(|| {
                    req.user_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                });
            let owner = resolve_private_owner(
                &req.actor_user_id,
                req.actor_role.as_deref(),
                requested_user.as_deref(),
                true,
            )?;

            let content_trimmed = req.content.trim();
            let raw_summary = data_obj
                .and_then(|o| o.get("summary"))
                .and_then(Value::as_str)
                .or_else(|| data_ref.and_then(Value::as_str))
                .or_else(|| data_obj.and_then(|o| o.get("text")).and_then(Value::as_str))
                .or_else(|| {
                    nested
                        .and_then(|o| o.get("final_answer"))
                        .and_then(Value::as_str)
                })
                .or_else(|| {
                    nested
                        .and_then(|o| o.get("summary"))
                        .and_then(Value::as_str)
                })
                .or_else(|| metadata.get("summary").and_then(Value::as_str))
                .map(str::to_string)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| {
                    if !content_trimmed.is_empty() {
                        content_trimmed.to_string()
                    } else {
                        match data_ref {
                            Some(other) => serde_json::to_string(other).unwrap_or_default(),
                            None => String::new(),
                        }
                    }
                });
            let summary = raw_summary.trim().to_string();
            if summary.is_empty() {
                return Err(BackendError::unprocessable(
                    "stm write requires summary/content",
                ));
            }

            let (covers_from_turn, covers_to_turn, round_id_str) =
                salvage_turn_range(data_obj, &metadata);
            let key_points = salvage_key_points(
                data_obj
                    .and_then(|o| o.get("key_points"))
                    .or_else(|| metadata.get("key_points"))
                    .or_else(|| nested.and_then(|o| o.get("key_points"))),
            );
            let occurred_from = time_input(
                data_obj,
                &metadata,
                req.occurred_from.as_ref(),
                "occurred_from",
            );
            let occurred_to =
                time_input(data_obj, &metadata, req.occurred_to.as_ref(), "occurred_to");
            let (occurred_from, occurred_to) = match (&occurred_from, &occurred_to) {
                (Some(f), Some(t)) if f > t => (None, None),
                _ => (occurred_from, occurred_to),
            };
            let occurred_at =
                time_input(data_obj, &metadata, req.occurred_at.as_ref(), "occurred_at")
                    .or_else(|| occurred_to.clone());
            let explicit_expiry =
                time_input(data_obj, &metadata, req.expires_at.as_ref(), "expires_at");
            resolve_expiry(&mut metadata, ttl_s, explicit_expiry.as_ref());

            let supersedes = salvage_supersedes_lenient(
                data_obj
                    .and_then(|o| o.get("supersedes"))
                    .or_else(|| metadata.get("supersedes")),
            );
            let rel_raw = match data_obj.and_then(|o| o.get("relationship")) {
                Some(v) => v.clone(),
                None => match metadata.get("relationship") {
                    Some(v) => v.clone(),
                    None => legacy_rel_fallback(req, &metadata, data_obj),
                },
            };
            let (relationship, relationship_text) = salvage_relationship(&rel_raw);
            metadata.insert("relationship".into(), relationship.clone());
            if let Some(raw_rel) = relationship_text {
                metadata.insert("relationship_text".into(), Value::String(raw_rel));
            }

            metadata.insert("summary".into(), Value::String(summary.clone()));
            metadata.insert(
                "conversation_id".into(),
                Value::String(conversation_id.clone()),
            );
            metadata.insert("user_id".into(), Value::String(owner.clone()));
            metadata.insert("key_points".into(), json!(key_points));
            metadata.insert(
                "covers_from_turn".into(),
                covers_from_turn.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            metadata.insert(
                "covers_to_turn".into(),
                covers_to_turn.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            metadata.insert(
                "round_id".into(),
                round_id_str
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            insert_time_opt(&mut metadata, "occurred_at", occurred_at.clone());
            insert_time_opt(&mut metadata, "occurred_from", occurred_from.clone());
            insert_time_opt(&mut metadata, "occurred_to", occurred_to.clone());

            let mut stm_summary = Map::new();
            if let Some(existing) = nested {
                for (k, v) in existing {
                    stm_summary.insert(k.clone(), v.clone());
                }
            }
            stm_summary.insert("summary".into(), Value::String(summary.clone()));
            stm_summary.insert("final_answer".into(), Value::String(summary.clone()));
            stm_summary.insert("content".into(), Value::String(summary.clone()));
            stm_summary.insert(
                "covers_from_turn".into(),
                covers_from_turn.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            stm_summary.insert(
                "covers_to_turn".into(),
                covers_to_turn.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            stm_summary.insert(
                "round_id".into(),
                round_id_str
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null),
            );
            stm_summary.insert("key_points".into(), json!(key_points));
            stm_summary.insert(
                "conversation_id".into(),
                Value::String(conversation_id.clone()),
            );
            insert_time_opt(&mut stm_summary, "occurred_at", occurred_at.clone());
            insert_time_opt(&mut stm_summary, "occurred_from", occurred_from.clone());
            insert_time_opt(&mut stm_summary, "occurred_to", occurred_to.clone());
            stm_summary.insert("relationship".into(), relationship.clone());
            metadata.insert("stm_summary".into(), Value::Object(stm_summary));
            metadata.insert("supersedes".into(), json!(supersedes));
            metadata
                .entry("created_at".to_string())
                .or_insert_with(|| Value::String(now_iso.clone()));

            let folded_for_notes = fold_write_metadata(req);
            let notes = stm_audit_notes(req, &folded_for_notes, &summary);
            stamp_format_audit(&mut metadata, &notes);
            metadata.insert("memory_kind".into(), Value::String("stm_summary".into()));
            metadata.insert("tier".into(), Value::String("stm".into()));

            let (expires_iso, expires_ep) = compute_expiry_values(&metadata, ttl_s, now_epoch);
            let mut data_out = Map::new();
            data_out.insert("summary".into(), Value::String(summary.clone()));
            data_out.insert("content".into(), Value::String(summary.clone()));
            data_out.insert(
                "covers_from_turn".into(),
                covers_from_turn.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            data_out.insert(
                "covers_to_turn".into(),
                covers_to_turn.map(|v| json!(v)).unwrap_or(Value::Null),
            );
            data_out.insert(
                "round_id".into(),
                round_id_str.map(Value::String).unwrap_or(Value::Null),
            );
            data_out.insert(
                "conversation_id".into(),
                Value::String(conversation_id.clone()),
            );
            data_out.insert("key_points".into(), json!(key_points));
            data_out.insert("occurred_at".into(), iso_z_opt_to_val(&occurred_at));
            data_out.insert("occurred_from".into(), iso_z_opt_to_val(&occurred_from));
            data_out.insert("occurred_to".into(), iso_z_opt_to_val(&occurred_to));
            data_out.insert("recorded_at".into(), Value::String(now_iso.clone()));
            data_out.insert(
                "created_at".into(),
                metadata
                    .get("created_at")
                    .cloned()
                    .unwrap_or_else(|| Value::String(now_iso.clone())),
            );
            data_out.insert("expires_at".into(), expires_iso);
            data_out.insert("relationship".into(), relationship);
            data_out.insert("entry_id".into(), Value::Null);

            Ok(NormalizedWrite {
                tier,
                scope,
                content: summary,
                data: data_out,
                metadata,
                supersedes,
                auto_supersede: false,
                owner,
                key: None,
                conversation_id: Some(conversation_id),
                expires_epoch_s: expires_ep,
                ttl_s,
            })
        }
    }
}

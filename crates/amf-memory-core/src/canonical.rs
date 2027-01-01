//! Shared 3-tier canonical JSON schema, relationship/entity helpers, and lifecycle filters.
//!
//! Used by BOTH `local.rs` (`profile=simple`) and `byrag.rs` (`profile=byrag`) so the two
//! profiles emit byte-identical canonical `data` objects (11 / 15 / 15 exact keys).

use amf_contract::{BackendError, ContextRequest, ReadRequest, SearchRequest};
use chrono::Utc;
use serde_json::{json, Map, Value};

mod write;
pub use write::{normalize_write, validate_data_for_tier, NormalizedWrite};

pub use amf_index::{
    canonical_target_for_tier, entry_is_superseded, entry_ttl_expired, entry_ttl_expired_at,
    is_canonical_tier, normalize_timestamp_z, parse_timestamp_value,
};

pub const CANONICAL_TIERS: [&str; 3] = ["preferences", "semantic", "stm"];
pub const SEMANTIC_CATEGORIES: [&str; 4] = ["fact", "decision", "constraint", "contract"];
pub const PRIVILEGED_ROLES: [&str; 4] = ["admin", "owner", "system", "service"];

/// Single-valued relationship predicates eligible for `auto_supersede`. Multi-valued
/// relations (`depends_on`, `calls`, `uses`, ...) are NEVER auto-superseded.
pub const SINGLE_VALUED_RELATIONS: [&str; 4] =
    ["hosted_in", "deployed_in", "reports_to", "belongs_to"];

pub const PREFERENCES_DATA_KEYS: [&str; 11] = [
    "key",
    "value",
    "type",
    "user_id",
    "valid_from",
    "valid_until",
    "recorded_at",
    "created_at",
    "updated_at",
    "expires_at",
    "entry_id",
];

pub const SEMANTIC_DATA_KEYS: [&str; 15] = [
    "text",
    "category",
    "tags",
    "importance",
    "source",
    "user_id",
    "occurred_at",
    "valid_from",
    "valid_until",
    "recorded_at",
    "created_at",
    "expires_at",
    "supersedes",
    "relationship",
    "entry_id",
];

pub const STM_DATA_KEYS: [&str; 15] = [
    "summary",
    "content",
    "covers_from_turn",
    "covers_to_turn",
    "round_id",
    "conversation_id",
    "key_points",
    "occurred_at",
    "occurred_from",
    "occurred_to",
    "recorded_at",
    "created_at",
    "expires_at",
    "relationship",
    "entry_id",
];

pub fn now_epoch_s() -> i64 {
    Utc::now().timestamp()
}

pub fn now_z() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

pub fn epoch_to_z(secs: i64) -> String {
    amf_index::epoch_to_z(secs)
}

pub fn is_privileged_role(role: Option<&str>) -> bool {
    let r = role.unwrap_or("user").trim().to_ascii_lowercase();
    PRIVILEGED_ROLES.contains(&r.as_str())
}

/// Resolve private-tier (`preferences`, `stm`) owner with strict cross-user isolation.
pub fn resolve_private_owner(
    actor_user_id: &Option<String>,
    role: Option<&str>,
    requested: Option<&str>,
    for_write: bool,
) -> Result<String, BackendError> {
    let requested = requested.unwrap_or("").trim();
    let actor = actor_user_id.as_deref().unwrap_or("").trim();
    if !is_privileged_role(role) {
        if actor.is_empty() || (!requested.is_empty() && requested != actor) {
            return Err(BackendError::forbidden("memory user scope denied"));
        }
        return Ok(actor.to_string());
    }
    let owner = if !requested.is_empty() {
        requested
    } else {
        actor
    };
    if owner.is_empty() && for_write {
        return Err(BackendError::unprocessable(
            "user_id required for private memory",
        ));
    }
    Ok(owner.to_string())
}

pub fn actor_can_read_private(
    actor_user_id: &Option<String>,
    role: Option<&str>,
    owner: &str,
) -> bool {
    if is_privileged_role(role) {
        return true;
    }
    !actor_user_id.as_deref().unwrap_or("").is_empty()
        && actor_user_id.as_deref() == Some(owner)
}

pub fn display_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

pub fn value_type_name(v: &Value) -> &'static str {
    match v {
        Value::String(_) => "string",
        Value::Number(_) => "number",
        Value::Bool(_) => "boolean",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
        Value::Null => "null",
    }
}

pub fn normalize_pref_key(key: &str) -> String {
    use once_cell::sync::Lazy;
    use regex::Regex;
    static SPACE_DASH_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[\s\-]+").unwrap());
    static NON_WORD_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"[^\p{L}\p{N}_]").unwrap());
    static UNDERSCORE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"_+").unwrap());
    let mut s = key.trim().to_lowercase();
    s = SPACE_DASH_RE.replace_all(&s, "_").into_owned();
    s = NON_WORD_RE.replace_all(&s, "").into_owned();
    s = UNDERSCORE_RE
        .replace_all(&s, "_")
        .trim_matches('_')
        .to_string();
    for suf in [
        "_preferences",
        "_preference",
        "_prefs",
        "_pref",
        "_settings",
        "_setting",
    ] {
        if s.ends_with(suf) && s.len() > suf.len() {
            return s[..s.len() - suf.len()].to_string();
        }
    }
    s
}

/// Canonicalize a relationship predicate: alias map first, then lowercase snake_case for
/// non-CJK predicates (length <= 64 chars). Empty input returns `"related_to"`.
pub fn canonicalize_relation(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok("related_to".to_string());
    }
    if trimmed.chars().count() > 64 {
        return Err("relationship.relation must be at most 64 characters".into());
    }
    let lc = trimmed.to_ascii_lowercase();
    let compact = lc.replace([' ', '-'], "_");
    let mapped = match lc.as_str() {
        "depends on" | "依赖" | "依赖于" => "depends_on",
        "hosted in" | "托管于" | "托管在" => "hosted_in",
        "calls" | "call" | "调用" | "调用方" => "calls",
        "uses" | "use" | "使用" => "uses",
        "owned by" | "负责人" | "负责" | "拥有" => "owned_by",
        "reports to" | "汇报给" => "reports_to",
        "part of" | "属于" | "组成部分" => "part_of",
        "caused by" | "由...引起" | "起因" => "caused_by",
        "leads to" | "导致" => "leads_to",
        "deployed in" => "deployed_in",
        "belongs to" => "belongs_to",
        "related to" => "related_to",
        _ => match compact.as_str() {
            "depends_on" => "depends_on",
            "hosted_in" => "hosted_in",
            "calls" => "calls",
            "uses" => "uses",
            "owned_by" => "owned_by",
            "reports_to" => "reports_to",
            "part_of" => "part_of",
            "caused_by" => "caused_by",
            "leads_to" => "leads_to",
            "deployed_in" => "deployed_in",
            "belongs_to" => "belongs_to",
            "related_to" => "related_to",
            _ => "",
        },
    };
    if !mapped.is_empty() {
        return Ok(mapped.to_string());
    }
    if trimmed
        .chars()
        .any(|c| ('\u{3000}'..='\u{9fff}').contains(&c) || ('\u{ff00}'..='\u{ffef}').contains(&c))
    {
        return Ok(trimmed.to_string());
    }
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_us = false;
    for ch in lc.chars() {
        let mapped_ch = if ch.is_alphanumeric() { ch } else { '_' };
        if mapped_ch == '_' {
            if !prev_us && !out.is_empty() {
                out.push('_');
            }
            prev_us = true;
        } else {
            out.push(mapped_ch);
            prev_us = false;
        }
    }
    let out = out.trim_matches('_').to_string();
    if out.is_empty() || out.chars().count() > 64 {
        return Err("relationship.relation must normalize to a predicate <= 64 characters".into());
    }
    Ok(out)
}

/// Salvage-oriented `relationship` normalization for storage projection:
/// returns `(canonical_nullable_relationship, optional_salvage_note)`.
/// - non-null object with valid `subject` + `object`: `relation` defaults to `"related_to"` when blank.
/// - string value: saved to `relationship_text` by caller, `relationship` -> `null`.
/// - other non-null invalid values -> `null` with note.
pub fn salvage_relationship(v: &Value) -> (Value, Option<String>) {
    if v.is_null() {
        return (Value::Null, None);
    }
    let Some(obj) = v.as_object() else {
        return (
            Value::Null,
            Some("relationship was not an object; stored as null".to_string()),
        );
    };
    let subject = obj
        .get("subject")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let rel_raw = obj
        .get("relation")
        .or_else(|| obj.get("predicate"))
        .or_else(|| obj.get("rel"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let object = obj
        .get("object")
        .or_else(|| obj.get("obj"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if subject.is_empty() || subject.chars().count() > 256 || object.is_empty() || object.chars().count() > 256 {
        return (
            Value::Null,
            Some("relationship missing subject or object; stored as null".to_string()),
        );
    }
    let mut note = None;
    let rel = if rel_raw.is_empty() {
        note = Some("relationship.relation was blank; defaulted to related_to".to_string());
        "related_to".to_string()
    } else {
        canonicalize_relation(rel_raw).unwrap_or_else(|_| "related_to".to_string())
    };
    let canonical_obj = json!({"subject": subject, "relation": rel, "object": object});
    if note.is_none() {
        let canonical_input = subject.len() <= 256
            && object.len() <= 256
            && rel_raw == rel
            && obj.len() == 3
            && obj.get("subject").and_then(Value::as_str) == Some(subject)
            && obj.get("object").and_then(Value::as_str) == Some(object)
            && obj.get("relation").and_then(Value::as_str) == Some(rel.as_str());
        if !canonical_input {
            note = Some("relationship normalized to canonical keys".to_string());
        }
    }
    (canonical_obj, note)
}

/// Strict `relationship` shape (used by `validate_data_for_tier` diagnostics).
pub fn relationship_issues(v: Option<&Value>) -> Option<String> {
    let Some(val) = v else {
        return None;
    };
    if val.is_null() {
        return None;
    }
    let Some(obj) = val.as_object() else {
        return Some("relationship must be null or an object".into());
    };
    let s = obj.get("subject").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let r = obj.get("relation").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let o = obj.get("object").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if s.is_empty() || s.chars().count() > 256 {
        return Some("relationship.subject missing or invalid".into());
    }
    if r.is_empty() || r.chars().count() > 64 || canonicalize_relation(r).ok().as_deref() != Some(r) {
        return Some("relationship.relation not canonical or missing".into());
    }
    if o.is_empty() || o.chars().count() > 256 {
        return Some("relationship.object missing or invalid".into());
    }
    if obj.len() != 3 {
        return Some("relationship has extra keys".into());
    }
    None
}

/// Assert `tier` is one of `preferences`, `semantic`, `stm`; `wm`/`graph`/anything else -> 422.
pub fn assert_supported_tier(tier: &str) -> Result<String, BackendError> {
    let t = tier.trim().to_ascii_lowercase();
    if CANONICAL_TIERS.contains(&t.as_str()) {
        Ok(t)
    } else {
        Err(BackendError::unprocessable(format!("Unsupported tier: {t}")))
    }
}

/// Validate `target` on write: `target: "wm"` / `"graph"` -> 422; otherwise must match tier target.
pub fn assert_target_matches(tier: &str, target: &Option<String>) -> Result<(), BackendError> {
    if let Some(raw) = target.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let t = raw.to_ascii_lowercase();
        if t == "wm" || t == "graph" {
            return Err(BackendError::unprocessable(format!("Unsupported tier: {t}")));
        }
        let expected = canonical_target_for_tier(tier).unwrap_or("");
        if t != expected {
            return Err(BackendError::unprocessable(format!(
                "tier {tier:?} must use target {expected:?}"
            )));
        }
    }
    Ok(())
}

/// Validate explicit `tiers` on search: explicit `"wm"`/`"graph"` -> 422. Omitted -> None (all 3 tiers).
pub fn validate_search_tiers(
    tiers: &Option<Vec<String>>,
) -> Result<Option<Vec<String>>, BackendError> {
    let Some(list) = tiers else {
        return Ok(None);
    };
    let mut out: Vec<String> = Vec::new();
    for raw in list {
        let t = raw.trim().to_ascii_lowercase();
        if t.is_empty() {
            continue;
        }
        if !is_canonical_tier(&t) {
            return Err(BackendError::unprocessable(format!("Unsupported tier: {t}")));
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    Ok(if out.is_empty() { None } else { Some(out) })
}

/// Over-fetch buffer cap & multiplier for post-filtered searches/reads.
pub const OVERFETCH_CAP: i64 = 500;

pub fn overfetch_top_k(limit: i64) -> i64 {
    (limit.saturating_mul(5).max(limit + 50)).clamp(limit.max(1), OVERFETCH_CAP)
}

#[derive(Debug, Clone, Default)]
pub struct TimeFilters {
    pub as_of: Option<(String, i64)>,
    pub valid_at: Option<(String, i64)>,
    pub include_superseded: bool,
}

impl TimeFilters {
    pub fn from_request_parts(
        as_of: &Option<Value>,
        valid_at: &Option<Value>,
        include_superseded: bool,
    ) -> Result<Self, BackendError> {
        let parse_q = |v: &Option<Value>, field: &str| -> Result<Option<(String, i64)>, BackendError> {
            match v {
                None | Some(Value::Null) => Ok(None),
                Some(val) => {
                    let s = match val {
                        Value::String(s) if s.trim().is_empty() => return Ok(None),
                        _ => val,
                    };
                    parse_timestamp_value(s).map(Some).ok_or_else(|| {
                        BackendError::unprocessable(format!(
                            "Invalid timestamp field '{field}'; expected ISO 8601 or unix epoch seconds"
                        ))
                    })
                }
            }
        };
        Ok(Self {
            as_of: parse_q(as_of, "as_of")?,
            valid_at: parse_q(valid_at, "valid_at")?,
            include_superseded,
        })
    }

    pub fn from_read(req: &ReadRequest) -> Result<Self, BackendError> {
        Self::from_request_parts(&req.as_of, &req.valid_at, req.include_superseded)
    }

    pub fn from_search(req: &SearchRequest) -> Result<Self, BackendError> {
        Self::from_request_parts(&req.as_of, &req.valid_at, req.include_superseded)
    }

    pub fn from_context(req: &ContextRequest) -> Result<Self, BackendError> {
        Self::from_request_parts(&req.as_of, &req.valid_at, req.include_superseded)
    }

    pub fn has_explicit_time_query(&self) -> bool {
        self.as_of.is_some() || self.valid_at.is_some() || self.include_superseded
    }
}

pub fn to_z_relaxed(v: Option<&Value>) -> Value {
    match v.and_then(parse_timestamp_value) {
        Some((iso, _)) => Value::String(iso),
        None => Value::Null,
    }
}

pub fn ts_epoch_relaxed(v: Option<&Value>) -> Option<i64> {
    v.and_then(parse_timestamp_value).map(|(_, ep)| ep)
}

pub fn metadata_recorded_epoch(metadata: &Map<String, Value>) -> Option<i64> {
    ts_epoch_relaxed(metadata.get("recorded_at")).or_else(|| ts_epoch_relaxed(metadata.get("created_at")))
}

/// Check metadata against TTL + superseded + `as_of` (record time) + `valid_at` (event/valid time).
pub fn metadata_passes_filters(
    metadata: &Map<String, Value>,
    filters: &TimeFilters,
) -> bool {
    if entry_ttl_expired(metadata) {
        return false;
    }
    if !filters.include_superseded && entry_is_superseded(metadata) {
        return false;
    }
    if let Some((_, ts)) = &filters.as_of {
        if let Some(rec) = metadata_recorded_epoch(metadata) {
            if rec > *ts {
                return false;
            }
        }
    }
    if let Some((_, ts)) = &filters.valid_at {
        let start = ts_epoch_relaxed(metadata.get("occurred_from"))
            .or_else(|| ts_epoch_relaxed(metadata.get("occurred_at")));
        if let Some(s) = start {
            if s > *ts {
                return false;
            }
        }
        if let Some(vf) = ts_epoch_relaxed(metadata.get("valid_from")) {
            if vf > *ts {
                return false;
            }
        }
        if let Some(vu) = ts_epoch_relaxed(metadata.get("valid_until")) {
            if vu <= *ts {
                return false;
            }
        }
    }
    true
}

pub fn item_metadata(item: &Value) -> Map<String, Value> {
    item.get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

pub fn item_entry_id(item: &Value) -> Option<String> {
    for cand in [
        item.get("entry_id"),
        item.get("data").and_then(|d| d.get("entry_id")),
        item.get("metadata").and_then(|m| m.get("id").or_else(|| m.get("entry_id"))),
    ] {
        if let Some(s) = cand.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            return Some(s.to_string());
        }
    }
    None
}

/// Best-effort lifecycle/time filter on an upstream item (search hit, read item, stm item).
pub fn item_passes_filters(item: &Value, filters: &TimeFilters) -> bool {
    let meta = item_metadata(item);
    if entry_ttl_expired(&meta) || (!filters.include_superseded && entry_is_superseded(&meta)) {
        return false;
    }
    let mut merged = meta.clone();
    if let Some(d) = item.get("data").and_then(Value::as_object) {
        for (k, v) in d {
            if !v.is_null() {
                merged.insert(k.clone(), v.clone());
            }
        }
    }
    for k in ["recorded_at", "created_at", "occurred_at", "occurred_from", "valid_from", "valid_until", "expires_at"] {
        if let Some(v) = item.get(k).filter(|v| !v.is_null()) {
            merged.entry(k.to_string()).or_insert_with(|| v.clone());
        }
        if let Some(v) = meta.get(k).filter(|v| !v.is_null()) {
            merged.insert(k.to_string(), v.clone());
        }
    }
    metadata_passes_filters(&merged, filters)
}

pub fn item_matches_entity_relation(
    item: &Value,
    entity: &Option<String>,
    relation: &Option<String>,
) -> bool {
    if entity.is_none() && relation.is_none() {
        return true;
    }
    let meta = item_metadata(item);
    let matches = |rel: Option<&Value>| -> bool {
        let Some(obj) = rel.and_then(Value::as_object) else {
            return false;
        };
        if let Some(ent) = entity {
            let sm = obj.get("subject").and_then(Value::as_str).map(|s| s.eq_ignore_ascii_case(ent)).unwrap_or(false);
            let om = obj.get("object").and_then(Value::as_str).map(|s| s.eq_ignore_ascii_case(ent)).unwrap_or(false);
            if !sm && !om {
                return false;
            }
        }
        if let Some(r) = relation {
            if obj.get("relation").and_then(Value::as_str) != Some(r.as_str()) {
                return false;
            }
        }
        true
    };
    matches(meta.get("relationship")) || matches(item.get("data").and_then(|d| d.get("relationship")))
}

/// Salvage entity/relation search filter inputs (empty/invalid -> ignored, relation canonicalized).
pub fn salvage_entity_relation(
    entity: &Option<String>,
    relation: &Option<String>,
) -> (Option<String>, Option<String>) {
    let e = entity
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
        .map(str::to_string);
    let r = relation
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|raw| canonicalize_relation(raw).ok());
    (e, r)
}

fn str_or_null(v: Option<&Value>) -> Value {
    match v.and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) => Value::String(s.to_string()),
        None => Value::Null,
    }
}

fn round_id_str(v: Option<&Value>) -> Value {
    match v {
        Some(Value::String(s)) if !s.trim().is_empty() => Value::String(s.trim().to_string()),
        Some(Value::Number(n)) => Value::String(n.to_string()),
        _ => Value::Null,
    }
}

fn int_or_null(v: Option<&Value>) -> Value {
    match v {
        Some(Value::Number(n)) => n.as_i64().filter(|x| *x >= 1).map(|x| json!(x)).unwrap_or(Value::Null),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|x| *x >= 1).map(|x| json!(x)).unwrap_or(Value::Null),
        _ => Value::Null,
    }
}

pub fn string_array_lenient(v: Option<&Value>, cap: usize) -> Vec<Value> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| match x {
                Value::String(s) if !s.trim().is_empty() => Some(Value::String(s.trim().to_string())),
                _ => None,
            })
            .take(cap)
            .collect(),
        _ => Vec::new(),
    }
}

pub fn tags_lenient(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| match x {
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
                _ => None,
            })
            .take(20)
            .collect(),
        Some(Value::String(s)) => s
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .take(20)
            .map(str::to_string)
            .collect(),
        _ => Vec::new(),
    }
}

pub fn category_lenient(v: Option<&Value>) -> String {
    let raw = v.and_then(Value::as_str).map(str::trim).unwrap_or("");
    match raw.to_ascii_lowercase().as_str() {
        "constraint" | "rule" | "rules" | "hard_constraint" => "constraint",
        "contract" | "interface" | "schema" | "api" => "contract",
        "decision" | "choice" | "chosen" => "decision",
        _ => "fact",
    }
    .to_string()
}

pub fn importance_lenient(v: Option<&Value>) -> f64 {
    let n = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    n.filter(|f| f.is_finite()).unwrap_or(0.7).clamp(0.0, 1.0)
}

pub fn first_non_blank_str(cands: &[Option<&Value>]) -> Option<String> {
    for c in cands.iter().flatten() {
        if let Some(s) = c.as_str() {
            let t = s.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn non_object_data_string(d: Option<&Value>) -> Option<String> {
    match d {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

/// Build the exact fixed-key canonical `data` object (11 / 15 / 15 keys) for a tier from an
/// arbitrary upstream hit, `/read` item, or stored metadata + body content.
pub fn canonical_data_for_item(tier: &str, item: &Value) -> Map<String, Value> {
    let tier_lc = tier.trim().to_ascii_lowercase();
    let meta = item_metadata(item);
    let mut view: Map<String, Value> = Map::new();
    // Precedence (lowest -> highest): stm_summary < metadata < item top-level < item.data (non-null).
    if let Some(ss) = meta.get("stm_summary").and_then(Value::as_object) {
        for (k, v) in ss {
            if !v.is_null() {
                view.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in &meta {
        if !v.is_null() {
            view.insert(k.clone(), v.clone());
        }
    }
    if let Some(obj) = item.as_object() {
        for (k, v) in obj {
            if !matches!(
                k.as_str(),
                "metadata" | "data" | "score" | "path" | "line" | "snippet" | "scope" | "memory_kind" | "tier" | "stm_summary"
            ) && !v.is_null()
            {
                view.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(d) = item.get("data").and_then(Value::as_object) {
        for (k, v) in d {
            if !v.is_null() {
                view.insert(k.clone(), v.clone());
            }
        }
    }
    let content = item
        .get("content")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| item.get("snippet").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default();
    let d_raw = item.get("data");
    let entry_id = item_entry_id(item).map(Value::String).unwrap_or(Value::Null);
    canonical_data_from_view(&tier_lc, &view, &content, d_raw, entry_id)
}

fn canonical_data_from_view(
    tier: &str,
    view: &Map<String, Value>,
    content: &str,
    d_raw: Option<&Value>,
    entry_id: Value,
) -> Map<String, Value> {
    let mut out = Map::new();
    match tier {
        "preferences" => {
            let key = view
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("")
                .to_string();
            let value = view.get("value").cloned().unwrap_or(Value::Null);
            out.insert("key".into(), Value::String(key));
            out.insert("value".into(), value.clone());
            out.insert("type".into(), json!(value_type_name(&value)));
            out.insert("user_id".into(), str_or_null(view.get("user_id")));
            out.insert("valid_from".into(), to_z_relaxed(view.get("valid_from")));
            out.insert("valid_until".into(), to_z_relaxed(view.get("valid_until")));
            out.insert("recorded_at".into(), to_z_relaxed(view.get("recorded_at")));
            out.insert("created_at".into(), to_z_relaxed(view.get("created_at")));
            out.insert("updated_at".into(), {
                let u = to_z_relaxed(view.get("updated_at"));
                if u.is_null() {
                    to_z_relaxed(view.get("recorded_at"))
                } else {
                    u
                }
            });
            out.insert("expires_at".into(), to_z_relaxed(view.get("expires_at")));
            out.insert("entry_id".into(), entry_id);
        }
        "semantic" => {
            let text = first_non_blank_str(&[view.get("text"), view.get("summary")])
                .or_else(|| non_object_data_string(d_raw))
                .or_else(|| {
                    if content.trim().is_empty() {
                        None
                    } else {
                        Some(content.trim().to_string())
                    }
                })
                .unwrap_or_default();
            out.insert("text".into(), Value::String(text));
            out.insert("category".into(), Value::String(category_lenient(view.get("category"))));
            out.insert("tags".into(), Value::Array(tags_lenient(view.get("tags")).into_iter().map(Value::String).collect()));
            out.insert("importance".into(), json!(importance_lenient(view.get("importance"))));
            out.insert(
                "source".into(),
                Value::String(
                    view.get("source")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("api")
                        .to_string(),
                ),
            );
            out.insert("user_id".into(), str_or_null(view.get("user_id")));
            out.insert("occurred_at".into(), to_z_relaxed(view.get("occurred_at")));
            out.insert("valid_from".into(), to_z_relaxed(view.get("valid_from")));
            out.insert("valid_until".into(), to_z_relaxed(view.get("valid_until")));
            out.insert("recorded_at".into(), to_z_relaxed(view.get("recorded_at")));
            out.insert("created_at".into(), to_z_relaxed(view.get("created_at")));
            out.insert("expires_at".into(), to_z_relaxed(view.get("expires_at")));
            out.insert("supersedes".into(), Value::Array(string_array_lenient(view.get("supersedes"), 1000)));
            out.insert("relationship".into(), salvage_relationship(view.get("relationship").unwrap_or(&Value::Null)).0);
            out.insert("entry_id".into(), entry_id);
        }
        _ => {
            let summary = first_non_blank_str(&[
                view.get("summary"),
                view.get("final_answer"),
                view.get("text"),
            ])
            .or_else(|| non_object_data_string(d_raw))
            .or_else(|| {
                if content.trim().is_empty() {
                    None
                } else {
                    Some(content.trim().to_string())
                }
            })
            .unwrap_or_default();
            out.insert("summary".into(), Value::String(summary.clone()));
            out.insert("content".into(), Value::String(summary));
            out.insert("covers_from_turn".into(), int_or_null(view.get("covers_from_turn")));
            out.insert("covers_to_turn".into(), int_or_null(view.get("covers_to_turn")));
            out.insert("round_id".into(), round_id_str(view.get("round_id")));
            out.insert("conversation_id".into(), str_or_null(view.get("conversation_id")));
            out.insert("key_points".into(), Value::Array(string_array_lenient(view.get("key_points"), 200)));
            out.insert("occurred_at".into(), to_z_relaxed(view.get("occurred_at")));
            out.insert("occurred_from".into(), to_z_relaxed(view.get("occurred_from")));
            out.insert("occurred_to".into(), to_z_relaxed(view.get("occurred_to")));
            out.insert("recorded_at".into(), to_z_relaxed(view.get("recorded_at")));
            out.insert("created_at".into(), to_z_relaxed(view.get("created_at")));
            out.insert("expires_at".into(), to_z_relaxed(view.get("expires_at")));
            out.insert("relationship".into(), salvage_relationship(view.get("relationship").unwrap_or(&Value::Null)).0);
            out.insert("entry_id".into(), entry_id);
        }
    }
    out
}

fn search_hit_snippet(tier: &str, data: &Map<String, Value>) -> String {
    match tier {
        "preferences" => {
            let k = data.get("key").and_then(Value::as_str).unwrap_or("");
            let v = data.get("value").map(display_value).unwrap_or_default();
            format!("{k}: {v}")
        }
        "semantic" => data.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
        _ => data.get("summary").and_then(Value::as_str).unwrap_or("").to_string(),
    }
}

/// Normalize a search `hits[]` element: keep outer keys, add exact canonical `data`, clean `snippet`.
pub fn normalize_search_hit(item: &Value) -> Option<Value> {
    let mut obj = item.as_object().cloned()?;
    let tier = obj
        .get("tier")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|t| is_canonical_tier(t))
        .or_else(|| {
            obj.get("metadata")
                .and_then(|m| m.get("tier"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|t| is_canonical_tier(t))
        })?;
    let data = Value::Object(canonical_data_for_item(&tier, item));
    let snippet = data
        .as_object()
        .map(|d| search_hit_snippet(&tier, d))
        .unwrap_or_default();
    obj.insert("tier".into(), Value::String(tier.clone()));
    obj.insert("snippet".into(), Value::String(snippet));
    obj.insert("data".into(), data.clone());
    obj.entry("path".to_string()).or_insert_with(|| Value::String(String::new()));
    obj.entry("line".to_string()).or_insert_with(|| json!(0));
    obj.entry("score".to_string()).or_insert_with(|| json!(0.0));
    obj.entry("scope".to_string()).or_insert(Value::Null);
    obj.entry("entry_id".to_string())
        .or_insert_with(|| data.get("entry_id").cloned().unwrap_or(Value::Null));
    obj.entry("created_at".to_string())
        .or_insert_with(|| data.get("created_at").cloned().unwrap_or(Value::Null));
    obj.entry("memory_kind".to_string())
        .or_insert_with(|| {
            let k = match tier.as_str() {
                "preferences" => "preference",
                "stm" => "stm_summary",
                _ => "semantic_fact",
            };
            Value::String(k.to_string())
        });
    let meta_entry = obj.entry("metadata".to_string()).or_insert_with(|| Value::Object(Map::new()));
    if let Some(meta) = meta_entry.as_object_mut() {
        if let Some(d) = data.as_object() {
            for (k, v) in d {
                if k != "entry_id" {
                    meta.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
        }
    }
    Some(Value::Object(obj))
}

pub fn stm_read_item_normalized(item: &Value) -> Value {
    Value::Object(canonical_data_for_item("stm", item))
}

/// Normalize a `stm` `/read` response into chronological `Vec<Value>` of exact 15-key items.
pub fn normalize_stm_read_list(val: Value) -> Vec<Value> {
    let raw_items: Vec<Value> = match val {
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
    let mut out: Vec<Value> = raw_items
        .iter()
        .filter(|v| v.is_object())
        .map(stm_read_item_normalized)
        .filter(|it| {
            it.get("summary")
                .and_then(Value::as_str)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        })
        .collect();
    out.sort_by(|a, b| {
        let af = a.get("covers_from_turn").and_then(Value::as_i64);
        let bf = b.get("covers_from_turn").and_then(Value::as_i64);
        let key = |v: &Value, field: &str| {
            v.get(field).and_then(Value::as_str).unwrap_or("").to_string()
        };
        (af.is_none(), af.unwrap_or(0), key(a, "recorded_at"), key(a, "created_at")).cmp(&(
            bf.is_none(),
            bf.unwrap_or(0),
            key(b, "recorded_at"),
            key(b, "created_at"),
        ))
    });
    out
}

/// Apply `exclude_recent_turns` rule on STM items:
/// keeps entries with `covers_to_turn <= max_turn - exclude_recent_turns` when turn metadata
/// exists; otherwise skips the newest N entries. Chronological order preserved.
pub fn apply_exclude_recent_turns(items: Vec<Value>, exclude_recent_turns: Option<i64>) -> Vec<Value> {
    let Some(n) = exclude_recent_turns.filter(|n| *n > 0) else {
        return items;
    };
    let has_turns = items
        .iter()
        .any(|it| it.get("covers_to_turn").and_then(Value::as_i64).is_some());
    if has_turns {
        let max_turn = items
            .iter()
            .filter_map(|it| it.get("covers_to_turn").and_then(Value::as_i64))
            .max()
            .unwrap_or(0);
        let cutoff = max_turn - n;
        items
            .into_iter()
            .filter(|it| {
                it.get("covers_to_turn")
                    .and_then(Value::as_i64)
                    .map(|t| t <= cutoff)
                    .unwrap_or(true)
            })
            .collect()
    } else {
        let keep = items.len().saturating_sub(n as usize);
        items.into_iter().take(keep).collect()
    }
}

pub fn mirror_data_into_metadata(data: &Map<String, Value>, meta: &mut Map<String, Value>) {
    for (k, v) in data {
        if k != "entry_id" {
            meta.insert(k.clone(), v.clone());
        }
    }
}

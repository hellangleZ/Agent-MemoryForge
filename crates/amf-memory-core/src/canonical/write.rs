//! Tolerant field-level write normalization + strict diagnostics (`validate_data_for_tier`).
//!
//! Hard 422 rules (ONLY these):
//!   - removed tier `wm` / `graph` (or `target: "wm"` / `"graph"`)
//!   - totally missing/blank memory text (no text in `data`/`summary`/`content`/fallback) or missing preference `key`
//! Everything else is salvaged field-by-field so meaningful LLM memory text is never lost.

use super::*;
use amf_contract::WriteRequest;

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
}

fn is_blank(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    }
}

fn data_str_or_text(data: Option<&Value>) -> Option<String> {
    match data {
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_string()),
        Some(Value::Object(_)) => None,
        Some(v) if !v.is_null() => Some(v.to_string()),
        _ => None,
    }
}

/// Pick a timestamp field with precedence: `data` (non-null) > top-level > `metadata` > `stm_summary`.
/// Unparseable non-null values are salvaged to `None` (with a note).
fn salvage_ts(
    field: &str,
    data: Option<&Map<String, Value>>,
    top: Option<&Value>,
    metadata: &Map<String, Value>,
    stm_summary: Option<&Map<String, Value>>,
    notes: &mut Vec<String>,
) -> Option<(String, i64)> {
    let candidates = [
        data.and_then(|m| m.get(field)),
        top,
        metadata.get(field),
        stm_summary.and_then(|m| m.get(field)),
    ];
    let mut saw_invalid = false;
    for cand in candidates {
        let Some(v) = cand else { continue };
        if v.is_null() || v.as_str() == Some("") {
            continue;
        }
        if let Some(pair) = parse_timestamp_value(v) {
            return Some(pair);
        }
        saw_invalid = true;
    }
    if saw_invalid {
        notes.push(format!("{field} not valid ISO/epoch; stored as null"));
    }
    None
}

fn salvaged_turn_pair(
    data: Option<&Map<String, Value>>,
    metadata: &Map<String, Value>,
    stm_summary: Option<&Map<String, Value>>,
    notes: &mut Vec<String>,
) -> (Option<i64>, Option<i64>) {
    let get = |k: &str| -> Option<i64> {
        let v = data
            .and_then(|m| m.get(k))
            .filter(|v| !v.is_null())
            .or_else(|| metadata.get(k).filter(|v| !v.is_null()))
            .or_else(|| stm_summary.and_then(|m| m.get(k)).filter(|v| !v.is_null()))?;
        match v {
            Value::Number(n) => n.as_i64().filter(|x| *x >= 1),
            Value::String(s) => s.trim().parse::<i64>().ok().filter(|x| *x >= 1),
            _ => None,
        }
    };
    let f = get("covers_from_turn");
    let t = get("covers_to_turn");
    match (f, t) {
        (Some(fv), Some(tv)) if tv < fv => {
            notes.push("covers_to_turn < covers_from_turn; both set to null".to_string());
            (None, None)
        }
        _ => (f, t),
    }
}

fn pick_supersedes(
    data: Option<&Map<String, Value>>,
    top: &Option<Vec<String>>,
    metadata: &Map<String, Value>,
) -> Vec<String> {
    let mut raw_list: Vec<String> = Vec::new();
    if let Some(arr) = top {
        for s in arr {
            let t = s.trim();
            if !t.is_empty() && !raw_list.iter().any(|x| x == t) {
                raw_list.push(t.to_string());
            }
        }
    }
    for src in [metadata.get("supersedes"), data.and_then(|m| m.get("supersedes"))] {
        if let Some(Value::Array(arr)) = src {
            let from_arr: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
            if data.and_then(|m| m.get("supersedes")).is_some() && src.is_some() {
                return from_arr;
            }
            for s in from_arr {
                if !raw_list.contains(&s) {
                    raw_list.push(s);
                }
            }
        }
    }
    raw_list
}

/// Validate and salvage-normalize a `WriteRequest` into canonical tier `data` + mirrored `metadata`.
pub fn normalize_write(req: &WriteRequest) -> Result<NormalizedWrite, BackendError> {
    let tier = assert_supported_tier(&req.tier)?;
    assert_target_matches(&tier, &req.target)?;

    let data_map = req.data.as_ref().and_then(Value::as_object);
    let data_non_obj: Option<Value> = match &req.data {
        None | Some(Value::Null) | Some(Value::Object(_)) => None,
        Some(v) => Some(v.clone()),
    };
    let mut notes: Vec<String> = Vec::new();
    let mut hard_invalid_supersedes = false;

    // ttl_s: positive integer on all tiers; invalid ttl_s -> ignored with repair note (never blocks memory text).
    let ttl_s: Option<i64> = {
        let raw_ttl = req
            .ttl_s
            .map(|n| json!(n))
            .or_else(|| req.metadata.get("ttl_s").filter(|v| !v.is_null()).cloned())
            .or_else(|| data_map.and_then(|m| m.get("ttl_s")).filter(|v| !v.is_null()).cloned());
        match raw_ttl {
            None => None,
            Some(v) => {
                let n = v
                    .as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok()));
                match n {
                    Some(t) if t > 0 => Some(t),
                    _ => {
                        notes.push("ttl_s must be positive; ignored".to_string());
                        None
                    }
                }
            }
        }
    };

    let scope = if req.scope.trim().is_empty() {
        "project".to_string()
    } else {
        req.scope.trim().to_string()
    };
    let stm_sum = req.metadata.get("stm_summary").and_then(Value::as_object);

    let mut valid_from = salvage_ts("valid_from", data_map, req.valid_from.as_ref(), &req.metadata, stm_sum, &mut notes);
    let mut valid_until = salvage_ts("valid_until", data_map, req.valid_until.as_ref(), &req.metadata, stm_sum, &mut notes);
    if let (Some((_, f)), Some((_, u))) = (&valid_from, &valid_until) {
        if f >= u {
            notes.push("valid_from >= valid_until; both set to null".to_string());
            valid_from = None;
            valid_until = None;
        }
    }

    let mut occurred_at = None;
    let mut occurred_from = None;
    let mut occurred_to = None;
    if tier == "stm" {
        occurred_at = salvage_ts("occurred_at", data_map, req.occurred_at.as_ref(), &req.metadata, stm_sum, &mut notes);
        occurred_from = salvage_ts("occurred_from", data_map, req.occurred_from.as_ref(), &req.metadata, stm_sum, &mut notes);
        occurred_to = salvage_ts("occurred_to", data_map, req.occurred_to.as_ref(), &req.metadata, stm_sum, &mut notes);
        if let (Some((_, f)), Some((_, t))) = (&occurred_from, &occurred_to) {
            if f > t {
                notes.push("occurred_from > occurred_to; span set to null".to_string());
                occurred_from = None;
                occurred_to = None;
            }
        }
        if occurred_at.is_none() {
            occurred_at = occurred_to.clone();
        }
    }

    let explicit_expires = salvage_ts("expires_at", data_map, req.expires_at.as_ref(), &req.metadata, stm_sum, &mut notes);
    let (expires_iso, expires_epoch): (Value, Option<i64>) = if let Some((iso, ep)) = explicit_expires {
        (Value::String(iso), Some(ep))
    } else if let Some(t) = ttl_s {
        let ep = now_epoch_s() + t;
        (Value::String(epoch_to_z(ep)), Some(ep))
    } else {
        (Value::Null, None)
    };
    let expires_s_val = expires_epoch.map(|ep| json!(ep)).unwrap_or(Value::Null);

    let now_zs = now_z();
    let recorded_at = salvage_ts("recorded_at", data_map, None, &req.metadata, stm_sum, &mut Vec::new())
        .map(|(s, _)| s)
        .unwrap_or_else(|| now_zs.clone());
    let created_at = salvage_ts("created_at", data_map, None, &req.metadata, stm_sum, &mut Vec::new())
        .map(|(s, _)| s)
        .unwrap_or_else(|| now_zs.clone());

    // Check supersedes type salvage.
    if let Some(sup) = data_map.and_then(|m| m.get("supersedes")) {
        if !sup.is_null() && !sup.is_array() {
            hard_invalid_supersedes = true;
        }
    }
    if hard_invalid_supersedes {
        notes.push("supersedes not an array; ignored".to_string());
    }
    let supersedes = pick_supersedes(data_map, &req.supersedes, &req.metadata);
    let auto_supersede = req.auto_supersede.unwrap_or(false);

    let mut meta = req.metadata.clone();
    // Remove raw malformed relationship so we mirror clean one.
    meta.insert("recorded_at".into(), Value::String(recorded_at.clone()));
    meta.insert("created_at".into(), Value::String(created_at.clone()));
    meta.insert("expires_at".into(), expires_iso.clone());
    meta.insert("expires_at_s".into(), expires_s_val);
    if let Some(t) = ttl_s {
        meta.insert("ttl_s".into(), json!(t));
    } else {
        meta.remove("ttl_s");
    }

    let mut data_out = Map::new();
    let mut content_out = req.content.trim().to_string();
    let mut owner_out = String::new();
    let mut key_out: Option<String> = None;
    let mut conv_out: Option<String> = None;

    match tier.as_str() {
        "preferences" => {
            // Key precedence: data.key -> metadata.key -> req.key -> parse "k:v" from data string or content.
            // (`metadata.key` wins over the legacy top-level `key` field; established Python parity.)
            let mut raw_key = data_map
                .and_then(|m| m.get("key"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| req.metadata.get("key").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .or_else(|| req.key.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string));
            let mut inline_value: Option<Value> = None;
            if raw_key.is_none() {
                if let Some(src) = data_str_or_text(req.data.as_ref()).or_else(|| {
                    if !content_out.is_empty() {
                        Some(content_out.clone())
                    } else {
                        None
                    }
                }) {
                    if let Some((k, v)) = src.split_once(':') {
                        let kt = k.trim();
                        if !kt.is_empty() {
                            raw_key = Some(kt.to_string());
                            inline_value = Some(Value::String(v.trim().to_string()));
                        }
                    }
                }
            }
            let raw_key = raw_key.unwrap_or_default();
            let key = normalize_pref_key(&raw_key);
            if key.is_empty() {
                return Err(BackendError::unprocessable("preferences write requires key"));
            }
            let requested_user = data_map
                .and_then(|m| m.get("user_id"))
                .and_then(Value::as_str)
                .or(req.user_id.as_deref())
                .or_else(|| req.metadata.get("user_id").and_then(Value::as_str));
            let owner = resolve_private_owner(
                &req.actor_user_id,
                req.actor_role.as_deref(),
                requested_user,
                true,
            )?;
            // value native type: preserve exactly what caller passed.
            // Precedence: data.value -> metadata.value -> legacy top-level `value`.
            let value = if let Some(v) = data_map.and_then(|m| m.get("value")) {
                v.clone()
            } else if let Some(v) = req.metadata.get("value") {
                v.clone()
            } else if let Some(v) = &req.value {
                v.clone()
            } else if let Some(v) = inline_value {
                v
            } else if data_map.is_none() {
                data_str_or_text(req.data.as_ref())
                    .map(Value::String)
                    .unwrap_or_else(|| Value::String(content_out.clone()))
            } else {
                Value::String(content_out.clone())
            };
            let vtype = value_type_name(&value);
            if let Some(want) = data_map.and_then(|m| m.get("type")).and_then(Value::as_str) {
                if !want.trim().is_empty() && want.trim() != vtype {
                    notes.push(format!("data.type '{want}' mismatched value type '{vtype}'; derived from value"));
                }
            }
            content_out = format!("{key}: {}", display_value(&value));
            meta.insert("key".into(), Value::String(key.clone()));
            meta.insert("value".into(), value.clone());
            meta.insert("type".into(), json!(vtype));
            meta.insert("user_id".into(), Value::String(owner.clone()));
            meta.insert("valid_from".into(), valid_from.as_ref().map(|(s, _)| Value::String(s.clone())).unwrap_or(Value::Null));
            meta.insert("valid_until".into(), valid_until.as_ref().map(|(s, _)| Value::String(s.clone())).unwrap_or(Value::Null));
            meta.insert("updated_at".into(), Value::String(recorded_at.clone()));
            meta.entry("memory_kind".to_string()).or_insert_with(|| json!("preference"));
            meta.remove("stm_summary");

            data_out.insert("key".into(), Value::String(key.clone()));
            data_out.insert("value".into(), value);
            data_out.insert("type".into(), json!(vtype));
            data_out.insert("user_id".into(), Value::String(owner.clone()));
            data_out.insert("valid_from".into(), meta.get("valid_from").cloned().unwrap_or(Value::Null));
            data_out.insert("valid_until".into(), meta.get("valid_until").cloned().unwrap_or(Value::Null));
            data_out.insert("recorded_at".into(), Value::String(recorded_at.clone()));
            data_out.insert("created_at".into(), Value::String(created_at));
            data_out.insert("updated_at".into(), Value::String(recorded_at.clone()));
            data_out.insert("expires_at".into(), expires_iso);
            data_out.insert("entry_id".into(), Value::Null);
            owner_out = owner;
            key_out = Some(key);
        }
        "semantic" => {
            // Text fallback: data.text -> data.summary (or stringified data object) -> data string -> metadata.text -> content.
            let mut text = first_non_blank_str(&[
                data_map.and_then(|m| m.get("text")),
                data_map.and_then(|m| m.get("summary")),
                req.metadata.get("text"),
            ]);
            if text.is_none() {
                if let Some(d) = &req.data {
                    match d {
                        Value::String(s) if !s.trim().is_empty() => text = Some(s.trim().to_string()),
                        Value::Object(m) if !m.is_empty() => {
                            let s = serde_json::to_string(d).unwrap_or_default();
                            if !s.is_empty() {
                                notes.push("data had no text key; serialized data JSON into text".to_string());
                                text = Some(s);
                            }
                        }
                        Value::Array(_) | Value::Number(_) | Value::Bool(_) => {
                            text = Some(d.to_string());
                            notes.push("non-object data serialized into text".to_string());
                        }
                        _ => {}
                    }
                }
            }
            if text.as_deref().unwrap_or("").trim().is_empty() {
                text = first_non_blank_str(&[Some(&Value::String(content_out.clone()))]);
            }
            let text = text.unwrap_or_default();
            if text.trim().is_empty() {
                return Err(BackendError::unprocessable("semantic write requires non-blank text"));
            }
            let text = text.chars().take(4000).collect::<String>();

            let raw_cat = data_map
                .and_then(|m| m.get("category"))
                .or_else(|| req.metadata.get("category"));
            let category = category_lenient(raw_cat);
            if raw_cat.is_some_and(|v| !v.is_null())
                && category_lenient(raw_cat) != raw_cat.and_then(Value::as_str).unwrap_or("").trim()
            {
                notes.push(format!("category normalized to '{category}'"));
            }

            let raw_tags = data_map
                .and_then(|m| m.get("tags"))
                .or_else(|| req.metadata.get("tags"));
            let tags = tags_lenient(raw_tags);
            if let Some(rt) = raw_tags.filter(|v| !v.is_null()) {
                if !rt.is_array() {
                    notes.push("tags converted to string array".to_string());
                } else if rt.as_array().is_some_and(|a| a.iter().any(|x| !x.is_string())) {
                    notes.push("non-string tag items dropped".to_string());
                } else if rt.as_array().is_some_and(|a| a.len() > 20) {
                    notes.push("tags truncated to 20 items".to_string());
                }
            }

            let raw_imp = data_map
                .and_then(|m| m.get("importance"))
                .or_else(|| req.metadata.get("importance"))
                .filter(|v| !v.is_null());
            let importance = importance_lenient(raw_imp);
            if let Some(ri) = raw_imp {
                let parsed = ri.as_f64().or_else(|| ri.as_str().and_then(|s| s.parse::<f64>().ok()));
                match parsed {
                    None => notes.push("importance not numeric; defaulted to 0.7".to_string()),
                    Some(f) if !(0.0..=1.0).contains(&f) => notes.push("importance clamped to [0,1]".to_string()),
                    _ => {}
                }
            }

            let source = data_map
                .and_then(|m| m.get("source"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| req.metadata.get("source").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
                .unwrap_or("api")
                .to_string();
            let uid = data_map
                .and_then(|m| m.get("user_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| req.user_id.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                .or_else(|| req.metadata.get("user_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()))
                .or_else(|| req.actor_user_id.as_deref().map(str::trim).filter(|s| !s.is_empty()))
                .map(str::to_string);

            let rel_input = match data_map.and_then(|m| m.get("relationship")) {
                Some(v) => v.clone(),
                None => match req.metadata.get("relationship") {
                    Some(v) => v.clone(),
                    None => {
                        let s = req.subject.as_deref().or_else(|| req.metadata.get("subject").and_then(Value::as_str)).unwrap_or("").trim();
                        let r = req.relation.as_deref().or_else(|| req.metadata.get("relation").and_then(Value::as_str)).unwrap_or("").trim();
                        let o = req.obj.as_deref().or_else(|| req.metadata.get("obj").and_then(Value::as_str)).unwrap_or("").trim();
                        if !s.is_empty() && !o.is_empty() {
                            json!({"subject": s, "relation": r, "object": o})
                        } else {
                            Value::Null
                        }
                    }
                },
            };
            if let Some(rs) = rel_input.as_str().filter(|s| !s.trim().is_empty()) {
                meta.insert("relationship_text".into(), Value::String(rs.to_string()));
            }
            let (relationship, rel_note) = salvage_relationship(&rel_input);
            if let Some(n) = rel_note {
                notes.push(n);
            }

            content_out = text.clone();
            meta.insert("text".into(), Value::String(text.clone()));
            meta.insert("category".into(), Value::String(category.clone()));
            meta.insert("tags".into(), json!(tags));
            meta.insert("importance".into(), json!(importance));
            meta.insert("source".into(), Value::String(source.clone()));
            if let Some(u) = &uid {
                meta.insert("user_id".into(), Value::String(u.clone()));
            }
            meta.insert("occurred_at".into(), occurred_at.map(|(s, _)| Value::String(s)).unwrap_or(Value::Null));
            meta.insert("valid_from".into(), valid_from.as_ref().map(|(s, _)| Value::String(s.clone())).unwrap_or(Value::Null));
            meta.insert("valid_until".into(), valid_until.as_ref().map(|(s, _)| Value::String(s.clone())).unwrap_or(Value::Null));
            if !supersedes.is_empty() {
                meta.insert("supersedes".into(), json!(supersedes));
            } else {
                meta.remove("supersedes");
            }
            meta.insert("relationship".into(), relationship.clone());
            meta.entry("memory_kind".to_string()).or_insert_with(|| json!("semantic_fact"));

            data_out.insert("text".into(), Value::String(text));
            data_out.insert("category".into(), Value::String(category));
            data_out.insert("tags".into(), json!(tags));
            data_out.insert("importance".into(), json!(importance));
            data_out.insert("source".into(), Value::String(source));
            data_out.insert("user_id".into(), uid.map(Value::String).unwrap_or(Value::Null));
            data_out.insert("occurred_at".into(), meta.get("occurred_at").cloned().unwrap_or(Value::Null));
            data_out.insert("valid_from".into(), meta.get("valid_from").cloned().unwrap_or(Value::Null));
            data_out.insert("valid_until".into(), meta.get("valid_until").cloned().unwrap_or(Value::Null));
            data_out.insert("recorded_at".into(), Value::String(recorded_at.clone()));
            data_out.insert("created_at".into(), Value::String(created_at));
            data_out.insert("expires_at".into(), expires_iso);
            data_out.insert("supersedes".into(), json!(supersedes));
            data_out.insert("relationship".into(), relationship);
            data_out.insert("entry_id".into(), Value::Null);
        }
        _ => {
            // stm
            let mut summary = first_non_blank_str(&[
                data_map.and_then(|m| m.get("summary")),
                data_map.and_then(|m| m.get("text")),
                data_map.and_then(|m| m.get("content")),
                stm_sum.and_then(|m| m.get("final_answer")),
                stm_sum.and_then(|m| m.get("summary")),
                req.metadata.get("summary"),
            ]);
            if summary.is_none() {
                if let Some(d) = &req.data {
                    match d {
                        Value::String(s) if !s.trim().is_empty() => summary = Some(s.trim().to_string()),
                        Value::Object(m) if !m.is_empty() => {
                            summary = Some(serde_json::to_string(d).unwrap_or_default());
                            notes.push("stm data had no summary key; serialized data JSON into summary".to_string());
                        }
                        Value::Array(_) | Value::Number(_) | Value::Bool(_) => {
                            summary = Some(d.to_string());
                        }
                        _ => {}
                    }
                }
            }
            if summary.as_deref().unwrap_or("").trim().is_empty() {
                summary = first_non_blank_str(&[Some(&Value::String(content_out.clone()))]);
            }
            let summary = summary.unwrap_or_default();
            if summary.trim().is_empty() {
                return Err(BackendError::unprocessable("stm write requires non-blank summary or content"));
            }

            let raw_conv = data_map
                .and_then(|m| m.get("conversation_id"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .or_else(|| req.conversation_id.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .or_else(|| req.metadata.get("conversation_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .or_else(|| stm_sum.and_then(|m| m.get("conversation_id")).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_string))
                .unwrap_or_default();
            if raw_conv.is_empty() {
                return Err(BackendError::unprocessable("stm write requires conversation_id"));
            }
            let requested_user = data_map
                .and_then(|m| m.get("user_id"))
                .and_then(Value::as_str)
                .or(req.user_id.as_deref())
                .or_else(|| req.metadata.get("user_id").and_then(Value::as_str))
                .or_else(|| stm_sum.and_then(|m| m.get("user_id")).and_then(Value::as_str));
            let owner = resolve_private_owner(
                &req.actor_user_id,
                req.actor_role.as_deref(),
                requested_user,
                true,
            )?;

            let round_id_val = {
                let r = data_map.and_then(|m| m.get("round_id")).filter(|v| !v.is_null())
                    .or_else(|| req.metadata.get("round_id").filter(|v| !v.is_null()))
                    .or_else(|| stm_sum.and_then(|m| m.get("round_id")).filter(|v| !v.is_null()));
                round_id_from(r)
            };
            let round_num: Option<i64> = match &round_id_val {
                Value::String(s) => s.trim().parse::<i64>().ok().filter(|x| *x >= 1),
                _ => None,
            };
            let chunk_rounds: i64 = data_map
                .and_then(|m| m.get("chunk_rounds").or_else(|| m.get("covered_turns")))
                .or_else(|| req.metadata.get("chunk_rounds").or_else(|| req.metadata.get("covered_turns")))
                .or_else(|| stm_sum.and_then(|m| m.get("chunk_rounds")))
                .and_then(Value::as_i64)
                .filter(|x| *x >= 1)
                .unwrap_or(1);

            let (mut covers_from, mut covers_to) = salvaged_turn_pair(data_map, &req.metadata, stm_sum, &mut notes);
            if covers_to.is_none() {
                covers_to = round_num;
            }
            if covers_from.is_none() {
                if let Some(ct) = covers_to {
                    covers_from = Some((ct - chunk_rounds + 1).max(1));
                }
            }
            if let (Some(f), Some(t)) = (covers_from, covers_to) {
                if t < f {
                    notes.push("covers_to_turn < covers_from_turn; both set to null".to_string());
                    covers_from = None;
                    covers_to = None;
                }
            }

            let raw_kp = data_map
                .and_then(|m| m.get("key_points"))
                .or_else(|| stm_sum.and_then(|m| m.get("key_points")))
                .or_else(|| req.metadata.get("key_points"))
                .filter(|v| !v.is_null());
            let key_points: Vec<Value> = match raw_kp {
                None => Vec::new(),
                Some(Value::Array(arr)) => {
                    if arr.iter().any(|x| !x.is_string()) {
                        notes.push("non-string key_points items dropped".to_string());
                    }
                    arr.iter().filter_map(|x| x.as_str().map(|s| Value::String(s.to_string()))).collect()
                }
                Some(other) => {
                    notes.push("key_points non-array wrapped or dropped".to_string());
                    other.as_str().map(|s| vec![Value::String(s.to_string())]).unwrap_or_default()
                }
            };

            let rel_val = data_map
                .and_then(|m| m.get("relationship"))
                .or_else(|| req.metadata.get("relationship"))
                .or_else(|| stm_sum.and_then(|m| m.get("relationship")))
                .cloned()
                .unwrap_or(Value::Null);
            if let Some(rs) = rel_val.as_str().filter(|s| !s.trim().is_empty()) {
                meta.insert("relationship_text".into(), Value::String(rs.to_string()));
            }
            let (relationship, rel_note) = salvage_relationship(&rel_val);
            if let Some(n) = rel_note {
                notes.push(n);
            }

            content_out = summary.clone();
            meta.insert("user_id".into(), Value::String(owner.clone()));
            meta.insert("conversation_id".into(), Value::String(raw_conv.clone()));
            meta.insert("summary".into(), Value::String(summary.clone()));
            meta.insert("round_id".into(), round_id_val.clone());
            meta.insert("covers_from_turn".into(), covers_from.map(|v| json!(v)).unwrap_or(Value::Null));
            meta.insert("covers_to_turn".into(), covers_to.map(|v| json!(v)).unwrap_or(Value::Null));
            meta.insert("key_points".into(), Value::Array(key_points.clone()));
            meta.insert("occurred_at".into(), occurred_at.map(|(s, _)| Value::String(s)).unwrap_or(Value::Null));
            meta.insert("occurred_from".into(), occurred_from.as_ref().map(|(s, _)| Value::String(s.clone())).unwrap_or(Value::Null));
            meta.insert("occurred_to".into(), occurred_to.as_ref().map(|(s, _)| Value::String(s.clone())).unwrap_or(Value::Null));
            meta.insert("relationship".into(), relationship.clone());
            meta.insert("memory_kind".into(), Value::String("stm_summary".into()));

            let mut ss: Map<String, Value> = stm_sum.cloned().unwrap_or_default();
            ss.insert("summary".into(), Value::String(summary.clone()));
            ss.insert("final_answer".into(), Value::String(summary.clone()));
            ss.insert("content".into(), Value::String(summary.clone()));
            ss.insert("covers_from_turn".into(), covers_from.map(|v| json!(v)).unwrap_or(Value::Null));
            ss.insert("covers_to_turn".into(), covers_to.map(|v| json!(v)).unwrap_or(Value::Null));
            ss.insert("key_points".into(), Value::Array(key_points.clone()));
            ss.insert("round_id".into(), round_id_val.clone());
            ss.insert("conversation_id".into(), Value::String(raw_conv.clone()));
            meta.insert("stm_summary".into(), Value::Object(ss));

            data_out.insert("summary".into(), Value::String(summary.clone()));
            data_out.insert("content".into(), Value::String(summary));
            data_out.insert("covers_from_turn".into(), covers_from.map(|v| json!(v)).unwrap_or(Value::Null));
            data_out.insert("covers_to_turn".into(), covers_to.map(|v| json!(v)).unwrap_or(Value::Null));
            data_out.insert("round_id".into(), round_id_val);
            data_out.insert("conversation_id".into(), Value::String(raw_conv.clone()));
            data_out.insert("key_points".into(), Value::Array(key_points));
            data_out.insert("occurred_at".into(), meta.get("occurred_at").cloned().unwrap_or(Value::Null));
            data_out.insert("occurred_from".into(), meta.get("occurred_from").cloned().unwrap_or(Value::Null));
            data_out.insert("occurred_to".into(), meta.get("occurred_to").cloned().unwrap_or(Value::Null));
            data_out.insert("recorded_at".into(), Value::String(recorded_at.clone()));
            data_out.insert("created_at".into(), Value::String(created_at));
            data_out.insert("expires_at".into(), expires_iso);
            data_out.insert("relationship".into(), relationship);
            data_out.insert("entry_id".into(), Value::Null);

            owner_out = owner;
            conv_out = Some(raw_conv);
        }
    }

    // Compute repair audit flag: inspect raw caller-supplied fields via strict validator on raw data view.
    let raw_view = build_raw_check_value(&tier, req, data_map, data_non_obj.as_ref());
    let strict_issues = validate_data_for_tier(&tier, &raw_view);
    let mut all_notes: Vec<String> = Vec::new();
    for n in notes.into_iter().chain(strict_issues.into_iter()) {
        if !all_notes.contains(&n) {
            all_notes.push(n);
        }
    }
    let format_repaired = !all_notes.is_empty();
    all_notes.truncate(5);
    meta.insert("format_repaired".into(), Value::Bool(format_repaired));
    if format_repaired {
        meta.insert("format_notes".into(), Value::Array(all_notes.into_iter().map(Value::String).collect()));
    } else {
        meta.remove("format_notes");
    }

    Ok(NormalizedWrite {
        tier,
        scope,
        content: content_out,
        data: data_out,
        metadata: meta,
        supersedes,
        auto_supersede,
        owner: owner_out,
        key: key_out,
        conversation_id: conv_out,
        expires_epoch_s: expires_epoch,
    })
}

fn round_id_from(r: Option<&Value>) -> Value {
    match r {
        Some(Value::String(s)) if !s.trim().is_empty() => Value::String(s.trim().to_string()),
        Some(Value::Number(n)) => Value::String(n.to_string()),
        _ => Value::Null,
    }
}

fn build_raw_check_value(
    tier: &str,
    req: &WriteRequest,
    data_map: Option<&Map<String, Value>>,
    non_obj: Option<&Value>,
) -> Value {
    if let Some(dm) = data_map {
        return Value::Object(dm.clone());
    }
    if let Some(n) = non_obj {
        return n.clone();
    }
    // Synthesize from top-level + metadata to check what the caller provided.
    let mut m = req.metadata.clone();
    match tier {
        "preferences" => {
            if let Some(k) = &req.key {
                m.insert("key".into(), json!(k));
            }
            if let Some(v) = &req.value {
                m.insert("value".into(), v.clone());
            }
        }
        "semantic" => {
            m.insert("text".into(), json!(req.content));
            for f in ["occurred_at", "valid_from", "valid_until"] {
                let v = match f {
                    "occurred_at" => &req.occurred_at,
                    "valid_from" => &req.valid_from,
                    _ => &req.valid_until,
                };
                if let Some(val) = v {
                    m.insert(f.into(), val.clone());
                }
            }
        }
        _ => {
            m.insert("summary".into(), json!(req.content));
            if let Some(cid) = &req.conversation_id {
                m.insert("conversation_id".into(), json!(cid));
            }
        }
    }
    Value::Object(m)
}

/// Strict target-schema diagnostics: returns list of non-conformance issues (never rejects).
/// Nullable fields that are `null` or omitted are valid (no issues reported).
pub fn validate_data_for_tier(tier: &str, data: &Value) -> Vec<String> {
    let mut issues = Vec::new();
    let t = tier.trim().to_ascii_lowercase();
    if !is_canonical_tier(&t) {
        issues.push(format!("Unsupported tier '{t}'"));
        return issues;
    }
    let Some(obj) = data.as_object() else {
        issues.push("data is not a JSON object".into());
        return issues;
    };
    match t.as_str() {
        "preferences" => {
            if obj.get("key").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty() {
                issues.push("key missing or empty".into());
            }
            if let Some(want) = obj.get("type").and_then(Value::as_str) {
                let actual = obj.get("value").map(value_type_name).unwrap_or("null");
                if want != actual {
                    issues.push(format!("type '{want}' does not match value type '{actual}'"));
                }
            } else if obj.contains_key("type") && !obj.get("type").is_none_or(Value::is_null) {
                issues.push("type not a string".into());
            }
        }
        "semantic" => {
            if obj.get("text").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty() {
                issues.push("text missing or blank".into());
            }
            if let Some(cat) = obj.get("category").filter(|v| !v.is_null()) {
                let valid = cat.as_str().map(|s| SEMANTIC_CATEGORIES.contains(&s)).unwrap_or(false);
                if !valid {
                    issues.push(format!("category {cat} not in fact|decision|constraint|contract"));
                }
            }
            if let Some(tags) = obj.get("tags").filter(|v| !v.is_null()) {
                let ok = tags.as_array().map(|a| a.len() <= 20 && a.iter().all(|x| x.is_string())).unwrap_or(false);
                if !ok {
                    issues.push("tags not an array of <=20 strings".into());
                }
            }
            if let Some(imp) = obj.get("importance").filter(|v| !v.is_null()) {
                let ok = imp.as_f64().map(|f| (0.0..=1.0).contains(&f)).unwrap_or(false);
                if !ok {
                    issues.push("importance not a number in 0.0..=1.0".into());
                }
            }
            if let Some(iss) = relationship_issues(obj.get("relationship")) {
                issues.push(iss);
            }
        }
        _ => {
            if obj.get("summary").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty()
                && obj.get("content").and_then(Value::as_str).map(str::trim).unwrap_or("").is_empty()
            {
                issues.push("summary/content missing or blank".into());
            }
            if let Some(kp) = obj.get("key_points").filter(|v| !v.is_null()) {
                let ok = kp.as_array().map(|a| a.iter().all(|x| x.is_string())).unwrap_or(false);
                if !ok {
                    issues.push("key_points not an array of strings".into());
                }
            }
            if let Some(iss) = relationship_issues(obj.get("relationship")) {
                issues.push(iss);
            }
        }
    }
    // Shared timestamp fields check (data-level only).
    for tf in ["occurred_at", "occurred_from", "occurred_to", "valid_from", "valid_until", "expires_at"] {
        if let Some(v) = obj.get(tf).filter(|v| !v.is_null()) {
            if parse_timestamp_value(v).is_none() {
                issues.push(format!("{tf} not valid ISO 8601 timestamp"));
            }
        }
    }
    if let (Some((_, f)), Some((_, u))) = (
        obj.get("valid_from").and_then(parse_timestamp_value),
        obj.get("valid_until").and_then(parse_timestamp_value),
    ) {
        if f >= u {
            issues.push("valid_from >= valid_until".into());
        }
    }
    if let (Some((_, f)), Some((_, u))) = (
        obj.get("occurred_from").and_then(parse_timestamp_value),
        obj.get("occurred_to").and_then(parse_timestamp_value),
    ) {
        if f > u {
            issues.push("occurred_from > occurred_to".into());
        }
    }
    if let (Some(cf), Some(ct)) = (
        obj.get("covers_from_turn").and_then(Value::as_i64),
        obj.get("covers_to_turn").and_then(Value::as_i64),
    ) {
        if ct < cf {
            issues.push("covers_to_turn < covers_from_turn".into());
        }
    }
    issues
}

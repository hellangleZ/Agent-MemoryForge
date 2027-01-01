use once_cell::sync::Lazy;
use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

static WS_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"\s+").unwrap());
static FAV_EN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bmy\s+favorite\s+language\s+is\s+([^.\n]+)").unwrap());
static FAV_ZH_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"我\s*最\s*喜\s*欢\s*的\s*语\s*言\s*是\s*([^。\n]+)").unwrap());
static CALL_ME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:call\s+me|you\s+can\s+call\s+me)\s+([A-Za-z0-9_\- ]{2,40})\b").unwrap()
});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PreferenceCandidate {
    pub key: String,
    pub value: Value,
    pub source: String,
    pub confidence: f64,
}

fn norm(s: &str) -> String {
    WS_RE.replace_all(s.trim(), " ").to_string()
}

/// Exact Python `preference_extractor.extract_preferences_rule_based`:
/// 3 deterministic regex rules, no forced LLM call.
pub fn extract_preferences_rule_based(text: &str) -> Vec<PreferenceCandidate> {
    let t = norm(text);
    let mut candidates = Vec::new();
    if let Some(c) = FAV_EN_RE.captures(&t) {
        candidates.push(PreferenceCandidate {
            key: "favorite_language".into(),
            value: Value::String(norm(&c[1])),
            source: "rule".into(),
            confidence: 0.85,
        });
    }
    if let Some(c) = FAV_ZH_RE.captures(&t) {
        candidates.push(PreferenceCandidate {
            key: "favorite_language".into(),
            value: Value::String(norm(&c[1])),
            source: "rule".into(),
            confidence: 0.85,
        });
    }
    if let Some(c) = CALL_ME_RE.captures(&t) {
        candidates.push(PreferenceCandidate {
            key: "preferred_name".into(),
            value: Value::String(norm(&c[1])),
            source: "rule".into(),
            confidence: 0.8,
        });
    }
    candidates
}

pub const PREFERENCE_CONFIRM_YES_MESSAGE: &str = "好的，我已记住你的偏好。";
pub const PREFERENCE_CONFIRM_YES_EMPTY_MESSAGE: &str = "好的，但这次没有可保存的偏好项。";
pub const PREFERENCE_CONFIRM_NO_MESSAGE: &str = "好的，我不会保存这条偏好。";

// ---------------------------------------------------------------------------
// key_mapping.py parity
// ---------------------------------------------------------------------------

fn default_key_mappings() -> BTreeMap<String, String> {
    [
        ("管理风格", "work_decision_making_style"),
        ("沟通风格", "communication_style"),
        ("会议风格", "meeting_time_preference"),
        ("风险管理", "risk_management"),
        ("工作风格", "work_decision_making_style"),
        ("决策风格", "work_decision_making_style"),
        ("management_style", "work_decision_making_style"),
        ("communication_style", "communication_style"),
        ("meeting_style", "meeting_time_preference"),
        ("meeting_preference", "meeting_time_preference"),
        ("risk_management", "risk_management"),
        ("risk_management_style", "risk_management"),
        ("decision_making", "work_decision_making_style"),
        ("work_style", "work_decision_making_style"),
        ("leadership_style", "work_decision_making_style"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v.to_string()))
    .collect()
}

fn key_mapping_store() -> &'static Mutex<BTreeMap<String, String>> {
    static STORE: once_cell::sync::Lazy<Mutex<BTreeMap<String, String>>> =
        once_cell::sync::Lazy::new(|| Mutex::new(default_key_mappings()));
    &STORE
}

/// Python `key_mapping.resolve_key(user_key)`.
pub fn resolve_key(user_key: &str) -> String {
    key_mapping_store()
        .lock()
        .get(user_key)
        .cloned()
        .unwrap_or_else(|| user_key.to_string())
}

pub fn resolve_preference_key(user_key: &str) -> String {
    resolve_key(user_key)
}

pub fn add_mapping(user_key: &str, db_key: &str) {
    key_mapping_store()
        .lock()
        .insert(user_key.to_string(), db_key.to_string());
}

pub fn get_all_mappings() -> BTreeMap<String, String> {
    key_mapping_store().lock().clone()
}

// ---------------------------------------------------------------------------
// Two-stage LLM preference extraction & validation (M-18)
// ---------------------------------------------------------------------------

fn parse_json_object_fallback(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end > start {
        serde_json::from_str::<Value>(&trimmed[start..=end]).ok()
    } else {
        None
    }
}

fn py_list_repr(items: &[String]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|s| format!("'{}'", s.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect();
    format!("[{}]", parts.join(", "))
}

/// Python `extract_preferences_llm`.
///
/// `llm_call_fn` takes OpenAI-style messages (`[{"role": "user", "content": ...}]`)
/// and returns the raw response text (or `output_text`).
pub fn extract_preferences_llm<F>(
    llm_call_fn: &F,
    text: &str,
    allowed_keys: &[String],
) -> anyhow::Result<Vec<PreferenceCandidate>>
where
    F: Fn(&[Value]) -> anyhow::Result<String> + ?Sized,
{
    let allow_set: std::collections::BTreeSet<String> = allowed_keys
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let allow: Vec<String> = allow_set.iter().cloned().collect();
    let prompt = format!(
        "Extract user preferences from the given message. Return ONLY valid JSON with this exact schema: {{\"items\":[{{\"key\":...,\"value\":...,\"confidence\":0.0-1.0}}]}} Allowed keys: {}. If none, return {{\"items\":[]}}.\n\nMessage: {text}",
        py_list_repr(&allow)
    );
    let messages = vec![json!({"role": "user", "content": prompt})];
    let raw = llm_call_fn(&messages)?;
    let Some(data) = parse_json_object_fallback(&raw) else {
        return Ok(Vec::new());
    };
    let Some(items) = data.get("items").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut candidates = Vec::new();
    for it in items {
        let Some(obj) = it.as_object() else { continue };
        let Some(key) = obj.get("key").and_then(Value::as_str) else {
            continue;
        };
        if !allow_set.contains(key) {
            continue;
        }
        let conf_f = match obj.get("confidence") {
            Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
            Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(0.0),
            _ => 0.0,
        };
        candidates.push(PreferenceCandidate {
            key: key.to_string(),
            value: obj.get("value").cloned().unwrap_or(Value::Null),
            source: "llm".into(),
            confidence: conf_f.clamp(0.0, 1.0),
        });
    }
    Ok(candidates)
}

/// Python `validate_preference_llm`: `accept is True` and `confidence >= min_confidence`.
pub fn validate_preference_llm<F>(
    llm_call_fn: &F,
    key: &str,
    value: &Value,
    text: &str,
    min_confidence: f64,
) -> bool
where
    F: Fn(&[Value]) -> anyhow::Result<String> + ?Sized,
{
    let prompt = format!(
        "Decide whether the message explicitly states the given user preference. Return ONLY valid JSON: {{\"accept\": true/false, \"confidence\": 0.0-1.0}}.\n\nPreference key: {key}\nPreference value: {}\n\nMessage: {text}",
        crate::util::py_str(Some(value))
    );
    let messages = vec![json!({"role": "user", "content": prompt})];
    let Ok(raw) = llm_call_fn(&messages) else {
        return false;
    };
    let Some(data) = parse_json_object_fallback(&raw) else {
        return false;
    };
    let Some(obj) = data.as_object() else {
        return false;
    };
    if obj.get("accept").and_then(Value::as_bool) != Some(true) {
        return false;
    }
    let conf = match obj.get("confidence") {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match conf {
        Some(c) => c >= min_confidence,
        None => false,
    }
}

/// Python `two_stage_preferences`:
/// 1. rule-based extraction; 2. LLM extraction when no rule hit and enabled;
/// 3. mandatory LLM validation gate per candidate.
pub fn two_stage_preferences<F>(
    user_text: &str,
    llm_call_fn: &F,
    allowed_keys: &[String],
    extract_llm_when_no_rule: bool,
    min_validation_confidence: f64,
) -> anyhow::Result<Vec<PreferenceCandidate>>
where
    F: Fn(&[Value]) -> anyhow::Result<String> + ?Sized,
{
    let mut candidates = extract_preferences_rule_based(user_text);
    if candidates.is_empty() && extract_llm_when_no_rule {
        candidates = extract_preferences_llm(llm_call_fn, user_text, allowed_keys)?;
    }
    let allow_set: HashSet<&str> = allowed_keys.iter().map(String::as_str).collect();
    let mut accepted = Vec::new();
    for c in candidates {
        // LLM-extracted candidates are already filtered by allowed_keys; rule hits
        // are validated directly like Python.
        if !allow_set.is_empty() && c.source == "llm" && !allow_set.contains(c.key.as_str()) {
            continue;
        }
        if validate_preference_llm(
            llm_call_fn,
            &c.key,
            &c.value,
            user_text,
            min_validation_confidence,
        ) {
            accepted.push(c);
        }
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn rule_extract_favorite_language_en() {
        let out = extract_preferences_rule_based("My favorite language is Python.");
        assert!(out
            .iter()
            .any(|c| c.key == "favorite_language"
                && c.value.as_str().unwrap_or("").contains("Python")));
    }

    #[test]
    fn rule_extract_chinese_and_call_me() {
        let zh = extract_preferences_rule_based("我最喜欢的语言是 Rust。");
        assert!(zh
            .iter()
            .any(|c| c.key == "favorite_language" && c.value == "Rust"));
        let name = extract_preferences_rule_based("You can call me Kevin");
        assert!(name
            .iter()
            .any(|c| c.key == "preferred_name" && c.value == "Kevin"));
    }

    #[test]
    fn two_stage_requires_llm_validation_reject() {
        let llm_call = |_messages: &[Value]| -> anyhow::Result<String> {
            Ok(r#"{"accept": false, "confidence": 0.1}"#.to_string())
        };
        let prefs = two_stage_preferences(
            "My favorite language is Python.",
            &llm_call,
            &strings(&["favorite_language"]),
            false,
            0.7,
        )
        .unwrap();
        assert!(prefs.is_empty());
    }

    #[test]
    fn two_stage_accepts_when_llm_confirms_high_confidence() {
        let calls = RefCell::new(Vec::<String>::new());
        let llm_call = |messages: &[Value]| -> anyhow::Result<String> {
            let prompt = messages[0]["content"].as_str().unwrap_or("").to_string();
            calls.borrow_mut().push(prompt);
            Ok("Here is my decision:\n{\"accept\": true, \"confidence\": 0.95}".to_string())
        };
        let prefs = two_stage_preferences(
            "My favorite language is Python.",
            &llm_call,
            &strings(&["favorite_language"]),
            false,
            0.7,
        )
        .unwrap();
        assert_eq!(prefs.len(), 1);
        assert_eq!(prefs[0].key, "favorite_language");
        assert_eq!(
            calls.borrow().len(),
            1,
            "rule hit should skip LLM extraction"
        );
    }

    #[test]
    fn two_stage_falls_back_to_llm_extraction_then_validates() {
        let llm_call = |messages: &[Value]| -> anyhow::Result<String> {
            let prompt = messages[0]["content"].as_str().unwrap_or("");
            if prompt.starts_with("Extract user preferences") {
                Ok(r#"{"items":[{"key":"response_style","value":"concise","confidence":1.5},{"key":"unknown_key","value":"x","confidence":0.8}]}"#.into())
            } else {
                Ok(r#"{"accept": true, "confidence": 0.8}"#.into())
            }
        };
        let prefs = two_stage_preferences(
            "Keep it short please",
            &llm_call,
            &strings(&["response_style"]),
            true,
            0.7,
        )
        .unwrap();
        assert_eq!(prefs.len(), 1);
        assert_eq!(prefs[0].key, "response_style");
        assert_eq!(prefs[0].source, "llm");
        assert!(
            (prefs[0].confidence - 1.0).abs() < 1e-9,
            "confidence clamped to 1.0"
        );
    }

    #[test]
    fn extract_preferences_llm_handles_garbage_and_allowed_keys() {
        let ok = extract_preferences_llm(
            &|_: &[Value]| Ok("prefix {\"items\":[]} suffix".to_string()),
            "hi",
            &strings(&["a"]),
        )
        .unwrap();
        assert!(ok.is_empty());
        let garbage = extract_preferences_llm(
            &|_: &[Value]| Ok("no json at all".to_string()),
            "hi",
            &strings(&["a"]),
        )
        .unwrap();
        assert!(garbage.is_empty());
        let non_list = extract_preferences_llm(
            &|_: &[Value]| Ok(r#"{"items":"nope"}"#.to_string()),
            "hi",
            &strings(&["a"]),
        )
        .unwrap();
        assert!(non_list.is_empty());
    }

    #[test]
    fn validate_preference_llm_threshold_and_strict_accept() {
        assert!(validate_preference_llm(
            &|_: &[Value]| Ok(r#"{"accept": true, "confidence": 0.7}"#.into()),
            "k",
            &json!("v"),
            "t",
            0.7,
        ));
        assert!(!validate_preference_llm(
            &|_: &[Value]| Ok(r#"{"accept": true, "confidence": 0.69}"#.into()),
            "k",
            &json!("v"),
            "t",
            0.7,
        ));
        assert!(!validate_preference_llm(
            &|_: &[Value]| Ok(r#"{"accept": 1, "confidence": 0.99}"#.into()),
            "k",
            &json!("v"),
            "t",
            0.7,
        ));
        assert!(!validate_preference_llm(
            &|_: &[Value]| Ok("garbage".into()),
            "k",
            &json!("v"),
            "t",
            0.7,
        ));
    }

    #[test]
    fn key_mapping_chinese_english_unknown_and_add() {
        assert_eq!(resolve_key("管理风格"), "work_decision_making_style");
        assert_eq!(resolve_key("沟通风格"), "communication_style");
        assert_eq!(resolve_key("会议风格"), "meeting_time_preference");
        assert_eq!(resolve_key("风险管理"), "risk_management");
        assert_eq!(
            resolve_key("management_style"),
            "work_decision_making_style"
        );
        assert_eq!(resolve_key("meeting_style"), "meeting_time_preference");
        assert_eq!(resolve_key("unknown_key"), "unknown_key");
        assert_eq!(resolve_key("random"), "random");

        add_mapping("test_key_w3", "db_test_key_w3");
        assert_eq!(resolve_key("test_key_w3"), "db_test_key_w3");
        let m1 = get_all_mappings();
        assert!(m1.contains_key("管理风格"));
        assert!(m1.contains_key("management_style"));
        let mut m_copy = m1.clone();
        m_copy.insert("new_key".into(), "new_value".into());
        assert!(!get_all_mappings().contains_key("new_key"));
    }
}

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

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

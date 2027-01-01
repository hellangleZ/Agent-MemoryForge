use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

static FAV_EN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)\bmy\s+favorite\s+language\s+is\s+(?P<val>[^.\n]+)").unwrap());
static FAV_ZH_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"我\s*最\s*喜\s*欢\s*的\s*语\s*言\s*是\s*(?P<val>[^。\n]+)").unwrap());
static CALL_ME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)\b(?:call\s+me|you\s+can\s+call\s+me)\s+(?P<val>[A-Za-z0-9_\- ]{2,40})\b")
        .unwrap()
});

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PreferenceCandidate {
    pub key: String,
    pub value: Value,
    pub source: String,
    pub confidence: f64,
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn extract_preferences_rule_based(text: &str) -> Vec<PreferenceCandidate> {
    let t = norm(text);
    let mut out = Vec::new();
    if let Some(c) = FAV_EN_RE.captures(&t).and_then(|c| c.name("val")) {
        out.push(PreferenceCandidate {
            key: "favorite_language".into(),
            value: Value::String(norm(c.as_str())),
            source: "rule".into(),
            confidence: 0.85,
        });
    }
    if let Some(c) = FAV_ZH_RE.captures(&t).and_then(|c| c.name("val")) {
        out.push(PreferenceCandidate {
            key: "favorite_language".into(),
            value: Value::String(norm(c.as_str())),
            source: "rule".into(),
            confidence: 0.85,
        });
    }
    if let Some(c) = CALL_ME_RE.captures(&t).and_then(|c| c.name("val")) {
        out.push(PreferenceCandidate {
            key: "preferred_name".into(),
            value: Value::String(norm(c.as_str())),
            source: "rule".into(),
            confidence: 0.8,
        });
    }
    out
}

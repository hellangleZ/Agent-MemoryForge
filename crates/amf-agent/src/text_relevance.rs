//! Self-contained `TextProcessor` keyword/relevance overlap helpers matching
//! `agent_memory_lib/text_processing.py` (without depending on unmerged W2 modules).

use once_cell::sync::Lazy;
use regex::Regex;
use std::collections::{HashMap, HashSet};

pub const DEFAULT_STOPWORDS: &[&str] = &[
    "的", "了", "在", "是", "我", "有", "和", "就", "不", "人", "都", "一", "一个", "上", "也",
    "很", "到", "说", "要", "去", "你", "会", "着", "没有", "看", "好", "自己", "这", "the", "a",
    "an", "and", "or", "but", "in", "on", "at", "to", "for", "of", "with", "by", "from", "up",
    "about", "into", "over", "after",
];

fn is_stopword(word: &str) -> bool {
    let lower = word.to_lowercase();
    DEFAULT_STOPWORDS.contains(&lower.as_str())
}

static SEGMENT_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[\u{4e00}-\u{9fff}]+|[A-Za-z]+|\d+").unwrap());

fn is_cjk_run(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

/// Python `_simple_segment(text)`.
pub fn simple_segment(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for part in SEGMENT_RE.find_iter(text).map(|m| m.as_str()) {
        if part.is_empty() || part.chars().all(char::is_whitespace) {
            continue;
        }
        out.push(part.to_string());
        let chars: Vec<char> = part.chars().collect();
        if is_cjk_run(part) && chars.len() >= 2 {
            for i in 0..(chars.len() - 1) {
                out.push(chars[i..i + 2].iter().collect());
            }
        }
    }
    out
}

/// Python `TextProcessor.segment_text` fallback (stopword + whitespace filter).
pub fn segment_text(text: &str) -> Vec<String> {
    simple_segment(text)
        .into_iter()
        .filter(|w| !w.trim().is_empty() && !is_stopword(w))
        .collect()
}

/// Python `TextProcessor.extract_keywords` fallback: frequency over non-stopword words with `len > 1`.
pub fn extract_keywords(text: &str, top_k: usize) -> Vec<String> {
    if top_k == 0 || text.trim().chars().count() < 2 {
        return Vec::new();
    }
    let words: Vec<String> = segment_text(text)
        .into_iter()
        .filter(|w| w.chars().count() > 1 && !is_stopword(w))
        .collect();
    let mut counts: HashMap<String, usize> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for w in words {
        if !counts.contains_key(&w) {
            order.push(w.clone());
        }
        *counts.entry(w).or_insert(0) += 1;
    }
    order.sort_by(|a, b| {
        let ca = counts.get(a).copied().unwrap_or(0);
        let cb = counts.get(b).copied().unwrap_or(0);
        cb.cmp(&ca)
    });
    order.into_iter().take(top_k).collect()
}

/// Python `TextProcessor.calculate_relevance` with `method="overlap"`.
pub fn calculate_relevance(text: &str, keywords: &[String]) -> f64 {
    if text.is_empty() || keywords.is_empty() {
        return 0.0;
    }
    let words: HashSet<String> = segment_text(text)
        .into_iter()
        .filter(|w| w.chars().count() > 1 && !is_stopword(w))
        .collect();
    if words.is_empty() {
        return 0.0;
    }
    let matched = keywords
        .iter()
        .filter(|kw| {
            words
                .iter()
                .any(|w| w.contains(kw.as_str()) || kw.contains(w.as_str()))
        })
        .count();
    matched as f64 / keywords.len() as f64
}

pub fn estimate_tokens(text: &str) -> i64 {
    amf_store::estimate_tokens(text)
}

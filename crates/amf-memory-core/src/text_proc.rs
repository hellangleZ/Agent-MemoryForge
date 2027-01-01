#![allow(dead_code)]

use regex::Regex;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

pub const DEFAULT_STOPWORDS: [&str; 48] = [
    "的", "了", "在", "是", "我", "有", "和", "就", "不", "人", "都", "一", "一个", "上", "也",
    "很", "到", "说", "要", "去", "你", "会", "着", "没有", "看", "好", "自己", "这", "the", "a",
    "an", "and", "or", "but", "in", "on", "at", "to", "for", "of", "with", "by", "from", "up",
    "about", "into", "over", "after",
];

fn stopword_set() -> &'static HashSet<String> {
    static SET: OnceLock<HashSet<String>> = OnceLock::new();
    SET.get_or_init(|| DEFAULT_STOPWORDS.iter().map(|s| s.to_string()).collect())
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).unwrap()
}

fn part_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| re(r"[\u{4e00}-\u{9fff}]+|[A-Za-z]+|\d+"))
}

fn cjk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| re(r"^[\u{4e00}-\u{9fff}]+$"))
}

pub fn simple_segment(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for m in part_re().find_iter(text) {
        let part = m.as_str();
        if part.is_empty() || part.chars().all(char::is_whitespace) {
            continue;
        }
        out.push(part.to_string());
        if cjk_re().is_match(part) {
            let chars: Vec<char> = part.chars().collect();
            if chars.len() >= 2 {
                for w in chars.windows(2) {
                    out.push(w.iter().collect());
                }
            }
        }
    }
    out
}

pub struct TextProcessor {
    stopwords: HashSet<String>,
}

impl Default for TextProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl TextProcessor {
    pub fn new() -> Self {
        Self {
            stopwords: stopword_set().clone(),
        }
    }

    pub fn with_stopwords(stopwords: HashSet<String>) -> Self {
        Self { stopwords }
    }

    pub fn estimate_tokens(text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        let chinese_chars = text
            .chars()
            .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
            .count();
        static EN_RE: OnceLock<Regex> = OnceLock::new();
        let en_re = EN_RE.get_or_init(|| re(r"\b[A-Za-z]+\b"));
        let english_words = en_re.find_iter(text).count();
        chinese_chars + (english_words as f64 * 1.3) as usize
    }

    pub fn segment_text(&self, text: &str) -> Vec<String> {
        simple_segment(text)
            .into_iter()
            .filter(|w| !w.trim().is_empty() && !self.stopwords.contains(&w.to_lowercase()))
            .collect()
    }

    pub fn extract_keywords(&self, text: &str, top_k: usize) -> Vec<String> {
        self.extract_keywords_with_method(text, top_k, "tfidf")
    }

    pub fn extract_keywords_with_method(
        &self,
        text: &str,
        top_k: usize,
        _method: &str,
    ) -> Vec<String> {
        if text.is_empty() || text.trim().chars().count() < 2 || top_k == 0 {
            return Vec::new();
        }
        let words: Vec<String> = self
            .segment_text(text)
            .into_iter()
            .filter(|w| !self.stopwords.contains(&w.to_lowercase()) && w.chars().count() > 1)
            .collect();
        // Python Counter.most_common preserves insertion order for ties.
        let mut counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for (idx, w) in words.into_iter().enumerate() {
            let entry = counts.entry(w).or_insert((0, idx));
            entry.0 += 1;
        }
        let mut ranked: Vec<(String, usize, usize)> = counts
            .into_iter()
            .map(|(w, (cnt, first))| (w, cnt, first))
            .collect();
        ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
        ranked.into_iter().take(top_k).map(|(w, _, _)| w).collect()
    }

    pub fn calculate_relevance(&self, text: &str, keywords: &[String]) -> f64 {
        self.calculate_relevance_with_method(text, keywords, "overlap")
    }

    pub fn calculate_relevance_with_method(
        &self,
        text: &str,
        keywords: &[String],
        method: &str,
    ) -> f64 {
        if text.is_empty() || keywords.is_empty() {
            return 0.0;
        }
        let words: HashSet<String> = self
            .segment_text(text)
            .into_iter()
            .filter(|w| !self.stopwords.contains(&w.to_lowercase()) && w.chars().count() > 1)
            .collect();
        match method {
            "frequency" => {
                let total_freq = words.len();
                if total_freq == 0 {
                    return 0.0;
                }
                let keyword_freq = keywords
                    .iter()
                    .filter(|kw| words.contains(kw.as_str()))
                    .count();
                ((keyword_freq as f64) / (total_freq as f64)).min(1.0)
            }
            _ => {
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
        }
    }

    pub fn extract_entities(&self, text: &str) -> Map<String, Value> {
        static NUM_RE: OnceLock<Regex> = OnceLock::new();
        static EMAIL_RE: OnceLock<Regex> = OnceLock::new();
        static URL_RE: OnceLock<Regex> = OnceLock::new();
        static DATE_RE: OnceLock<Regex> = OnceLock::new();
        let num_re = NUM_RE.get_or_init(|| re(r"\d+\.?\d*"));
        let email_re =
            EMAIL_RE.get_or_init(|| re(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}"));
        let url_re = URL_RE.get_or_init(|| {
            re(r"http[s]?://(?:[a-zA-Z]|[0-9]|[$\-_@.&+]|[!*\\(\),]|(?:%[0-9a-fA-F][0-9a-fA-F]))+")
        });
        let date_re = DATE_RE.get_or_init(|| re(r"\d{4}[-/年]\d{1,2}[-/月]\d{1,2}[日]?"));
        let collect = |r: &Regex| -> Value {
            Value::Array(
                r.find_iter(text)
                    .map(|m| Value::String(m.as_str().to_string()))
                    .collect(),
            )
        };
        let mut map = Map::new();
        map.insert("numbers".into(), collect(num_re));
        map.insert("emails".into(), collect(email_re));
        map.insert("urls".into(), collect(url_re));
        map.insert("dates".into(), collect(date_re));
        map
    }

    pub fn summarize_text(&self, text: &str, max_sentences: usize) -> String {
        if text.is_empty() {
            return String::new();
        }
        static SPLIT_RE: OnceLock<Regex> = OnceLock::new();
        let re = SPLIT_RE.get_or_init(|| re(r"[。！？.!?]+"));
        let selected: Vec<&str> = re
            .split(text)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(max_sentences)
            .collect();
        if selected.is_empty() {
            String::new()
        } else {
            format!("{}。", selected.join("。"))
        }
    }
}

pub fn estimate_tokens(text: &str) -> usize {
    TextProcessor::estimate_tokens(text)
}

pub fn extract_keywords(text: &str, top_k: usize) -> Vec<String> {
    TextProcessor::new().extract_keywords(text, top_k)
}

pub fn calculate_relevance(text: &str, keywords: &[String]) -> f64 {
    TextProcessor::new().calculate_relevance(text, keywords)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_cases() {
        assert_eq!(TextProcessor::estimate_tokens(""), 0);
        assert_eq!(TextProcessor::estimate_tokens("   "), 0);
        assert_eq!(TextProcessor::estimate_tokens("Hello world"), 2);
        assert_eq!(TextProcessor::estimate_tokens("你好世界"), 4);
        assert_eq!(TextProcessor::estimate_tokens("Hello 你好 World 世界"), 6);
        let text = "Hello world, this is a test";
        assert!(TextProcessor::estimate_tokens(text) < text.chars().count());
    }

    #[test]
    fn keywords_and_stopwords() {
        let p = TextProcessor::new();
        assert!(p.extract_keywords("", 5).is_empty());
        let kws = p.extract_keywords("项目管理需要协调团队和资源", 5);
        assert!(!kws.is_empty());
        let kws2 = p.extract_keywords("这是一个很好的项目，我们需要管理好团队", 5);
        assert!(!kws2.iter().any(|k| k == "的" || k == "是"));
    }

    #[test]
    fn relevance_overlap_and_empty() {
        let p = TextProcessor::new();
        assert_eq!(p.calculate_relevance("", &["test".to_string()]), 0.0);
        assert_eq!(p.calculate_relevance("test", &[]), 0.0);
        assert_eq!(
            p.calculate_relevance("项目管理很重要", &["项目管理".to_string()]),
            1.0
        );
        assert_eq!(
            p.calculate_relevance(
                "这个项目关于软件开发",
                &["烹饪".to_string(), "美食".to_string()]
            ),
            0.0
        );
    }

    #[test]
    fn segment_summarize_entities() {
        let p = TextProcessor::new();
        let words = p.segment_text("项目管理很重要");
        assert!(!words.is_empty());
        assert!(words
            .iter()
            .any(|w| w.contains("项目") || w.contains("管理")));
        let summary = p.summarize_text(
            "这是第一句话。这是第二句话。这是第三句话。这是第四句话。",
            2,
        );
        assert_eq!(summary, "这是第一句话。这是第二句话。");
        let entities =
            p.extract_entities("联系电话12345678901，邮箱test@example.com，访问http://example.com");
        assert!(!entities["numbers"].as_array().unwrap().is_empty());
        assert_eq!(entities["emails"], serde_json::json!(["test@example.com"]));
        assert_eq!(entities["urls"], serde_json::json!(["http://example.com"]));
    }
}

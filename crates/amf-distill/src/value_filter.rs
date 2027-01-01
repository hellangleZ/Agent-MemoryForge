use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::time::Instant;

const CACHE_MAX_SIZE: usize = 1000;
const CACHE_TTL_SECS: u64 = 3600;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationItem {
    pub content: String,
    pub role: String,
    #[serde(default = "default_now")]
    pub timestamp: f64,
    #[serde(default = "default_user")]
    pub user_id: String,
    #[serde(default)]
    pub context: Option<Value>,
}

fn default_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn default_user() -> String {
    "unknown".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterResult {
    pub memory_level: i64,
    pub confidence: f64,
    pub reasoning: String,
    pub processing_time: f64,
    pub filter_stage: String,
}

struct CacheEntry {
    result: FilterResult,
    at: Instant,
}

/// Port of `conversation_value_filter.py` (`ConversationValueFilter`).
///
/// Level 1 matches the 8 garbage quick rules; Level 2 calls the LLM with `simple=true` and
/// accepts any non-empty dict result (Python `if llm_result: return llm_result`) or falls back
/// to keyword scoring; Level 3 runs only when Level 2 yields nothing.
pub struct ConversationValueFilter {
    cache: HashMap<u64, CacheEntry>,
    // `(regex, label, is_weather_rule)` in exact Python `garbage_patterns` order.
    level1_rules: Vec<(Option<regex::Regex>, &'static str, bool)>,
    stats_total: usize,
    stats_l1: usize,
    stats_l2: usize,
    stats_l3: i64,
    processing_times: Vec<f64>,
    cache_hits: usize,
    /// Equivalent to monkeypatching `_level2_keyword_scoring` to return `None` in tests.
    pub disable_level2: bool,
}

fn short_hash(s: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(s.as_bytes());
    u64::from_le_bytes(d[..8].try_into().unwrap_or([0; 8]))
}

/// Mirrors Python `(天气|吃饭了吗|在吗|忙吗)(?!.*工作)` on trimmed content: some occurrence
/// of a weather keyword has no `"工作"` after it.
fn weather_chatter_match(content: &str) -> bool {
    for kw in ["天气", "吃饭了吗", "在吗", "忙吗"] {
        let mut start = 0;
        while let Some(pos) = content[start..].find(kw) {
            let after = start + pos + kw.len();
            if !content[after..].contains("工作") {
                return true;
            }
            start = after;
        }
    }
    false
}

impl Default for ConversationValueFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationValueFilter {
    pub fn new() -> Self {
        // Order and label strings match Python `garbage_patterns` (matched with `re.IGNORECASE`).
        let raw: [(Option<&str>, &'static str); 8] = [
            (
                Some(r"(?i)^(哈{2,}|呵{2,}|嘿{2,})"),
                r"^(哈{2,}|呵{2,}|嘿{2,})",
            ),
            (
                Some(r"(?i)^(嗯{1,3}|额{1,3}|呃{1,3})$"),
                r"^(嗯{1,3}|额{1,3}|呃{1,3})$",
            ),
            (
                Some(r"(?i)^(好的{1,2}|知道了|收到|明白了?)$"),
                r"^(好的{1,2}|知道了|收到|明白了?)$",
            ),
            (
                Some(r"(?i)^[!！。.，,、？?]{1,5}$"),
                r"^[!！。.，,、？?]{1,5}$",
            ),
            (
                Some(r"(?i)^(再见|拜拜|88|下次见)$"),
                r"^(再见|拜拜|88|下次见)$",
            ),
            (None, r"(天气|吃饭了吗|在吗|忙吗)(?!.*工作)"),
            (Some(r"(?i)^.{1,3}$"), r"^.{1,3}$"),
            (Some(r"(?i)^(谢谢|thank|thx)$"), r"^(谢谢|thank|thx)$"),
        ];
        let level1_rules = raw
            .into_iter()
            .map(|(pat, label)| match pat {
                Some(p) => (
                    Some(regex::Regex::new(p).expect("valid level1 regex")),
                    label,
                    false,
                ),
                None => (None, label, true),
            })
            .collect();
        Self {
            cache: HashMap::new(),
            level1_rules,
            stats_total: 0,
            stats_l1: 0,
            stats_l2: 0,
            stats_l3: 0,
            processing_times: Vec::new(),
            cache_hits: 0,
            disable_level2: false,
        }
    }

    fn level1_pattern_match(&self, content: &str) -> Option<&'static str> {
        let trimmed = content.trim();
        for (re, label, is_weather) in &self.level1_rules {
            let matched = if *is_weather {
                weather_chatter_match(trimmed)
            } else {
                re.as_ref().map(|r| r.is_match(trimmed)).unwrap_or(false)
            };
            if matched {
                return Some(label);
            }
        }
        None
    }

    pub fn level1_quick_filter(&self, content: &str) -> Option<i64> {
        self.level1_pattern_match(content).map(|_| 1)
    }

    fn keyword_scoring_detail(&self, content: &str) -> (i64, f64, String) {
        let lower = content.to_lowercase();
        let categories: [(&str, &[&str]); 4] = [
            (
                "preference",
                &["喜欢", "不喜欢", "偏好", "习惯", "倾向于", "更愿意"],
            ),
            (
                "procedural",
                &["流程", "步骤", "方法", "如何", "怎么", "操作"],
            ),
            (
                "semantic",
                &["概念", "原理", "理论", "分析", "思考", "观点"],
            ),
            (
                "temporal",
                &["会议", "时间", "日期", "安排", "计划", "项目"],
            ),
        ];
        let mut score = 0.0f64;
        let mut found: Vec<String> = Vec::new();
        for (cat_name, kws) in categories {
            for kw in kws {
                if lower.contains(kw) {
                    score += 0.3;
                    found.push(format!("('{kw}', '{cat_name}')"));
                }
            }
        }
        let level = if score >= 0.9 {
            4
        } else if score >= 0.6 {
            3
        } else if score >= 0.3 {
            2
        } else {
            1
        };
        let reasoning = format!(
            "关键词评分回退: {:.2}, 发现关键词: [{}]",
            score,
            found.join(", ")
        );
        (level, score.min(1.0), reasoning)
    }

    pub fn keyword_scoring_fallback(&self, content: &str) -> (i64, f64) {
        let (level, confidence, _) = self.keyword_scoring_detail(content);
        (level, confidence)
    }

    fn level2_keyword_scoring<F>(&self, item: &ConversationItem, llm: &mut F) -> Option<Value>
    where
        F: FnMut(&ConversationItem, bool) -> Option<Value>,
    {
        if self.disable_level2 {
            return None;
        }
        if let Some(Value::Object(map)) = llm(item, true) {
            // Python `_level2_keyword_scoring`: `if llm_result: return llm_result`.
            // Any non-empty dict is accepted as-is (including levels 4 and 5).
            if !map.is_empty() {
                return Some(Value::Object(map));
            }
        }
        let (level, confidence, reasoning) = self.keyword_scoring_detail(&item.content);
        Some(json!({"level": level, "confidence": confidence, "reasoning": reasoning}))
    }

    pub fn heuristic_analysis(&self, content: &str) -> (i64, f64, String) {
        if content.chars().count() < 10 {
            return (1, 0.8, "内容过短".into());
        }
        if content.contains('?') || content.contains('？') {
            if ["什么", "如何", "为什么", "怎么"]
                .iter()
                .any(|k| content.contains(k))
            {
                return (4, 0.6, "包含方法询问".into());
            }
            return (2, 0.5, "包含询问".into());
        }
        (2, 0.4, "启发式默认分类".into())
    }

    fn level3_llm_analysis<F>(&self, item: &ConversationItem, llm: &mut F) -> Value
    where
        F: FnMut(&ConversationItem, bool) -> Option<Value>,
    {
        if let Some(v @ Value::Object(_)) = llm(item, false) {
            if v.as_object().map(|m| !m.is_empty()).unwrap_or(false) {
                return v;
            }
        }
        let (level, confidence, reasoning) = self.heuristic_analysis(&item.content);
        json!({"level": level, "confidence": confidence, "reasoning": reasoning})
    }

    pub fn filter_conversation<F>(&mut self, item: &ConversationItem, mut llm: F) -> FilterResult
    where
        F: FnMut(&ConversationItem, bool) -> Option<Value>,
    {
        let key = short_hash(&item.content);
        if let Some(entry) = self.cache.get(&key) {
            if entry.at.elapsed() < std::time::Duration::from_secs(CACHE_TTL_SECS) {
                self.cache_hits += 1;
                return entry.result.clone();
            }
        }
        self.cache.remove(&key);
        self.stats_total += 1;
        let start = Instant::now();

        if let Some(pattern) = self.level1_pattern_match(&item.content) {
            self.stats_l1 += 1;
            let elapsed = start.elapsed().as_secs_f64();
            self.processing_times.push(elapsed);
            let out = FilterResult {
                memory_level: 1,
                confidence: 0.95,
                reasoning: format!("Level1快速规则匹配: 匹配模式: {pattern}"),
                processing_time: elapsed,
                filter_stage: "Level1_QuickRule".into(),
            };
            self.save_cache(key, &out);
            return out;
        }

        if let Some(l2) = self.level2_keyword_scoring(item, &mut llm) {
            self.stats_l2 += 1;
            let elapsed = start.elapsed().as_secs_f64();
            self.processing_times.push(elapsed);
            let empty_map = Map::new();
            let obj = l2.as_object().unwrap_or(&empty_map);
            let reasoning = obj
                .get("reasoning")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default();
            let out = FilterResult {
                memory_level: obj.get("level").and_then(|v| v.as_i64()).unwrap_or(3),
                confidence: obj
                    .get("confidence")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.7),
                reasoning: format!("Level2关键词评分: {reasoning}"),
                processing_time: elapsed,
                filter_stage: "Level2_KeywordScore".into(),
            };
            self.save_cache(key, &out);
            return out;
        }

        self.stats_l3 += 1;
        let l3 = self.level3_llm_analysis(item, &mut llm);
        let elapsed = start.elapsed().as_secs_f64();
        self.processing_times.push(elapsed);
        let empty_map = Map::new();
        let obj = l3.as_object().unwrap_or(&empty_map);
        let reasoning = obj
            .get("reasoning")
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .unwrap_or_default();
        let out = FilterResult {
            memory_level: obj.get("level").and_then(|v| v.as_i64()).unwrap_or(3),
            confidence: obj
                .get("confidence")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.5),
            reasoning: format!("Level3LLM分析: {reasoning}"),
            processing_time: elapsed,
            filter_stage: "Level3_LLMAnalysis".into(),
        };
        self.save_cache(key, &out);
        out
    }

    fn save_cache(&mut self, key: u64, result: &FilterResult) {
        if self.cache.len() >= CACHE_MAX_SIZE {
            if let Some(oldest) = self.cache.iter().min_by_key(|(_, e)| e.at).map(|(k, _)| *k) {
                self.cache.remove(&oldest);
            }
        }
        self.cache.insert(
            key,
            CacheEntry {
                result: result.clone(),
                at: Instant::now(),
            },
        );
    }

    /// Raw `self.stats` dict from Python (the 6 initial counter/list keys).
    pub fn stats_counters(&self) -> Value {
        json!({
            "total_processed": self.stats_total,
            "level1_filtered": self.stats_l1,
            "level2_filtered": self.stats_l2,
            "level3_analyzed": self.stats_l3,
            "processing_times": self.processing_times,
            "cache_hits": self.cache_hits,
        })
    }

    pub fn get_stats(&self) -> Value {
        let mut base = self.stats_counters();
        let total = self.stats_total as f64;
        if self.stats_total == 0 {
            return base;
        }
        let avg = if self.processing_times.is_empty() {
            0.0
        } else {
            self.processing_times.iter().sum::<f64>() / self.processing_times.len() as f64
        };
        if let Some(obj) = base.as_object_mut() {
            obj.insert(
                "level1_percentage".into(),
                json!(self.stats_l1 as f64 / total * 100.0),
            );
            obj.insert(
                "level2_percentage".into(),
                json!(self.stats_l2 as f64 / total * 100.0),
            );
            obj.insert(
                "level3_percentage".into(),
                json!(self.stats_l3 as f64 / total * 100.0),
            );
            obj.insert("average_processing_time".into(), json!(avg));
            obj.insert(
                "efficiency_target_met".into(),
                json!((self.stats_l1 as f64 / total) >= 0.80),
            );
        }
        base
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn item(content: &str, ts: f64) -> ConversationItem {
        ConversationItem {
            content: content.to_string(),
            role: "user".into(),
            timestamp: ts,
            user_id: "unknown".into(),
            context: None,
        }
    }

    fn no_llm(_: &ConversationItem, _: bool) -> Option<Value> {
        None
    }

    // --- tests/unit/test_conversation_filter.py (7 tests) ---

    #[test]
    fn test_create_conversation_item() {
        let it = item("测试内容", 1234567890.0);
        assert_eq!(it.content, "测试内容");
        assert_eq!(it.timestamp, 1234567890.0);
        assert_eq!(it.role, "user");
    }

    #[test]
    fn test_conversation_item_with_defaults() {
        let raw = serde_json::from_value::<ConversationItem>(json!({
            "content": "测试", "timestamp": 0.0, "role": "assistant"
        }))
        .unwrap();
        assert_eq!(raw.user_id, "unknown");
        assert!(raw.context.is_none());
    }

    #[test]
    fn test_initialization() {
        let f = ConversationValueFilter::new();
        let s = f.stats_counters();
        assert_eq!(s["total_processed"], 0);
        assert_eq!(s["level1_filtered"], 0);
        assert_eq!(s["level2_filtered"], 0);
        assert_eq!(s["level3_analyzed"], 0);
        assert_eq!(s.as_object().unwrap().len(), 6);
        assert_eq!(s["processing_times"], json!([]));
        assert_eq!(s["cache_hits"], 0);
        assert_eq!(f.cache.len(), 0);
        assert_eq!(f.get_stats(), s);
    }

    #[test]
    fn test_level1_garbage_filter() {
        let mut f = ConversationValueFilter::new();
        let r1 = f.filter_conversation(&item("哈哈哈", 0.0), no_llm);
        assert_eq!(r1.memory_level, 1);
        assert_eq!(r1.filter_stage, "Level1_QuickRule");

        let r2 = f.filter_conversation(&item("好的", 0.0), no_llm);
        assert_eq!(r2.memory_level, 1);

        let r3 = f.filter_conversation(&item("。。。。。", 0.0), no_llm);
        assert_eq!(r3.memory_level, 1);
    }

    #[test]
    fn test_cache_functionality() {
        let mut f = ConversationValueFilter::new();
        let r1 = f.filter_conversation(&item("测试内容", 0.0), no_llm);
        let r2 = f.filter_conversation(&item("测试内容", 1.0), no_llm);
        assert!(f.stats_counters()["cache_hits"].as_i64().unwrap() > 0);
        assert_eq!(r1.memory_level, r2.memory_level);
        assert_eq!(r1.filter_stage, r2.filter_stage);
        assert_eq!(f.stats_counters()["total_processed"], 1);
    }

    #[test]
    fn test_stats_tracking() {
        let mut f = ConversationValueFilter::new();
        for (c, ts) in [
            ("哈哈哈", 0.0),
            ("好的", 1.0),
            ("我们需要开个会议讨论项目进度", 2.0),
        ] {
            f.filter_conversation(&item(c, ts), no_llm);
        }
        let s = f.stats_counters();
        assert!(s["total_processed"].as_i64().unwrap() >= 3);
        assert!(s["level1_filtered"].as_i64().unwrap() >= 2);
        assert!(s["processing_times"].as_array().unwrap().len() >= 3);
    }

    #[test]
    fn test_create_filter_result() {
        let result = FilterResult {
            memory_level: 2,
            confidence: 0.85,
            reasoning: "测试原因".into(),
            processing_time: 0.1,
            filter_stage: "Level2_KeywordScore".into(),
        };
        assert_eq!(result.memory_level, 2);
        assert_eq!(result.confidence, 0.85);
        assert_eq!(result.reasoning, "测试原因");
        assert_eq!(result.processing_time, 0.1);
        assert_eq!(result.filter_stage, "Level2_KeywordScore");
    }

    // --- tests/unit/test_conversation_value_filter_extra.py (4 tests) ---

    #[test]
    fn extra_level1_quick_filter_and_cache() {
        let mut f = ConversationValueFilter::new();
        let mut convo = item("谢谢", 0.0);
        convo.user_id = "u1".into();
        let result = f.filter_conversation(&convo, no_llm);
        assert_eq!(result.memory_level, 1);
        let cached = f.filter_conversation(&convo, no_llm);
        assert_eq!(cached.memory_level, 1);
        assert_eq!(f.stats_counters()["cache_hits"], 1);
    }

    #[test]
    fn extra_level2_keyword_scoring() {
        let mut f = ConversationValueFilter::new();
        let mut convo = item("我们需要讨论预算和成本", 0.0);
        convo.user_id = "u1".into();
        let result = f.filter_conversation(&convo, |_, simple| {
            assert!(simple);
            Some(json!({"level": 3, "confidence": 0.6, "reasoning": "ok"}))
        });
        assert_eq!(result.filter_stage, "Level2_KeywordScore");
        assert_eq!(result.memory_level, 3);
        assert_eq!(result.reasoning, "Level2关键词评分: ok");
    }

    #[test]
    fn extra_level3_llm_analysis() {
        let mut f = ConversationValueFilter::new();
        f.disable_level2 = true;
        let mut convo = item("复杂问题需要深度分析", 0.0);
        convo.user_id = "u1".into();
        let result = f.filter_conversation(&convo, |_, simple| {
            if simple {
                None
            } else {
                Some(json!({"level": 4, "confidence": 0.7, "reasoning": "deep"}))
            }
        });
        assert_eq!(result.filter_stage, "Level3_LLMAnalysis");
        assert_eq!(result.memory_level, 4);
        assert_eq!(result.reasoning, "Level3LLM分析: deep");
        assert_eq!(f.stats_counters()["level3_analyzed"], 1);
    }

    #[test]
    fn extra_get_stats() {
        let f = ConversationValueFilter::new();
        let stats = f.get_stats();
        assert!(stats.get("total_processed").is_some());
    }

    // --- C-19 regressions and exact Python behavior checks ---

    #[test]
    fn level2_accepts_levels_4_and_5_without_second_llm_call() {
        for lv in [4_i64, 5] {
            let mut f = ConversationValueFilter::new();
            let calls = AtomicUsize::new(0);
            let content = format!("深度工作流程与架构原理分析 {lv}");
            let r = f.filter_conversation(&item(&content, 0.0), |_, simple| {
                calls.fetch_add(1, Ordering::SeqCst);
                if simple {
                    Some(json!({"level": lv, "confidence": 0.88, "reasoning": format!("L2-{lv}")}))
                } else {
                    Some(json!({"level": 1, "confidence": 0.1, "reasoning": "unexpected L3"}))
                }
            });
            assert_eq!(r.memory_level, lv);
            assert_eq!(r.confidence, 0.88);
            assert_eq!(r.filter_stage, "Level2_KeywordScore");
            assert_eq!(r.reasoning, format!("Level2关键词评分: L2-{lv}"));
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "must not call LLM a second time"
            );
            assert_eq!(f.stats_counters()["level2_filtered"], 1);
            assert_eq!(f.stats_counters()["level3_analyzed"], 0);
        }
    }

    #[test]
    fn level2_falsy_llm_falls_back_to_keyword_scoring_at_level2() {
        let mut f = ConversationValueFilter::new();
        let r = f.filter_conversation(&item("我们需要开个会议讨论项目进度", 0.0), no_llm);
        assert_eq!(r.filter_stage, "Level2_KeywordScore");
        assert_eq!(r.memory_level, 3);
        assert_eq!(
            r.reasoning,
            "Level2关键词评分: 关键词评分回退: 0.60, 发现关键词: [('会议', 'temporal'), ('项目', 'temporal')]"
        );
        assert_eq!(f.stats_counters()["level2_filtered"], 1);
        assert_eq!(f.stats_counters()["level3_analyzed"], 0);

        let r2 = f.filter_conversation(
            &item("另一个全新的测试文本内容", 0.0),
            |_, _| Some(json!({})),
        );
        assert_eq!(r2.filter_stage, "Level2_KeywordScore");
        assert_eq!(f.stats_counters()["level2_filtered"], 2);
    }

    #[test]
    fn level3_heuristic_fallback_and_stats_percentages() {
        let mut f = ConversationValueFilter::new();
        f.disable_level2 = true;
        let r = f.filter_conversation(&item("如何配置Kubernetes集群?", 0.0), no_llm);
        assert_eq!(r.filter_stage, "Level3_LLMAnalysis");
        assert_eq!(r.memory_level, 4);
        assert_eq!(r.reasoning, "Level3LLM分析: 包含方法询问");
        f.disable_level2 = false;
        f.filter_conversation(&item("哈哈哈", 0.0), no_llm);
        let s = f.get_stats();
        assert_eq!(s["total_processed"], 2);
        assert_eq!(s["level1_filtered"], 1);
        assert_eq!(s["level3_analyzed"], 1);
        assert_eq!(s["level1_percentage"], json!(50.0));
        assert_eq!(s["efficiency_target_met"], json!(false));
    }

    #[test]
    fn level1_python_regex_and_lookahead_semantics() {
        let f = ConversationValueFilter::new();
        assert_eq!(f.level1_quick_filter("Thank"), Some(1));
        assert_eq!(f.level1_quick_filter("THX"), Some(1));
        assert_eq!(f.level1_quick_filter("今天天气不错"), Some(1));
        assert_eq!(f.level1_quick_filter("工作累了，今天天气不错"), Some(1));
        assert_eq!(
            f.level1_quick_filter("今天天气不错，我们讨论工作进度"),
            None
        );
        assert_eq!(f.level1_quick_filter("嗯嗯嗯嗯"), None);
    }
}

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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

/// Deterministic offline port of `conversation_value_filter.py`.
///
/// Level 1 matches garbage/small-talk rules; Level 2 scores keyword categories (or accepts a
/// caller-supplied LLM judgement closure); Level 3 falls back to heuristic analysis when no LLM
/// analyser is configured.
pub struct ConversationValueFilter {
    cache: HashMap<u64, CacheEntry>,
    level1_rules: Vec<(regex::Regex, &'static str)>,
    stats_total: usize,
    stats_l1: usize,
    stats_l2: usize,
    stats_l3: i64,
    processing_times: Vec<f64>,
    cache_hits: usize,
}

fn short_hash(s: &str) -> u64 {
    use sha2::{Digest, Sha256};
    let d = Sha256::digest(s.as_bytes());
    u64::from_le_bytes(d[..8].try_into().unwrap_or([0; 8]))
}

impl Default for ConversationValueFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl ConversationValueFilter {
    pub fn new() -> Self {
        let patterns: [(&str, &'static str); 8] = [
            (r"^(哈{2,}|呵{2,}|嘿{2,})", "r\"^(哈{2,}|呵{2,}|嘿{2,})\""),
            (r"^(嗯{1,3}|额{1,3}|呃{1,3})$", "嗯/额/呃"),
            (r"^(好的{1,2}|知道了|收到|明白了?)$", "简单确认"),
            (r"^[!！。.，,、？?]{1,5}$", "纯标点"),
            (r"^(再见|拜拜|88|下次见)$", "告别"),
            (r"(天气|吃饭了吗|在吗|忙吗)(?!.*工作)", "日常寒暄"),
            (r"^.{1,3}$", "超短内容"),
            (r"(?i)^(谢谢|thank|thx)$", "简单感谢"),
        ];
        // Rust regex lacks lookahead; handle `(天气...)(?!.*工作)` via negative check below.
        let level1_rules = patterns
            .iter()
            .filter(|(p, _)| !p.contains("?!"))
            .map(|(p, _)| (regex::Regex::new(p).expect("valid level1 regex"), *p))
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
        }
    }

    pub fn level1_quick_filter(&self, content: &str) -> Option<i64> {
        let trimmed = content.trim();
        if (trimmed.contains("天气")
            || trimmed.contains("吃饭了吗")
            || trimmed.contains("在吗")
            || trimmed.contains("忙吗"))
            && !trimmed.contains("工作")
        {
            return Some(1);
        }
        for (re, _) in &self.level1_rules {
            if re.is_match(trimmed) {
                return Some(1);
            }
        }
        None
    }

    pub fn keyword_scoring_fallback(&self, content: &str) -> (i64, f64) {
        let lower = content.to_lowercase();
        let categories: [&[&str]; 4] = [
            &["喜欢", "不喜欢", "偏好", "习惯", "倾向于", "更愿意"],
            &["流程", "步骤", "方法", "如何", "怎么", "操作"],
            &["概念", "原理", "理论", "分析", "思考", "观点"],
            &["会议", "时间", "日期", "安排", "计划", "项目"],
        ];
        let mut score = 0.0f64;
        for cat in categories {
            for kw in cat {
                if lower.contains(kw) {
                    score += 0.3;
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
        (level, score.min(1.0))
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

        if let Some(level) = self.level1_quick_filter(&item.content) {
            self.stats_l1 += 1;
            let elapsed = start.elapsed().as_secs_f64();
            self.processing_times.push(elapsed);
            let out = FilterResult {
                memory_level: level,
                confidence: 0.95,
                reasoning: "Level1快速规则匹配".into(),
                processing_time: elapsed,
                filter_stage: "Level1_QuickRule".into(),
            };
            self.save_cache(key, &out);
            return out;
        }

        let l2 = llm(item, true).unwrap_or_else(|| {
            let (level, confidence) = self.keyword_scoring_fallback(&item.content);
            json!({"level": level, "confidence": confidence, "reasoning": "keyword_fallback"})
        });
        let l2_stage_valid = l2["level"]
            .as_i64()
            .map(|n| (1..=3).contains(&n))
            .unwrap_or(false)
            && (l2["reasoning"].as_str().unwrap_or("") != "keyword_fallback"
                || !self.is_ambiguous(&item.content));
        if l2_stage_valid {
            self.stats_l2 += 1;
            let elapsed = start.elapsed().as_secs_f64();
            self.processing_times.push(elapsed);
            let out = FilterResult {
                memory_level: l2["level"].as_i64().unwrap_or(3),
                confidence: l2["confidence"].as_f64().unwrap_or(0.7),
                reasoning: l2["reasoning"]
                    .as_str()
                    .unwrap_or("Level2关键词评分")
                    .to_string(),
                processing_time: elapsed,
                filter_stage: "Level2_KeywordScore".into(),
            };
            self.save_cache(key, &out);
            return out;
        }

        self.stats_l3 += 1;
        let l3 = llm(item, false).unwrap_or_else(|| {
            let (level, confidence, reason) = self.heuristic_analysis(&item.content);
            json!({"level": level, "confidence": confidence, "reasoning": reason})
        });
        let elapsed = start.elapsed().as_secs_f64();
        self.processing_times.push(elapsed);
        let out = FilterResult {
            memory_level: l3["level"].as_i64().unwrap_or(3),
            confidence: l3["confidence"].as_f64().unwrap_or(0.5),
            reasoning: l3["reasoning"].as_str().unwrap_or("").to_string(),
            processing_time: elapsed,
            filter_stage: "Level3_LLMAnalysis".into(),
        };
        self.save_cache(key, &out);
        out
    }

    fn is_ambiguous(&self, content: &str) -> bool {
        self.keyword_scoring_fallback(content).0 == 1
            && self.level1_quick_filter(content).is_none()
            && content.chars().count() >= 4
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

    pub fn get_stats(&self) -> Value {
        let total = self.stats_total as f64;
        let avg = if self.processing_times.is_empty() {
            0.0
        } else {
            self.processing_times.iter().sum::<f64>() / self.processing_times.len() as f64
        };
        json!({
            "total_processed": self.stats_total,
            "level1_filtered": self.stats_l1,
            "level2_filtered": self.stats_l2,
            "level3_analyzed": self.stats_l3,
            "processing_times": self.processing_times,
            "cache_hits": self.cache_hits,
            "level1_percentage": if total > 0.0 { self.stats_l1 as f64 / total * 100.0 } else { 0.0 },
            "level2_percentage": if total > 0.0 { self.stats_l2 as f64 / total * 100.0 } else { 0.0 },
            "level3_percentage": if total > 0.0 { self.stats_l3 as f64 / total * 100.0 } else { 0.0 },
            "average_processing_time": avg,
            "efficiency_target_met": total == 0.0 || (self.stats_l1 as f64 / total) >= 0.80,
        })
    }
}

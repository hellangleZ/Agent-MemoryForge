use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{Map, Value};
use std::collections::BTreeSet;

static SYNTHETIC_MEMORY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(FAKE_MEMORY|manual_(?:bulk_)?fake_seed|fake\s+memory\s+test|test\s+memory\s+marker|synthetic\s+memory|synthetic\s+seed|测试记忆|假记忆|伪造记忆|bulk_pref_\d+|semantic_bulk_\d+|stm_bulk_\d+|graph_bulk_\d+|memory_test_marker)",
    )
    .expect("valid synthetic regex")
});

static UNCERTAIN_MEMORY_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(\bi guess\b|\bprobably\b|\blikely\b|\bseems\b|\bappears\b|\bmaybe\b|我猜|猜测|推测|可能|看起来|似乎|大概|更像|应该是)",
    )
    .expect("valid uncertain regex")
});

static MEMORY_WRITE_DIRECTIVE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(\bremember\b|\bmemorize\b|\bsave\b|\bstore\b|\brecord\b|\bnote\b|\bkeep this\b|\badd (?:this )?to memory\b|\bupdate memory\b|记住|记一下|记录|保存|存一下|写入记忆|加入记忆|加到记忆|更新记忆)",
    )
    .expect("valid directive regex")
});

static QUESTION_LIKE_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(
        r"(?i)(\bwhat\b|\bwhich\b|\bwho\b|\bwhen\b|\bwhere\b|\bwhy\b|\bhow\b|\bcan you\b|\bcould you\b|\bdo you\b|\bdoes\b|\bis\b|\bare\b|什么|哪些|哪个|怎么|咋|为什么|是否|是不是|能否|可不可以|有没有|如何|吗|么|呢|对吗|正常吗)",
    )
    .expect("valid question regex")
});

static ASCII_TOKEN_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[A-Za-z0-9][A-Za-z0-9_+.-]{2,}").unwrap());
static SPECIFIC_ASCII_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"[#@]?[A-Za-z0-9][A-Za-z0-9_./:-]{2,}").unwrap());

fn generic_tokens() -> &'static BTreeSet<&'static str> {
    static SET: Lazy<BTreeSet<&'static str>> = Lazy::new(|| {
        [
            "user", "users", "project", "system", "product", "current", "now", "task", "memory",
            "agent", "用户", "项目", "系统", "产品", "当前", "现在", "任务", "记忆", "回答",
            "相关", "这个", "那个", "正在", "需要", "可以",
        ]
        .into_iter()
        .collect()
    });
    &SET
}

pub fn contains_synthetic_marker(value: &Value) -> bool {
    match value {
        Value::String(s) => SYNTHETIC_MEMORY_RE.is_match(s),
        Value::Array(arr) => arr.iter().any(contains_synthetic_marker),
        Value::Object(map) => {
            let source = map
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if source.contains("fake_seed") {
                return true;
            }
            if let Some(tags) = map.get("tags").and_then(|v| v.as_array()) {
                for tag in tags {
                    let t = tag.as_str().unwrap_or("").trim().to_ascii_lowercase();
                    if matches!(t.as_str(), "fake" | "synthetic" | "memory_test") {
                        return true;
                    }
                }
            }
            map.values().any(contains_synthetic_marker)
        }
        _ => false,
    }
}

pub fn is_safe_preference(key: &str, value: &Value) -> bool {
    let mut map = Map::new();
    map.insert("key".into(), Value::String(key.to_string()));
    map.insert("value".into(), value.clone());
    !contains_synthetic_marker(&Value::Object(map))
}

pub fn is_safe_memory_payload(payload: &Value) -> bool {
    !contains_synthetic_marker(payload)
}

pub fn evidence_tokens(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let generic = generic_tokens();
    for m in ASCII_TOKEN_RE.find_iter(text) {
        let t = m.as_str().to_ascii_lowercase();
        if !generic.contains(t.as_str()) {
            out.insert(t);
        }
    }
    let chars: Vec<char> = text.chars().collect();
    let mut run = String::new();
    let flush = |run: &mut String, out: &mut BTreeSet<String>| {
        let n = run.chars().count();
        if n >= 2 {
            if n <= 8 && !generic.contains(run.as_str()) {
                out.insert(run.clone());
            }
            let rc: Vec<char> = run.chars().collect();
            for size in [2usize, 3, 4] {
                if rc.len() < size {
                    continue;
                }
                for i in 0..=rc.len() - size {
                    let gram: String = rc[i..i + size].iter().collect();
                    if !generic.contains(gram.as_str()) {
                        out.insert(gram);
                    }
                }
            }
        }
        run.clear();
    };
    for ch in chars {
        if ('\u{4e00}'..='\u{9fff}').contains(&ch) {
            run.push(ch);
        } else {
            flush(&mut run, &mut out);
        }
    }
    flush(&mut run, &mut out);
    out
}

fn specific_ascii_tokens(text: &str) -> BTreeSet<String> {
    let generic = generic_tokens();
    let mut out = BTreeSet::new();
    for m in SPECIFIC_ASCII_RE.find_iter(text) {
        let trimmed = m
            .as_str()
            .trim_matches(|c: char| ".,;:!?()[]{}<>`'\"".contains(c))
            .to_ascii_lowercase();
        if trimmed.is_empty() || generic.contains(trimmed.as_str()) {
            continue;
        }
        if trimmed.contains(['_', '.', '/', ':', '#', '@', '-'])
            || trimmed.chars().any(|c| c.is_ascii_digit())
        {
            out.insert(trimmed);
        }
    }
    out
}

fn specific_token_grounded(token: &str, user_text: &str, user_specific: &BTreeSet<String>) -> bool {
    if user_specific.contains(token) || user_text.contains(token) {
        return true;
    }
    token
        .split(['#', '@', '_', '.', '/', ':', '-'])
        .filter(|p| p.len() >= 3 && !generic_tokens().contains(*p))
        .any(|p| user_text.contains(p))
}

pub fn missing_specific_evidence_tokens<'a, I>(
    candidate_text: &str,
    user_messages: I,
) -> BTreeSet<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let candidate_specific = specific_ascii_tokens(candidate_text);
    if candidate_specific.is_empty() {
        return BTreeSet::new();
    }
    let user_text = user_messages
        .into_iter()
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    let user_specific = specific_ascii_tokens(&user_text);
    candidate_specific
        .into_iter()
        .filter(|t| !specific_token_grounded(t, &user_text, &user_specific))
        .collect()
}

pub fn is_user_grounded(candidate_text: &str, user_messages: &[&str]) -> bool {
    if !missing_specific_evidence_tokens(candidate_text, user_messages.iter().copied()).is_empty() {
        return false;
    }
    let candidate_tokens = evidence_tokens(candidate_text);
    if candidate_tokens.is_empty() {
        return false;
    }
    let user_text = user_messages.join("\n");
    let user_tokens = evidence_tokens(&user_text);
    let overlap: Vec<&String> = candidate_tokens.intersection(&user_tokens).collect();
    if overlap.len() >= 2 {
        return true;
    }
    overlap.iter().any(|t| {
        t.chars().count() >= 4 || evidence_tokens(t).iter().any(|g| g.chars().count() >= 3)
    })
}

pub fn has_memory_write_directive(text: &str) -> bool {
    MEMORY_WRITE_DIRECTIVE_RE.is_match(text)
}

pub fn is_question_like_user_message(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    t.contains('?') || t.contains('？') || QUESTION_LIKE_RE.is_match(t)
}

pub fn allows_durable_distill_from_user_messages<'a, I>(user_messages: I) -> bool
where
    I: IntoIterator<Item = &'a str>,
{
    let texts: Vec<String> = user_messages
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if texts.is_empty() {
        return false;
    }
    if texts.iter().any(|t| has_memory_write_directive(t)) {
        return true;
    }
    texts
        .iter()
        .any(|t| !evidence_tokens(t).is_empty() && !is_question_like_user_message(t))
}

pub fn is_uncertain_memory(candidate_text: &str) -> bool {
    UNCERTAIN_MEMORY_RE.is_match(candidate_text)
}

pub fn should_persist_distilled_memory(
    candidate_text: &str,
    metadata: &Map<String, Value>,
    user_messages: &[&str],
    require_user_grounding: bool,
) -> bool {
    let payload = serde_json::json!({
        "text": candidate_text,
        "metadata": Value::Object(metadata.clone()),
    });
    if !is_safe_memory_payload(&payload) {
        return false;
    }
    if is_uncertain_memory(candidate_text) {
        return false;
    }
    if require_user_grounding && !is_user_grounded(candidate_text, user_messages) {
        return false;
    }
    true
}

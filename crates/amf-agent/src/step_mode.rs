use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

static YES_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)^\s*yes\s*$").unwrap());
static CANCEL_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"(?i)^\s*(cancel|取消|终止|停止)\s*$").unwrap());
static STEP_LINE_RE: Lazy<Regex> = Lazy::new(|| Regex::new(r"^\s*(\d+)\s*-\s*(.+?)\s*$").unwrap());

pub const STEP_MODE_DECIDER_SYSTEM_PROMPT: &str = "You are a product assistant that decides whether a user request should be handled step-by-step.\n\nIf the request is a multi-step task (implementation, debugging, refactor, long workflow, or anything that benefits from a checklist), propose a short step plan.\n\nReturn STRICT JSON only (no markdown, no code fences):\n{\n  \"offer\": true,\n  \"goal\": \"short goal\",\n  \"steps\": [\"step 1\", \"step 2\", \"...\"]\n}\n\nRules:\n- If NOT needed, return: {\"offer\": false}\n- Keep steps concise and actionable.\n- Maximum 10 steps.\n";

pub fn is_yes(text: &str) -> bool {
    YES_RE.is_match(text)
}

pub fn is_cancel(text: &str) -> bool {
    CANCEL_RE.is_match(text)
}

pub fn parse_numbered_steps(text: &str, max_steps: usize) -> Option<Vec<String>> {
    if text.trim().is_empty() {
        return None;
    }
    if max_steps == 0 {
        return Some(Vec::new());
    }
    let mut steps: Vec<(usize, String)> = Vec::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let caps = STEP_LINE_RE.captures(line)?;
        let idx: usize = caps.get(1)?.as_str().parse().ok()?;
        let body = caps.get(2)?.as_str().trim().to_string();
        if body.is_empty() {
            return None;
        }
        steps.push((idx, body));
    }
    if steps.is_empty() {
        return None;
    }
    steps.sort_by_key(|(idx, _)| *idx);
    let mut out = Vec::new();
    for (expected, (idx, body)) in steps.into_iter().enumerate() {
        if idx != expected + 1 {
            return None;
        }
        out.push(body);
        if out.len() >= max_steps {
            break;
        }
    }
    Some(out)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StepModeDraft {
    pub goal: String,
    pub steps: Vec<String>,
    pub source_user_query: String,
}

pub fn parse_step_mode_decider_json(raw: &str) -> Map<String, Value> {
    serde_json::from_str::<Value>(raw.trim())
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub fn normalize_steps(steps: &[String], max_steps: usize) -> Vec<String> {
    steps
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .take(max_steps)
        .map(str::to_string)
        .collect()
}

pub fn normalize_steps_from_value(value: Option<&Value>, max_steps: usize) -> Vec<String> {
    let Some(arr) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .map(|v| crate::util::py_str(Some(v)).trim().to_string())
        .filter(|s| !s.is_empty())
        .take(max_steps)
        .collect()
}

pub fn build_confirmation_message(goal: &str, steps: &[String], max_steps: usize) -> String {
    let mut lines = Vec::new();
    let g = goal.trim();
    if !g.is_empty() {
        lines.push(format!("我建议按步骤推进，目标是：{g}"));
    } else {
        lines.push("我建议按步骤推进。".into());
    }
    lines.push(String::new());
    lines.push("草案步骤（最多10条）：".into());
    for (i, s) in steps.iter().take(max_steps).enumerate() {
        lines.push(format!("{}- {}", i + 1, s.trim()));
    }
    lines.push(String::new());
    lines.push("请用以下两种方式之一回复：".into());
    lines.push("- 回复 `yes`：接受草案，直接开始执行第1步".into());
    lines.push(
        "- 或用 `1- ...` `2- ...` 的格式发你认可的步骤（最多10条），我将按你的步骤开始".into(),
    );
    lines.join("\n").trim().to_string()
}

pub fn build_wm_state_for_steps(
    conversation_id: &str,
    user_id: &str,
    goal: &str,
    steps: &[String],
    mode: &str,
) -> Map<String, Value> {
    let norm_steps: Vec<Value> = steps
        .iter()
        .enumerate()
        .filter_map(|(i, s)| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(json!({"id": (i + 1).to_string(), "text": t, "status": "todo"}))
            }
        })
        .collect();
    json!({
        "wm_id": conversation_id,
        "conversation_id": conversation_id,
        "user_id": user_id,
        "mode": if mode.trim().is_empty() { "step_mode" } else { mode },
        "status": "active",
        "goal": goal.trim(),
        "steps": norm_steps,
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_numbered_steps_accepts_contiguous_list() {
        let text = "1- a\n2- b\n3- c\n";
        assert_eq!(
            parse_numbered_steps(text, 10),
            Some(vec!["a".into(), "b".into(), "c".into()])
        );
    }

    #[test]
    fn parse_numbered_steps_rejects_non_contiguous() {
        assert_eq!(parse_numbered_steps("1- a\n3- c\n", 10), None);
    }

    #[test]
    fn parse_numbered_steps_rejects_non_matching_lines() {
        assert_eq!(parse_numbered_steps("a\nb\n", 10), None);
        assert_eq!(parse_numbered_steps("", 10), None);
        assert_eq!(
            parse_numbered_steps("2- b\n1- a\n", 10).unwrap(),
            vec!["a", "b"]
        );
    }

    #[test]
    fn parse_numbered_steps_truncates_to_max() {
        let mut text = String::new();
        for i in 1..20 {
            text.push_str(&format!("{i}- s{i}\n"));
        }
        let got = parse_numbered_steps(&text, 10).unwrap();
        assert_eq!(got.len(), 10);
        assert_eq!(got[0], "s1");
        assert_eq!(got[9], "s10");
    }

    #[test]
    fn yes_and_cancel_detection() {
        assert!(is_yes("yes"));
        assert!(is_yes(" YES "));
        assert!(!is_yes("y"));
        assert!(is_cancel("取消"));
        assert!(is_cancel("cancel"));
        assert!(is_cancel("终止"));
        assert!(is_cancel("停止"));
        assert!(!is_cancel("continue"));
    }

    #[test]
    fn step_mode_decider_and_confirmation_message() {
        let d = parse_step_mode_decider_json(r#"{"offer": true, "goal": "g", "steps": ["a"]}"#);
        assert_eq!(d["offer"], true);
        assert!(parse_step_mode_decider_json("bad").is_empty());
        let steps = vec!["a".to_string(), "".to_string(), " b ".to_string()];
        assert_eq!(normalize_steps(&steps, 10), vec!["a", "b"]);
        let msg = build_confirmation_message("g", &["s1".into()], 10);
        assert!(msg.contains("目标是：g"));
        assert!(msg.contains("1- s1"));
        let wm = build_wm_state_for_steps("c1", "u1", "goal", &["s1".into()], "step_mode");
        assert_eq!(wm["mode"], "step_mode");
        assert_eq!(wm["status"], "active");
        assert_eq!(wm["steps"][0]["status"], "todo");
    }
}

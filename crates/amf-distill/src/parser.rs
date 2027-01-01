use serde_json::{json, Map, Value};

use crate::job::{DistillJob, DistillResult};

pub const DISTILL_SYSTEM_PROMPT: &str = "You distill a conversation checkpoint into structured memories for a long-running AI agent.\n\nReturn STRICT JSON only (no markdown, no code fences). The output schema:\n{\n  \"stm_summary\": {\n    \"user_request\": \"...\",\n    \"final_answer\": \"...\",\n    \"memories_used\": [\"...\"],\n    \"timestamp\": 1710000000,\n    \"conversation_length\": 0\n  },\n  \"semantic_facts\": [\n    {\"text\": \"...\", \"importance\": 0.0, \"tags\": [\"...\"]}\n  ],\n  \"preferences\": [\n    {\"key\": \"...\", \"value\": \"...\", \"confidence\": 0.0}\n  ],\n  \"kg_relations\": [\n    {\"subject\": \"...\", \"relation\": \"...\", \"obj\": \"...\", \"confidence\": 0.0}\n  ]\n}\n\nRules:\n- Extract only durable information.\n- Treat LLM output as candidate memory only; deterministic service code will reject unsafe or ungrounded candidates.\n- Semantic facts MUST be one of:\n  - hard constraints (budgets, deadlines, non-negotiables)\n  - decisions (chosen approach/stack, accepted tradeoffs)\n  - interfaces/contracts (APIs, schemas, invariants)\n  - processes/SOPs (how we do X, checklist-worthy workflows)\n  - enterprise/project knowledge that should remain true across sessions\n- Do NOT put ephemeral chat/events/progress logs into semantic facts (meeting recap, \"we talked about\", transient status).\n- Do NOT extract facts from assistant guesses, suggestions, or assumptions unless the user explicitly confirmed them.\n- Do NOT extract test/synthetic markers, internal memory keys, benchmark data, or fake seed content.\n- Candidate semantic facts and relations should be grounded in the user's own messages, not only in prior memory context or the assistant answer.\n- Prefer fewer, higher-quality items.\n- If nothing to extract for a section, output an empty list.\n- STM is a rolling checkpoint summary. You may be given `prior_stm_summaries` plus a non-overlapping `chunk_messages`.\n- Write `stm_summary.final_answer` as a concise checkpoint summary (target 150-300 tokens).\n- Do not repeat raw chat; capture stable facts, decisions, constraints, and active threads.\n";

pub fn build_distill_messages(
    user_id: &str,
    conversation_id: &str,
    round_id: i64,
    last_user: &str,
    assistant_answer: &str,
    history: &[Map<String, Value>],
    prior_stm_summaries: &[Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let content = json!({
        "user_id": user_id,
        "conversation_id": conversation_id,
        "round_id": round_id,
        "last_user": last_user,
        "assistant_answer": assistant_answer,
        "chunk_messages": history,
        "prior_stm_summaries": prior_stm_summaries,
    });
    vec![
        json!({"role": "system", "content": DISTILL_SYSTEM_PROMPT})
            .as_object()
            .cloned()
            .expect("object"),
        json!({"role": "user", "content": python_json_dumps(&content)})
            .as_object()
            .cloned()
            .expect("object"),
    ]
}

pub const STM_CHECKPOINT_TEXT_PROMPT: &str = "You write a rolling STM checkpoint summary for a long-running AI agent.\n\nYou will be given:\n- `prior_stm_summaries`: up to 2 previous checkpoint summaries\n- `chunk_messages`: a non-overlapping chunk (e.g. the last 10 rounds)\n\nTask:\n- Produce a single updated checkpoint summary that incorporates the prior summaries plus the new chunk.\n- Target length: 150-300 tokens.\n- Do not repeat raw chat. Capture stable facts, decisions, constraints, open threads, and notable tool outcomes.\n\nReturn plain text only.";

pub fn build_stm_checkpoint_messages(
    user_id: &str,
    conversation_id: &str,
    round_id: i64,
    last_user: &str,
    assistant_answer: &str,
    chunk_messages: &[Map<String, Value>],
    prior_stm_summaries: &[Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let content = serde_json::json!({
        "user_id": user_id,
        "conversation_id": conversation_id,
        "round_id": round_id,
    });
    let _ = content;
    let body = json!({
        "user_id": user_id,
        "conversation_id": conversation_id,
        "round_id": round_id,
        "last_user": last_user,
        "assistant_answer": assistant_answer,
        "chunk_messages": chunk_messages,
        "prior_stm_summaries": prior_stm_summaries,
    });
    vec![
        json!({"role": "system", "content": STM_CHECKPOINT_TEXT_PROMPT})
            .as_object()
            .cloned()
            .unwrap_or_default(),
        json!({"role": "user", "content": python_json_dumps(&body)})
            .as_object()
            .cloned()
            .unwrap_or_default(),
    ]
}

pub fn python_json_dumps(v: &Value) -> String {
    let raw = serde_json::to_vec(v).unwrap_or_default();
    let mut out = Vec::with_capacity(raw.len() + 16);
    let mut in_str = false;
    let mut escaped = false;
    for b in raw {
        if in_str {
            out.push(b);
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_str = false;
            }
        } else {
            match b {
                b'"' => {
                    in_str = true;
                    out.push(b);
                }
                b',' => out.extend_from_slice(b", "),
                b':' => out.extend_from_slice(b": "),
                other => out.push(other),
            }
        }
    }
    String::from_utf8(out).unwrap_or_default()
}

pub fn messages_for_job(job: &DistillJob) -> Vec<Map<String, Value>> {
    build_distill_messages(
        &job.user_id,
        &job.conversation_id,
        job.round_id,
        &job.last_user,
        &job.assistant_answer,
        &job.messages,
        &job.prior_stm_summaries,
    )
}

fn strip_code_fences(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.strip_suffix("```").unwrap_or(rest);
        let after_lang = match rest.find('\n') {
            Some(idx) => {
                let lang = rest[..idx].trim();
                if lang
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                {
                    &rest[idx + 1..]
                } else {
                    rest
                }
            }
            None => rest,
        };
        return after_lang.trim().to_string();
    }
    trimmed.to_string()
}

pub fn parse_distill_output(raw_text: &str) -> DistillResult {
    let cleaned = strip_code_fences(raw_text);
    let mut candidates: Vec<String> = Vec::new();
    if cleaned.starts_with('{') || cleaned.starts_with('[') {
        candidates.push(cleaned.clone());
    }
    if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
        if end > start {
            let slice = cleaned[start..=end].to_string();
            if !candidates.contains(&slice) {
                candidates.push(slice);
            }
        }
    }
    if let (Some(start), Some(end)) = (cleaned.find('['), cleaned.rfind(']')) {
        if end > start {
            let slice = cleaned[start..=end].to_string();
            if !candidates.contains(&slice) {
                candidates.push(slice);
            }
        }
    }
    let trailing_commas = regex::Regex::new(r",\s*([}\]])").expect("regex");
    let data = candidates.iter().find_map(|c| {
        serde_json::from_str::<Value>(c)
            .ok()
            .or_else(|| serde_json::from_str::<Value>(&trailing_commas.replace_all(c, "$1")).ok())
    });
    let Some(data) = data else {
        let mut fallback = Map::new();
        fallback.insert("final_answer".into(), Value::String(cleaned.clone()));
        return DistillResult {
            stm_summary: fallback,
            ..DistillResult::default()
        };
    };
    let mut out = DistillResult::default();
    if let Some(obj) = data.as_object() {
        if let Some(stm) = obj.get("stm_summary").and_then(|v| v.as_object()) {
            out.stm_summary = stm.clone();
        } else if obj.contains_key("final_answer") || obj.contains_key("user_request") {
            out.stm_summary = obj.clone();
        }
    } else if let Some(arr) = data.as_array() {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.contains_key("subject")
                && obj.contains_key("relation")
                && obj.contains_key("obj")
            {
                out.kg_relations.push(obj.clone());
            } else if obj.contains_key("key") && obj.contains_key("value") {
                out.preferences.push(obj.clone());
            } else if obj.contains_key("text") {
                out.semantic_facts.push(obj.clone());
            }
        }
        return out;
    }
    for (field, dest) in [
        ("semantic_facts", &mut out.semantic_facts),
        ("preferences", &mut out.preferences),
        ("kg_relations", &mut out.kg_relations),
    ] {
        if let Some(arr) = data.get(field).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    if field == "semantic_facts" {
                        if obj.get("text").map(|v| !v.is_null()).unwrap_or(false) {
                            dest.push(obj.clone());
                        }
                    } else if field == "preferences" {
                        if obj.contains_key("key") && obj.contains_key("value") {
                            dest.push(obj.clone());
                        }
                    } else if obj.contains_key("subject")
                        && obj.contains_key("relation")
                        && obj.contains_key("obj")
                    {
                        dest.push(obj.clone());
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_strict_fences_prose_and_fallback() {
        let strict = "{\"stm_summary\":{\"user_request\":\"x\",\"final_answer\":\"y\"},\"semantic_facts\":[],\"preferences\":[],\"kg_relations\":[]}";
        assert_eq!(
            parse_distill_output(strict)
                .stm_summary
                .get("final_answer")
                .and_then(|v| v.as_str()),
            Some("y")
        );
        let fenced = format!("```json\n{strict}\n```");
        assert_eq!(
            parse_distill_output(&fenced)
                .stm_summary
                .get("user_request")
                .and_then(|v| v.as_str()),
            Some("x")
        );
        let prose = format!("Here you go:\n{strict}\nDone.");
        assert_eq!(
            parse_distill_output(&prose)
                .stm_summary
                .get("final_answer")
                .and_then(|v| v.as_str()),
            Some("y")
        );
        assert_eq!(
            parse_distill_output("not json")
                .stm_summary
                .get("final_answer")
                .and_then(|v| v.as_str()),
            Some("not json")
        );
    }

    #[test]
    fn stm_prompt_builder_uses_python_json_formatting() {
        let msgs = build_stm_checkpoint_messages("u", "c", 2, "hi", "ok", &[], &[]);
        assert_eq!(
            msgs[1].get("content").and_then(|v| v.as_str()),
            Some("{\"user_id\": \"u\", \"conversation_id\": \"c\", \"round_id\": 2, \"last_user\": \"hi\", \"assistant_answer\": \"ok\", \"chunk_messages\": [], \"prior_stm_summaries\": []}")
        );
    }
}

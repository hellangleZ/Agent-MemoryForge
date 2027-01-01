use serde_json::{json, Map, Value};

use crate::job::{DistillJob, DistillResult};

pub const DISTILL_SYSTEM_PROMPT: &str = "You distill a conversation checkpoint into structured memories for a long-running AI agent.\n\nReturn STRICT JSON only (no markdown, no code fences). The output schema:\n{\n  \"stm_summary\": {\n    \"user_request\": \"...\",\n    \"final_answer\": \"...\",\n    \"memories_used\": [\"...\"],\n    \"timestamp\": 1710000000,\n    \"conversation_length\": 0\n  },\n  \"semantic_facts\": [\n    {\"text\": \"...\", \"importance\": 0.0, \"tags\": [\"...\"]}\n  ],\n  \"preferences\": [\n    {\"key\": \"...\", \"value\": \"...\", \"confidence\": 0.0}\n  ],\n  \"kg_relations\": [\n    {\"subject\": \"...\", \"relation\": \"...\", \"obj\": \"...\", \"confidence\": 0.0}\n  ]\n}\n\nRules:\n- Extract only durable information.\n- Treat LLM output as candidate memory only; deterministic service code will reject unsafe or ungrounded candidates.\n- Do NOT put ephemeral chat/events/progress logs into semantic facts.\n- Do NOT extract facts from assistant guesses unless the user explicitly confirmed them.\n- Do NOT extract test/synthetic markers, internal memory keys, benchmark data, or fake seed content.\n- Candidate semantic facts and relations should be grounded in the user's own messages.\n- Prefer fewer, higher-quality items.\n- If nothing to extract for a section, output an empty list.\n- Write `stm_summary.final_answer` as a concise checkpoint summary (target 150-300 tokens).";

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
        json!({"role": "user", "content": content.to_string()})
            .as_object()
            .cloned()
            .expect("object"),
    ]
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
        let after_lang = match rest.find('\n') {
            Some(idx) => &rest[idx + 1..],
            None => rest,
        };
        let without_close = after_lang.strip_suffix("```").unwrap_or(after_lang);
        return without_close.trim().to_string();
    }
    trimmed.to_string()
}

pub fn parse_distill_output(raw_text: &str) -> DistillResult {
    let mut cleaned = strip_code_fences(raw_text);
    if !cleaned.starts_with('{') {
        if let (Some(start), Some(end)) = (cleaned.find('{'), cleaned.rfind('}')) {
            if end > start {
                cleaned = cleaned[start..=end].to_string();
            }
        }
    }
    let data: Value = serde_json::from_str(&cleaned).unwrap_or_else(|_| {
        let mut fallback = Map::new();
        fallback.insert(
            "final_answer".into(),
            Value::String(strip_code_fences(raw_text)),
        );
        json!({"stm_summary": Value::Object(fallback)})
    });
    let mut out = DistillResult::default();
    if let Some(obj) = data.get("stm_summary").and_then(|v| v.as_object()) {
        out.stm_summary = obj.clone();
    }
    for (field, dest) in [
        ("semantic_facts", &mut out.semantic_facts),
        ("preferences", &mut out.preferences),
        ("kg_relations", &mut out.kg_relations),
    ] {
        if let Some(arr) = data.get(field).and_then(|v| v.as_array()) {
            for item in arr {
                if let Some(obj) = item.as_object() {
                    dest.push(obj.clone());
                }
            }
        }
    }
    out
}

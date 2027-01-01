use serde_json::{json, Map, Value};

use crate::job::{DistillJob, DistillResult};

/// System prompt for the 3-tier (`preferences`, `semantic`, `stm`) distill LLM call.
///
/// Note: the prompt intentionally mentions the removed `kg_relations` / `wm` lists ONLY as things
/// the model must never emit — they are not part of the JSON schema block.
pub const DISTILL_SYSTEM_PROMPT: &str = r#"You distill ONE NEW conversation chunk into structured memories for a long-running AI agent.

Return STRICT JSON only (no markdown, no code fences).

There are ONLY 3 memory types: `preferences`, `semantic` and `stm`.
NEVER output `kg_relations` or `wm` lists. Relationships are captured INSIDE `semantic_facts` / `stm_summary` items via the optional nullable `relationship` field `{subject, relation, object}`; do NOT invent a separate relation list or graph tier.

The output schema:
{
  "stm_summary": {
    "summary": "...",
    "final_answer": "...",
    "covers_to_turn": 10,
    "key_points": ["..."],
    "occurred_from": "<ISO8601 UTC or null>",
    "occurred_to": "<ISO8601 UTC or null>",
    "occurred_at": "<ISO8601 UTC or null>",
    "relationship": null
  },
  "semantic_facts": [
    {
      "text": "...",
      "category": "fact|decision|constraint|contract",
      "tags": ["..."],
      "importance": 0.0,
      "occurred_at": "<ISO8601 UTC or null>",
      "valid_from": "<ISO8601 UTC or null>",
      "valid_until": "<ISO8601 UTC or null>",
      "relationship": null
    }
  ],
  "preferences": [
    {
      "key": "...",
      "value": <native JSON value: string/number/boolean/array/object, NOT stringified>,
      "confidence": 0.0,
      "valid_from": null,
      "valid_until": null
    }
  ]
}

Rules:
- Extract only durable information.
- Treat LLM output as candidate memory only; deterministic service code will reject unsafe or ungrounded candidates.
- Semantic facts MUST be one of:
  - hard constraints (budgets, deadlines, non-negotiables) -> category "constraint"
  - decisions (chosen approach/stack, accepted tradeoffs) -> category "decision"
  - interfaces/contracts (APIs, schemas, invariants) -> category "contract"
  - processes/SOPs (how we do X, checklist-worthy workflows) and general durable enterprise/project knowledge that should remain true across sessions -> category "fact" (or "contract" for interfaces/schemas)
- `category` defaults to "fact"; rules/constraints map to "constraint", decisions to "decision", interfaces/schemas/invariants to "contract", general durable knowledge to "fact". Processes/SOPs are categorized as "fact" or "contract" — there is no separate graph lane.
- Do NOT put ephemeral chat/events/progress logs into semantic facts (meeting recap, "we talked about", transient status).
- Do NOT extract facts from assistant guesses, suggestions, or assumptions unless the user explicitly confirmed them.
- Do NOT extract test/synthetic markers, internal memory keys, benchmark data, or fake seed content.
- Candidate semantic facts and relationships should be grounded in the user's own messages, not only in prior memory context or the assistant answer.
- Prefer fewer, higher-quality items.
- If nothing to extract for a section, output an empty list (for `stm_summary` output an object with a short summary or `{}`).

STM chunk-delta summary (non-overlapping immutable STM blocks):
- STM entries are append-only, chunk-frozen blocks. You will be given `chunk_messages` (the NEW, non-overlapping chunk for this job) and possibly `prior_stm_summaries`.
- `prior_stm_summaries` is BACKGROUND CONTEXT ONLY (for narrative continuity and for resolving pronouns/references). DO NOT repeat, paraphrase, or re-summarize events already covered by `prior_stm_summaries`.
- Write `stm_summary.summary` (and the identical string in `stm_summary.final_answer`, kept equal for backward compatibility) summarizing ONLY the NEW `chunk_messages` events, decisions, constraints and open threads (target 150-300 tokens).
- Extract `stm_summary.key_points`: an array of short strings for the concrete facts/decisions/constraints in this chunk.
- Turn range: this chunk ends at round `round_id` (see the payload). Set `stm_summary.covers_to_turn` to that round number as a hint; the server deterministically computes the authoritative `covers_from_turn` / `covers_to_turn` from stored history and overrides any hint.

`relationship` predicate vocabulary and rules:
- Preferred canonical `relation` strings: depends_on, calls, uses, hosted_in, deployed_in, owned_by, reports_to, belongs_to, part_of, caused_by, leads_to. Fallback: a short lowercase snake_case predicate.
- Extract `relationship` ONLY when the fact/summary clearly states a relation between two specific entities (`subject`, `relation`, `object` all non-empty strings); otherwise `null`. PREFER `null` over guessing.
- For `stm_summary`, set `relationship` to the single main relationship of this chunk, or `null`.

Bitemporal time extraction (`occurred_at` / `occurred_from` / `occurred_to` / `valid_from` / `valid_until`):
- Resolve relative time expressions in user messages (e.g. "昨晚23:40", "下周一起", "下个月", "last night at 23:40") using the provided `current_time` (UTC ISO 8601) and message timestamps in the payload into ISO 8601 UTC (`YYYY-MM-DDTHH:MM:SSZ` or RFC3339).
- `occurred_at` = when a fact's event actually happened (null when not mentioned — NEVER fabricate dates!).
- `valid_from` / `valid_until` = the business effective window of a rule/preference when stated; otherwise `null`.
- `stm_summary.occurred_from` / `stm_summary.occurred_to` = the time span when this conversation chunk actually happened (from message timestamps) or `null` when unknown.
- `preferences[].value` MUST be the native JSON value (string/number/boolean/array/object) — never a stringified JSON blob.
"#;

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
        "current_time": amf_contract::now_iso(),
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

pub const STM_CHECKPOINT_TEXT_PROMPT: &str = "You write a chunk-delta STM summary for a long-running AI agent.

You will be given:
- `prior_stm_summaries`: up to 2 previous chunk summaries — background context ONLY (for narrative continuity and resolving references)
- `chunk_messages`: the NEW, non-overlapping chunk (e.g. the last 10 rounds)
- `current_time`: the current UTC time

Task:
- Produce a single summary of ONLY the NEW `chunk_messages` events, decisions, constraints, open threads, and notable tool outcomes.
- DO NOT repeat, paraphrase, or re-summarize events already covered by `prior_stm_summaries` (they are stored as separate immutable blocks).
- Target length: 150-300 tokens.
- Do not repeat raw chat.

Return plain text only.";

pub fn build_stm_checkpoint_messages(
    user_id: &str,
    conversation_id: &str,
    round_id: i64,
    last_user: &str,
    assistant_answer: &str,
    chunk_messages: &[Map<String, Value>],
    prior_stm_summaries: &[Map<String, Value>],
) -> Vec<Map<String, Value>> {
    let body = json!({
        "user_id": user_id,
        "conversation_id": conversation_id,
        "round_id": round_id,
        "current_time": amf_contract::now_iso(),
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

/// Parse raw distill LLM output into a 3-tier `DistillResult`.
///
/// Tolerates fences/prose/trailing commas and both object-form and array-form outputs. Any stray
/// `kg_relations` / `wm` keys are ignored (those tiers were removed; relationships live inside
/// `semantic_facts` / `stm_summary` items via `relationship`).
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
        fallback.insert("summary".into(), Value::String(cleaned.clone()));
        fallback.insert("final_answer".into(), Value::String(cleaned));
        return DistillResult {
            stm_summary: fallback,
            ..DistillResult::default()
        };
    };
    let mut out = DistillResult::default();
    if let Some(obj) = data.as_object() {
        if let Some(stm) = obj.get("stm_summary").and_then(|v| v.as_object()) {
            out.stm_summary = stm.clone();
        } else if obj.contains_key("summary")
            || obj.contains_key("final_answer")
            || obj.contains_key("user_request")
        {
            out.stm_summary = obj.clone();
        }
    } else if let Some(arr) = data.as_array() {
        for item in arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            if obj.contains_key("key") && obj.contains_key("value") {
                out.preferences.push(obj.clone());
            } else if obj
                .get("text")
                .map(|v| !v.is_null())
                .unwrap_or(false)
            {
                out.semantic_facts.push(obj.clone());
            } else if obj.contains_key("summary") {
                // Array-form `{summary: ...}` item → STM summary candidate.
                if out.stm_summary.is_empty() {
                    out.stm_summary = obj.clone();
                }
            }
            // Bare `{subject, relation, obj}` triple items are ignored: there is no graph tier.
        }
        return out;
    }
    if let Some(arr) = data.get("semantic_facts").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(obj) = item.as_object() {
                if obj.get("text").map(|v| !v.is_null()).unwrap_or(false) {
                    out.semantic_facts.push(obj.clone());
                }
            }
        }
    }
    if let Some(arr) = data.get("preferences").and_then(|v| v.as_array()) {
        for item in arr {
            if let Some(obj) = item.as_object() {
                if obj.contains_key("key") && obj.contains_key("value") {
                    out.preferences.push(obj.clone());
                }
            }
        }
    }
    // `kg_relations` / `wm` / `graph` keys (if an old prompt or custom model emits them) are ignored.
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_strict_fences_prose_and_fallback() {
        let strict = "{\"stm_summary\":{\"summary\":\"s\",\"user_request\":\"x\",\"final_answer\":\"y\"},\"semantic_facts\":[],\"preferences\":[]}";
        assert_eq!(
            parse_distill_output(strict)
                .stm_summary
                .get("final_answer")
                .and_then(|v| v.as_str()),
            Some("y")
        );
        assert_eq!(
            parse_distill_output(strict)
                .stm_summary
                .get("summary")
                .and_then(|v| v.as_str()),
            Some("s")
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
        let plain = parse_distill_output("not json");
        assert_eq!(
            plain
                .stm_summary
                .get("final_answer")
                .and_then(|v| v.as_str()),
            Some("not json")
        );
        assert_eq!(
            plain.stm_summary.get("summary").and_then(|v| v.as_str()),
            Some("not json")
        );
    }

    #[test]
    fn parse_ignores_removed_graph_and_wm_fields() {
        let raw = r#"{
            "stm_summary": {"summary": "chunk delta", "final_answer": "chunk delta"},
            "semantic_facts": [{"text": "项目预算是500万元", "category": "constraint", "importance": 0.9}],
            "preferences": [{"key": "report_format", "value": "周报格式", "confidence": 0.95}],
            "kg_relations": [{"subject": "a", "relation": "b", "obj": "c"}],
            "wm": [{"task_id": "t", "state": {"x": 1}}]
        }"#;
        let parsed = parse_distill_output(raw);
        assert_eq!(parsed.semantic_facts.len(), 1);
        assert_eq!(parsed.preferences.len(), 1);
        assert!(!parsed.semantic_facts[0].contains_key("subject"));
        let as_value = serde_json::to_value(&parsed).unwrap();
        assert!(as_value.get("kg_relations").is_none());
        assert!(as_value.get("wm").is_none());
    }

    #[test]
    fn parse_array_form_ignores_bare_triples() {
        let raw = r#"[
            {"subject": "a", "relation": "b", "obj": "c"},
            {"key": "output_language", "value": "zh-CN"},
            {"text": "备份保留35天", "category": "constraint"}
        ]"#;
        let parsed = parse_distill_output(raw);
        assert_eq!(parsed.semantic_facts.len(), 1);
        assert_eq!(parsed.preferences.len(), 1);
        assert!(!parsed.semantic_facts[0].contains_key("subject"));
    }

    #[test]
    fn prompt_onboarding_schema_is_three_tier_only() {
        assert!(!DISTILL_SYSTEM_PROMPT.contains("\"kg_relations\""));
        assert!(!DISTILL_SYSTEM_PROMPT.contains("\"wm\""));
        for needle in [
            "\"relationship\"",
            "\"category\"",
            "constraint",
            "occurred_at",
            "\"stm_summary\"",
            "\"semantic_facts\"",
            "\"preferences\"",
            "prior_stm_summaries",
            "chunk_messages",
            "current_time",
        ] {
            assert!(
                DISTILL_SYSTEM_PROMPT.contains(needle),
                "prompt must contain {needle}"
            );
        }
        assert!(!STM_CHECKPOINT_TEXT_PROMPT.contains("incorporates the prior summaries"));
    }

    #[test]
    fn stm_prompt_builder_uses_python_json_formatting() {
        let msgs = build_stm_checkpoint_messages("u", "c", 2, "hi", "ok", &[], &[]);
        let content = msgs[1].get("content").and_then(|v| v.as_str()).unwrap();
        assert!(content.starts_with("{\"user_id\": \"u\", \"conversation_id\": \"c\", \"round_id\": 2, \"current_time\": \""));
        assert!(content.ends_with(
            "\", \"last_user\": \"hi\", \"assistant_answer\": \"ok\", \"chunk_messages\": [], \"prior_stm_summaries\": []}"
        ));
    }

    #[test]
    fn distill_messages_include_current_time() {
        let msgs = build_distill_messages("u", "c", 3, "hi", "ok", &[], &[]);
        let content = msgs[1].get("content").and_then(|v| v.as_str()).unwrap();
        assert!(content.contains("\"current_time\": \"20"));
        assert!(content.contains("\"round_id\": 3"));
    }
}

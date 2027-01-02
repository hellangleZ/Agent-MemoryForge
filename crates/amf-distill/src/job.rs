use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DistillJob {
    pub job_id: String,
    #[serde(default)]
    pub attempt: i64,
    pub tenant_id: String,
    pub workspace_id: String,
    pub user_id: String,
    pub conversation_id: String,
    #[serde(default)]
    pub round_id: i64,
    pub messages: Vec<Map<String, Value>>,
    #[serde(default)]
    pub last_user: String,
    #[serde(default)]
    pub assistant_answer: String,
    #[serde(default = "default_created_at_s")]
    pub created_at_s: f64,
    #[serde(default)]
    pub prior_stm_summaries: Vec<Map<String, Value>>,
    #[serde(default)]
    pub chunk_rounds: Option<i64>,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub content_hash: Option<String>,
}

impl DistillJob {
    pub fn to_json(&self) -> Result<String, serde_json::Error> {
        // Python `json.dumps(asdict(self), ensure_ascii=False)` uses separators `", "` and `": "`.
        // Emitting the same separators keeps Redis list payloads byte-identical for LREM dedupe/ack
        // when Python and Rust workers share the same queue.
        let compact = serde_json::to_vec(self)?;
        let with_spaces = python_json_separators(&compact);
        Ok(String::from_utf8(with_spaces)
            .unwrap_or_else(|_| String::from_utf8_lossy(&compact).into_owned()))
    }

    pub fn from_json(raw: &[u8]) -> Result<Self, serde_json::Error> {
        // Accept extended envelopes (enqueued_at / created_at / metadata) while keeping
        // serialization byte-identical to Python's DistillJob dataclass for LREM/ack parity.
        let mut v: Value = serde_json::from_slice(raw)?;
        if let Some(obj) = v.as_object_mut() {
            if !obj.contains_key("created_at_s") {
                if let Some(c) = obj.get("created_at").and_then(|x| x.as_f64()) {
                    obj.insert("created_at_s".into(), Value::from(c));
                } else if let Some(c) = obj.get("enqueued_at").and_then(|x| x.as_f64()) {
                    obj.insert("created_at_s".into(), Value::from(c));
                }
            }
        }
        serde_json::from_value(v)
    }
}

fn default_created_at_s() -> f64 {
    chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0
}

fn python_json_separators(compact: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(compact.len() + 32);
    let mut in_str = false;
    let mut escaped = false;
    for &b in compact {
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
    out
}

pub fn content_fingerprint(
    messages: &[Map<String, Value>],
    last_user: &str,
    assistant_answer: &str,
    chunk_rounds: Option<i64>,
) -> String {
    let mut payload = Map::new();
    payload.insert(
        "assistant_answer".into(),
        Value::String(assistant_answer.to_string()),
    );
    if let Some(n) = chunk_rounds {
        payload.insert("chunk_rounds".into(), Value::from(n));
    }
    payload.insert("last_user".into(), Value::String(last_user.to_string()));
    payload.insert(
        "messages".into(),
        Value::Array(messages.iter().cloned().map(Value::Object).collect()),
    );
    let canonical = canonical_json(&Value::Object(payload));
    hex_short(&canonical)
}

pub fn stable_job_id(
    tenant_id: &str,
    workspace_id: &str,
    conversation_id: &str,
    round_id: i64,
    content_hash: Option<&str>,
) -> String {
    let mut parts = vec![
        tenant_id.to_string(),
        workspace_id.to_string(),
        conversation_id.to_string(),
        round_id.to_string(),
    ];
    if let Some(hash) = content_hash.filter(|s| !s.is_empty()) {
        parts.push(hash.to_string());
    }
    hex_short(&parts.join("|"))
}

#[allow(clippy::too_many_arguments)]
pub fn new_job(
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    conversation_id: &str,
    round_id: i64,
    messages: Vec<Map<String, Value>>,
    last_user: &str,
    assistant_answer: &str,
    prior_stm_summaries: Option<Vec<Map<String, Value>>>,
    chunk_rounds: Option<i64>,
    trace_id: Option<String>,
    use_stable_id: bool,
) -> DistillJob {
    let content_hash = content_fingerprint(&messages, last_user, assistant_answer, chunk_rounds);
    let job_id = if use_stable_id {
        stable_job_id(
            tenant_id,
            workspace_id,
            conversation_id,
            round_id,
            Some(&content_hash),
        )
    } else {
        uuid::Uuid::new_v4().simple().to_string()
    };
    DistillJob {
        job_id,
        attempt: 0,
        tenant_id: tenant_id.to_string(),
        workspace_id: workspace_id.to_string(),
        user_id: user_id.to_string(),
        conversation_id: conversation_id.to_string(),
        round_id,
        messages,
        last_user: last_user.to_string(),
        assistant_answer: assistant_answer.to_string(),
        created_at_s: chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0,
        prior_stm_summaries: prior_stm_summaries.unwrap_or_default(),
        chunk_rounds,
        trace_id,
        content_hash: Some(content_hash),
    }
}

fn hex_short(s: &str) -> String {
    let digest = Sha256::digest(s.as_bytes());
    hex_encode(&digest[..16])
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

fn canonical_json(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_default(),
        Value::Array(arr) => {
            let inner: Vec<String> = arr.iter().map(canonical_json).collect();
            format!("[{}]", inner.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let inner: Vec<String> = keys
                .into_iter()
                .map(|k| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(k).unwrap_or_default(),
                        canonical_json(&map[k])
                    )
                })
                .collect();
            format!("{{{}}}", inner.join(","))
        }
    }
}

/// Candidate semantic fact produced by the distill LLM (3-tier schema: `preferences`, `semantic`, `stm`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SemanticFact {
    pub text: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub importance: f64,
    #[serde(default)]
    pub tags: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PreferenceCandidate {
    pub key: String,
    pub value: Value,
    #[serde(default)]
    pub confidence: f64,
}

/// Distill LLM output for the 3-tier memory schema (`preferences`, `semantic`, `stm` only).
///
/// There is intentionally NO `kg_relations` / `graph` / `wm` field: relationships are carried
/// inside `semantic_facts` / `stm_summary` items via the nullable `relationship` object.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DistillResult {
    #[serde(default)]
    pub stm_summary: Map<String, Value>,
    #[serde(default)]
    pub semantic_facts: Vec<Map<String, Value>>,
    #[serde(default)]
    pub preferences: Vec<Map<String, Value>>,
}

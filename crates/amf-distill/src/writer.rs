use amf_contract::{
    BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, RebuildRequest,
    RetrieveData, RetrieveRequest, SearchRequest, StatsRequest, WriteRequest,
};
use serde_json::{Map, Value};
use std::sync::Arc;

/// HTTP `MemoryBackend` mirroring Python's `MemoryClient(base_url)` for the standalone distill worker.
pub struct HttpMemoryBackend {
    base_url: String,
    client: reqwest::Client,
    service_key: Option<String>,
}

impl HttpMemoryBackend {
    pub fn new(base_url: &str) -> anyhow::Result<Self> {
        let service_key = std::env::var("MEMORY_SERVICE_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("AGENT_MEMORY_SERVICE_API_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
            service_key,
        })
    }

    pub fn set_service_key(&mut self, key: Option<String>) {
        self.service_key = key;
    }

    async fn post<T: serde::Serialize>(&self, path: &str, body: &T) -> Result<Value, BackendError> {
        let mut req = self
            .client
            .post(format!("{}{}", self.base_url, path))
            .json(body);
        if let Some(k) = &self.service_key {
            req = req.header("x-agent-memory-service-key", k.as_str());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| BackendError::unavailable(format!("memory service unreachable: {e}")))?;
        let status = resp.status();
        let val: Value = resp.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let detail = val
                .get("detail")
                .and_then(|d| d.as_str())
                .unwrap_or("memory service error");
            return Err(BackendError::new(status.as_u16(), detail.to_string()));
        }
        if val.get("status").and_then(|s| s.as_str()) == Some("success") {
            return Ok(val.get("data").cloned().unwrap_or(Value::Null));
        }
        Ok(val)
    }
}

#[async_trait::async_trait]
impl MemoryBackend for HttpMemoryBackend {
    fn name(&self) -> &str {
        "http_memory_service"
    }
    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        let mut body = serde_json::to_value(&req)?;
        // `amf-api`'s service-key path forbids non-self `actor_user_id` overrides
        // (`sanitize_client_actor_fields`). User ownership is conveyed via `user_id` / metadata
        // and `scope_service_body` derives server-side `actor_user_id`/`actor_role`.
        if self.service_key.is_some() {
            if let Some(obj) = body.as_object_mut() {
                obj.remove("actor_user_id");
                obj.remove("actor_role");
            }
        }
        self.post("/v1/memory/write", &body).await
    }
    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/search", &req).await
    }
    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/read", &req).await
    }
    async fn get(&self, req: GetRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/get", &req).await
    }
    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/delete", &req).await
    }
    async fn stats(&self, tenant_id: &str, workspace_id: &str) -> Result<Value, BackendError> {
        self.post(
            "/v1/memory/stats",
            &StatsRequest {
                tenant_id: tenant_id.to_string(),
                workspace_id: workspace_id.to_string(),
                actor_user_id: None,
                actor_role: None,
            },
        )
        .await
    }
    async fn rebuild_index(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Result<Value, BackendError> {
        self.post(
            "/v1/memory/index/rebuild",
            &RebuildRequest {
                tenant_id: tenant_id.to_string(),
                workspace_id: workspace_id.to_string(),
            },
        )
        .await
    }
    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        let val = self.post("/v1/memory/retrieve", &req).await?;
        serde_json::from_value(val).map_err(|e| BackendError::internal(e.to_string()))
    }
    async fn status(&self) -> Value {
        let mut req = self
            .client
            .get(format!("{}/v1/memory/status", self.base_url));
        if let Some(k) = &self.service_key {
            req = req.header("x-agent-memory-service-key", k.as_str());
        }
        match req.send().await {
            Ok(r) => r.json().await.unwrap_or(Value::Null),
            Err(e) => serde_json::json!({"status": "unavailable", "error": e.to_string()}),
        }
    }
}

use crate::{
    job::{DistillJob, DistillResult},
    safety::{
        allows_durable_distill_from_user_messages, is_safe_preference,
        should_persist_distilled_memory,
    },
};

fn env_bool(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
        .unwrap_or(default)
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

static RESPONSE_PREF_KEY_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(
    || {
        regex::Regex::new(r"(?i)(answer|reply|response|language|locale|style|tone|format|verbosity|concise|brief|lang|回答|回复|语言|风格|格式|语气|长短)").unwrap()
    },
);
static RESPONSE_PREF_TEXT_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(
    || {
        regex::Regex::new(
            r"(?i)((以后|后续|之后|接下来|always|future|from now on).{0,24}(回答|回复|respond|reply|answer)|(回答|回复|respond|reply|answer).{0,32}(中文|英文|短句|简短|简洁|精简|风格|格式|语气|language|style|tone|format|concise|brief|short)|(中文|英文|短句|简短|简洁|精简|language|style|tone|format|concise|brief|short).{0,32}(回答|回复|respond|reply|answer))",
        )
        .unwrap()
    },
);

fn is_response_pref_key_python(key: &str) -> bool {
    RESPONSE_PREF_KEY_RE.is_match(key)
}

fn is_response_pref_text(text: &str, preferences: &[(String, String)]) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if RESPONSE_PREF_TEXT_RE.is_match(t) {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    for (key, value) in preferences {
        let v = value.trim();
        if v.is_empty() {
            continue;
        }
        if !lower.contains(&v.to_ascii_lowercase()) {
            continue;
        }
        if is_response_pref_key_python(key) || RESPONSE_PREF_TEXT_RE.is_match(&format!("回答 {v}"))
        {
            return true;
        }
    }
    false
}

fn is_user_response_pref_relation(
    subject: &str,
    relation: &str,
    obj: &str,
    preferences: &[(String, String)],
) -> bool {
    let subj = subject.trim().to_ascii_lowercase();
    if !matches!(
        subj.as_str(),
        "user" | "users" | "用户" | "客户" | "tenant_user" | "end_user"
    ) {
        return false;
    }
    if is_response_pref_key_python(relation) {
        return true;
    }
    is_response_pref_text(&format!("{relation} {obj}"), preferences)
}

pub fn job_user_messages(job: &DistillJob) -> Vec<String> {
    let mut out = Vec::new();
    let last = job.last_user.trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    for m in &job.messages {
        if m.get("role").and_then(|v| v.as_str()) == Some("user") {
            let text = m
                .get("content")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !text.is_empty() {
                out.push(text);
            }
        }
    }
    out
}

fn str_field(map: &Map<String, Value>, key: &str) -> String {
    match map.get(key) {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Null) | None => String::new(),
        Some(other) => other.to_string(),
    }
}

pub async fn store_distilled_memories(
    backend: Arc<dyn MemoryBackend>,
    job: &DistillJob,
    result: &DistillResult,
) -> anyhow::Result<Value> {
    let semantic_min_importance = env_f64("MEMORY_DISTILL_SEMANTIC_MIN_IMPORTANCE", 0.6);
    let require_user_grounding = env_bool("MEMORY_DISTILL_REQUIRE_USER_GROUNDING", true);
    let graph_min_confidence = env_f64("MEMORY_DISTILL_GRAPH_MIN_CONFIDENCE", 0.6);
    let store_prefs = env_bool("MEMORY_DISTILL_STORE_PREFERENCES", true);
    let pref_require_confirm = env_bool("MEMORY_DISTILL_PREFERENCE_REQUIRE_CONFIRMATION", false);
    let pref_min_conf = env_f64("MEMORY_DISTILL_PREFERENCE_MIN_CONFIDENCE", 0.8);

    let user_messages = job_user_messages(job);
    let user_refs: Vec<&str> = user_messages.iter().map(String::as_str).collect();
    let allow_durable = allows_durable_distill_from_user_messages(user_refs.iter().copied());
    let pref_candidates: Vec<(String, String)> = result
        .preferences
        .iter()
        .map(|p| (str_field(p, "key"), str_field(p, "value")))
        .collect();

    let mut written = Map::new();
    for k in ["stm", "semantic", "preferences", "graph"] {
        written.insert(k.into(), Value::from(0));
    }
    let mut skipped: Map<String, Value> = Map::new();
    let bump = |m: &mut Map<String, Value>, key: &str| {
        let next = m.get(key).and_then(|v| v.as_i64()).unwrap_or(0) + 1;
        m.insert(key.to_string(), Value::from(next));
    };
    let write = |tier: &str,
                 scope: &str,
                 target: &str,
                 content: String,
                 metadata: Map<String, Value>,
                 key: Option<String>,
                 value: Option<Value>,
                 subject: Option<String>,
                 relation: Option<String>,
                 obj: Option<String>| {
        let b = backend.clone();
        let t = tier.to_string();
        let s = scope.to_string();
        let tgt = target.to_string();
        let conv = job.conversation_id.clone();
        let u = job.user_id.clone();
        async move {
            b.write(WriteRequest {
                tenant_id: job.tenant_id.clone(),
                workspace_id: job.workspace_id.clone(),
                tier: t,
                scope: s,
                content,
                metadata,
                target: Some(tgt),
                conversation_id: Some(conv),
                task_id: None,
                user_id: Some(u.clone()),
                key,
                value,
                subject,
                relation,
                obj,
                state: None,
                ttl_s: None,
                actor_user_id: Some(u),
                actor_role: Some("user".into()),
            })
            .await
        }
    };

    if !result.stm_summary.is_empty() {
        let mut content = str_field(&result.stm_summary, "final_answer");
        if content.is_empty() {
            content = str_field(&result.stm_summary, "user_request");
        }
        if content.is_empty() {
            content = "(empty summary)".into();
        }
        let mut meta = Map::new();
        meta.insert("user_id".into(), Value::String(job.user_id.clone()));
        meta.insert(
            "conversation_id".into(),
            Value::String(job.conversation_id.clone()),
        );
        meta.insert("round_id".into(), Value::from(job.round_id));
        meta.insert("source".into(), Value::String("distill".into()));
        meta.insert(
            "stm_summary".into(),
            Value::Object(result.stm_summary.clone()),
        );
        if should_persist_distilled_memory(&content, &meta, &user_refs, false) {
            write(
                "stm",
                "conversation",
                "stm",
                content,
                meta,
                None,
                None,
                None,
                None,
                None,
            )
            .await?;
            bump(&mut written, "stm");
        } else {
            bump(&mut skipped, "stm.safety_filter");
        }
    } else {
        bump(&mut skipped, "stm.empty_candidate");
    }

    if allow_durable {
        for fact in &result.semantic_facts {
            let text = str_field(fact, "text");
            if text.is_empty() {
                bump(&mut skipped, "semantic.empty_text");
                continue;
            }
            let importance = fact
                .get("importance")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if importance < semantic_min_importance {
                bump(&mut skipped, "semantic.low_importance");
                continue;
            }
            let mut meta = Map::new();
            meta.insert("user_id".into(), Value::String(job.user_id.clone()));
            meta.insert(
                "conversation_id".into(),
                Value::String(job.conversation_id.clone()),
            );
            meta.insert("round_id".into(), Value::from(job.round_id));
            meta.insert("source".into(), Value::String("distill".into()));
            meta.insert("importance".into(), Value::from(importance));
            if let Some(tags) = fact.get("tags").cloned() {
                meta.insert("tags".into(), tags);
            }
            let pref_like = is_response_pref_text(&text, &pref_candidates);
            if pref_like {
                bump(&mut skipped, "semantic.response_preference");
            } else if !should_persist_distilled_memory(
                &text,
                &meta,
                &user_refs,
                require_user_grounding,
            ) {
                bump(&mut skipped, "semantic.safety_filter");
            } else {
                write(
                    "semantic", "project", "daily", text, meta, None, None, None, None, None,
                )
                .await?;
                bump(&mut written, "semantic");
            }
        }
    } else if !result.semantic_facts.is_empty() {
        bump(&mut skipped, "semantic.durable_not_allowed");
    }

    if allow_durable && store_prefs && !pref_require_confirm {
        for pref in &result.preferences {
            let key = str_field(pref, "key");
            if key.is_empty() {
                bump(&mut skipped, "preferences.empty_key");
                continue;
            }
            let value = pref.get("value").cloned().unwrap_or(Value::Null);
            let conf = pref
                .get("confidence")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if conf < pref_min_conf {
                bump(&mut skipped, "preferences.low_confidence");
                continue;
            }
            if !is_safe_preference(&key, &value) {
                bump(&mut skipped, "preferences.unsafe");
                continue;
            }
            let candidate = format!("{key}: {}", value.as_str().unwrap_or(""));
            let grounded_direct = should_persist_distilled_memory(
                &candidate,
                pref,
                &user_refs,
                require_user_grounding,
            );
            // Python `_preference_has_user_evidence` fallback: normalized preference keys
            // (e.g. `answer_style`) are not necessarily present in the user's message, so if
            // `key: value` fails grounding, retry with `value` alone.
            let value_text = value
                .as_str()
                .map(str::trim)
                .map(str::to_string)
                .unwrap_or_else(|| {
                    if value.is_null() {
                        String::new()
                    } else {
                        value.to_string()
                    }
                });
            let grounded_value_only = !value_text.is_empty()
                && should_persist_distilled_memory(
                    &value_text,
                    pref,
                    &user_refs,
                    require_user_grounding,
                );
            if !grounded_direct && !grounded_value_only {
                bump(&mut skipped, "preferences.no_user_evidence");
                continue;
            }
            let mut meta = Map::new();
            meta.insert("user_id".into(), Value::String(job.user_id.clone()));
            meta.insert("key".into(), Value::String(key.clone()));
            meta.insert("value".into(), value.clone());
            meta.insert("confidence".into(), Value::from(conf));
            meta.insert("source".into(), Value::String("distill".into()));
            meta.insert(
                "conversation_id".into(),
                Value::String(job.conversation_id.clone()),
            );
            meta.insert("round_id".into(), Value::from(job.round_id));
            write(
                "preferences",
                "user",
                "preferences",
                candidate,
                meta,
                Some(key),
                Some(value),
                None,
                None,
                None,
            )
            .await?;
            bump(&mut written, "preferences");
        }
    }

    if allow_durable {
        for rel in &result.kg_relations {
            let subject = str_field(rel, "subject");
            let relation = str_field(rel, "relation");
            let obj = str_field(rel, "obj");
            if subject.is_empty() || relation.is_empty() || obj.is_empty() {
                bump(&mut skipped, "graph.incomplete_relation");
                continue;
            }
            let conf = rel
                .get("confidence")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            if conf < graph_min_confidence {
                bump(&mut skipped, "graph.low_confidence");
                continue;
            }
            if is_user_response_pref_relation(&subject, &relation, &obj, &pref_candidates) {
                bump(&mut skipped, "graph.response_preference");
                continue;
            }
            let rel_text = format!("{subject} -[{relation}]-> {obj}");
            let mut meta = Map::new();
            meta.insert("subject".into(), Value::String(subject.clone()));
            meta.insert("relation".into(), Value::String(relation.clone()));
            meta.insert("obj".into(), Value::String(obj.clone()));
            meta.insert("source".into(), Value::String("distill".into()));
            meta.insert(
                "conversation_id".into(),
                Value::String(job.conversation_id.clone()),
            );
            meta.insert("round_id".into(), Value::from(job.round_id));
            if !should_persist_distilled_memory(
                &format!("{subject} {obj}"),
                &meta,
                &user_refs,
                require_user_grounding,
            ) {
                bump(&mut skipped, "graph.safety_filter");
                continue;
            }
            write(
                "graph",
                "project",
                "graph",
                rel_text,
                meta,
                None,
                None,
                Some(subject),
                Some(relation),
                Some(obj),
            )
            .await?;
            bump(&mut written, "graph");
        }
    }

    Ok(serde_json::json!({
        "job_id": job.job_id,
        "round_id": job.round_id,
        "tenant_id": job.tenant_id,
        "workspace_id": job.workspace_id,
        "conversation_id": job.conversation_id,
        "allow_durable_distill": allow_durable,
        "written": Value::Object(written),
        "skipped": Value::Object(skipped),
    }))
}

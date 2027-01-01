use amf_contract::{
    BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, RebuildRequest,
    RetrieveData, RetrieveRequest, SearchRequest, StatsRequest, WriteRequest,
};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::sync::{Arc, OnceLock};
use tokio::sync::Semaphore;

/// HTTP `MemoryBackend` mirroring Python's `MemoryClient(base_url)` for the standalone distill worker.
///
/// Auth rules:
/// - Service key is sent in `x-agent-memory-service-key` (never logged).
/// - User JWTs are never sent to `/v1/memory/*` alongside service key. Explicit
///   `MEMORY_DISTILL_SERVICE_URL` / `MEMORY_SERVICE_URL` is a trusted internal service endpoint.
/// - For JWT-mode deployments (`MEMORY_DISTILL_SERVICE_TOKEN` or explicit `bearer` auth), sends
///   `Authorization: Bearer <jwt>` and `x-workspace-id`.
pub struct HttpMemoryBackend {
    base_url: String,
    client: reqwest::Client,
    service_key: Option<String>,
    bearer_token: Option<String>,
}

impl HttpMemoryBackend {
    pub fn new(base_url: &str) -> anyhow::Result<Self> {
        Self::with_service_key(base_url, None)
    }

    pub fn with_service_key(base_url: &str, service_key: Option<String>) -> anyhow::Result<Self> {
        let service_key = service_key
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("MEMORY_SERVICE_API_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| {
                std::env::var("AGENT_MEMORY_SERVICE_API_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let bearer_token = std::env::var("MEMORY_DISTILL_SERVICE_TOKEN")
            .ok()
            .or_else(|| std::env::var("AGENT_MEMORY_GATEWAY_ACCESS_TOKEN").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let timeout_s = std::env::var("MEMORY_DISTILL_HTTP_TIMEOUT_S")
            .ok()
            .and_then(|s| s.trim().parse::<f64>().ok())
            .unwrap_or(30.0)
            .clamp(1.0, 300.0);
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(timeout_s))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client,
            service_key,
            bearer_token,
        })
    }

    pub fn set_service_key(&mut self, key: Option<String>) {
        self.service_key = key;
    }

    fn build_request(
        &self,
        method: reqwest::Method,
        path: &str,
        workspace_id: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}{}", self.base_url, path);
        let mut req = self.client.request(method, url);
        if let Some(k) = &self.service_key {
            // Service-key auth only; never attach a user JWT alongside the internal service key.
            req = req.header("x-agent-memory-service-key", k.as_str());
        } else if let Some(tok) = &self.bearer_token {
            req = req.bearer_auth(tok);
            if let Some(ws) = workspace_id {
                req = req.header("x-workspace-id", ws);
            }
        }
        req
    }

    async fn post<T: serde::Serialize>(
        &self,
        path: &str,
        body: &T,
        workspace_id: Option<&str>,
    ) -> Result<Value, BackendError> {
        let ws_owned = body
            .workspace_for_header()
            .or_else(|| workspace_id.map(str::to_string));
        let mut req = self
            .build_request(reqwest::Method::POST, path, ws_owned.as_deref())
            .json(body);
        if self.service_key.is_none() {
            if let Some(ws) = &ws_owned {
                req = req.header("x-workspace-id", ws);
            }
        }
        let resp = req
            .send()
            .await
            .map_err(|e| BackendError::unavailable(format!("memory service unreachable: {e}")))?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        let val: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if !status.is_success() {
            let detail = val
                .get("detail")
                .map(|d| {
                    d.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| d.to_string())
                })
                .unwrap_or_else(|| text.chars().take(300).collect());
            return Err(BackendError::new(status.as_u16(), detail));
        }
        if val.get("status").and_then(|s| s.as_str()) == Some("success") {
            return Ok(val.get("data").cloned().unwrap_or(Value::Null));
        }
        Ok(val)
    }
}

trait WorkspaceHeader {
    fn workspace_for_header(&self) -> Option<String>;
}

impl<T: serde::Serialize> WorkspaceHeader for T {
    fn workspace_for_header(&self) -> Option<String> {
        serde_json::to_value(self)
            .ok()
            .and_then(|v| {
                v.get("workspace_id")
                    .and_then(|w| w.as_str())
                    .map(str::to_string)
            })
            .filter(|s| !s.is_empty())
    }
}

#[async_trait::async_trait]
impl MemoryBackend for HttpMemoryBackend {
    fn name(&self) -> &str {
        "http_memory_service"
    }
    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        let mut body = serde_json::to_value(&req)?;
        // Python `MemoryClient.with_actor(actor_user_id=job.user_id, actor_role="user")` always sends
        // the acting user on `/v1/memory/write` (with `x-agent-memory-service-key` in the header);
        // Python `_resolve_private_owner` rejects private-tier writes that omit it with 403.
        if let Some(obj) = body.as_object_mut() {
            let actor = req
                .actor_user_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| req.user_id.clone().filter(|s| !s.trim().is_empty()))
                .or_else(|| {
                    obj.get("metadata")
                        .and_then(|m| m.get("user_id"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .filter(|s| !s.trim().is_empty())
                });
            if let Some(actor) = actor {
                obj.insert("actor_user_id".into(), Value::String(actor.clone()));
                let role = req
                    .actor_role
                    .clone()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "user".into());
                obj.insert("actor_role".into(), Value::String(role));
            }
            let owner = req
                .user_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    obj.get("metadata")
                        .and_then(|m| m.get("user_id"))
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .filter(|s| !s.trim().is_empty())
                });
            if let Some(uid) = owner {
                if !req
                    .user_id
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("")
                    .is_empty()
                {
                    obj.insert("user_id".into(), Value::String(uid.clone()));
                }
                let mut meta = obj
                    .get("metadata")
                    .and_then(|m| m.as_object())
                    .cloned()
                    .unwrap_or_default();
                meta.entry("user_id".to_string())
                    .or_insert_with(|| Value::String(uid));
                obj.insert("metadata".into(), Value::Object(meta));
            }
        }
        self.post("/v1/memory/write", &body, Some(&req.workspace_id))
            .await
    }
    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/search", &req, Some(&req.workspace_id))
            .await
    }
    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/read", &req, Some(&req.workspace_id))
            .await
    }
    async fn get(&self, req: GetRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/get", &req, Some(&req.workspace_id))
            .await
    }
    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError> {
        self.post("/v1/memory/delete", &req, Some(&req.workspace_id))
            .await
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
            Some(workspace_id),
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
            Some(workspace_id),
        )
        .await
    }
    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        let val = self
            .post("/v1/memory/retrieve", &req, Some(&req.workspace_id))
            .await?;
        serde_json::from_value(val).map_err(|e| BackendError::internal(e.to_string()))
    }
    async fn status(&self) -> Value {
        match self
            .build_request(reqwest::Method::GET, "/v1/memory/status", None)
            .send()
            .await
        {
            Ok(r) => r.json().await.unwrap_or(Value::Null),
            Err(e) => serde_json::json!({"status": "unavailable", "error": e.to_string()}),
        }
    }
}

use crate::job::{DistillJob, DistillResult};
use crate::safety::{
    allows_durable_distill_from_user_messages, is_safe_preference, should_persist_distilled_memory,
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

static RESPONSE_PREF_KEY_RE: OnceLock<regex::Regex> = OnceLock::new();
static RESPONSE_PREF_TEXT_RE: OnceLock<regex::Regex> = OnceLock::new();

fn response_pref_key_re() -> &'static regex::Regex {
    RESPONSE_PREF_KEY_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)(answer|reply|response|language|locale|style|tone|format|verbosity|concise|brief|lang|回答|回复|语言|风格|格式|语气|长短)").unwrap()
    })
}

fn response_pref_text_re() -> &'static regex::Regex {
    RESPONSE_PREF_TEXT_RE.get_or_init(|| {
        regex::Regex::new(r"(?i)((以后|后续|之后|接下来|always|future|from now on).{0,24}(回答|回复|respond|reply|answer)|(回答|回复|respond|reply|answer).{0,32}(中文|英文|短句|简短|简洁|精简|风格|格式|语气|language|style|tone|format|concise|brief|short)|(中文|英文|短句|简短|简洁|精简|language|style|tone|format|concise|brief|short).{0,32}(回答|回复|respond|reply|answer))").unwrap()
    })
}

fn is_response_pref_key(key: &str) -> bool {
    response_pref_key_re().is_match(key)
}

pub fn is_response_preference_text(text: &str, preferences: &[(String, String)]) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if response_pref_text_re().is_match(t) {
        return true;
    }
    let lower = t.to_lowercase();
    for (key, value) in preferences {
        let v = value.trim();
        if v.is_empty() {
            continue;
        }
        if lower.contains(&v.to_lowercase())
            && (is_response_pref_key(key) || response_pref_text_re().is_match(&format!("回答 {v}")))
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
    if !matches!(
        subject.trim().to_lowercase().as_str(),
        "user" | "users" | "用户" | "客户" | "tenant_user" | "end_user"
    ) {
        return false;
    }
    if is_response_pref_key(relation) {
        return true;
    }
    is_response_preference_text(&format!("{relation} {obj}"), preferences)
}

pub fn job_user_messages(job: &DistillJob) -> Vec<String> {
    let mut out = Vec::new();
    let last = job.last_user.trim();
    if !last.is_empty() {
        out.push(last.to_string());
    }
    for m in &job.messages {
        if m.get("role").and_then(|v| v.as_str()).unwrap_or("") == "user" {
            if let Some(s) = m.get("content").and_then(|v| v.as_str()) {
                let s = s.trim();
                if !s.is_empty() {
                    out.push(s.to_string());
                }
            }
        }
    }
    out
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.trim().to_string(),
        value @ Value::Number(_) | value @ Value::Bool(_) => value.to_string(),
        Value::Array(arr) => arr.iter().map(value_text).collect::<Vec<_>>().join(", "),
        _ => String::new(),
    }
}

fn str_field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key).map(value_text).unwrap_or_default()
}

fn num_field(map: &Map<String, Value>, key: &str) -> f64 {
    map.get(key)
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
        })
        .unwrap_or(0.0)
}

fn content_hash_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update(b"\x00");
    }
    to_hex(&h.finalize())
}

fn global_job_concurrency() -> usize {
    std::env::var("MEMORY_DISTILL_WRITE_CONCURRENCY")
        .or_else(|_| std::env::var("MEMORY_DISTILL_CONCURRENCY"))
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(8)
        .clamp(1, 128)
}

fn job_write_semaphore() -> &'static Semaphore {
    static SEM: OnceLock<Semaphore> = OnceLock::new();
    SEM.get_or_init(|| Semaphore::new(global_job_concurrency()))
}

async fn already_written(
    backend: &Arc<dyn MemoryBackend>,
    job: &DistillJob,
    tier: &str,
    dedupe_hash: &str,
) -> bool {
    // Search-based check catches semantic/graph append entries; STM read catches checkpoint text.
    if tier == "stm" {
        if let Ok(data) = backend
            .read(ReadRequest {
                tenant_id: job.tenant_id.clone(),
                workspace_id: job.workspace_id.clone(),
                tier: "stm".into(),
                conversation_id: Some(job.conversation_id.clone()),
                task_id: None,
                user_id: Some(job.user_id.clone()),
                key: None,
                query: None,
                limit: Some(50),
                top_k: None,
                scopes: None,
                actor_user_id: Some(job.user_id.clone()),
                actor_role: Some("user".into()),
            })
            .await
        {
            if stm_contains_hash(&data, dedupe_hash) {
                return true;
            }
        }
    }
    if let Ok(hits) = backend
        .search(SearchRequest {
            tenant_id: job.tenant_id.clone(),
            workspace_id: job.workspace_id.clone(),
            query: dedupe_hash.to_string(),
            top_k: 20,
            tiers: Some(vec![tier.to_string()]),
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            actor_user_id: Some(job.user_id.clone()),
            actor_role: Some("user".into()),
        })
        .await
    {
        if value_contains_dedupe(&hits, dedupe_hash) {
            return true;
        }
    }
    false
}

fn stm_contains_hash(data: &Value, hash: &str) -> bool {
    value_contains_dedupe(data, hash)
}

fn value_contains_dedupe(v: &Value, hash: &str) -> bool {
    match v {
        Value::Object(map) => {
            if map.get("distill_dedupe").and_then(|x| x.as_str()) == Some(hash) {
                return true;
            }
            map.values().any(|v| value_contains_dedupe(v, hash))
        }
        Value::Array(arr) => arr.iter().any(|v| value_contains_dedupe(v, hash)),
        _ => false,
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
        .filter_map(|p| {
            let k = str_field(p, "key");
            let v = value_text(p.get("value").unwrap_or(&Value::Null));
            if k.is_empty() && v.is_empty() {
                None
            } else {
                Some((k, v))
            }
        })
        .collect();

    let mut written = json!({"stm": 0, "semantic": 0, "preferences": 0, "graph": 0});
    let mut bump_written = |tier: &str| {
        written[tier] = Value::from(written[tier].as_i64().unwrap_or(0) + 1);
    };
    // Use a local helper map for skips to avoid closure borrow conflicts.
    let mut skip_counts: Map<String, Value> = Map::new();
    let mut add_skip = |key: &str, count: i64| {
        let cur = skip_counts.get(key).and_then(|v| v.as_i64()).unwrap_or(0);
        skip_counts.insert(key.to_string(), Value::from(cur + count));
    };

    let _permits = job_write_semaphore().acquire_many(1).await.ok();

    if result.stm_summary.is_empty() {
        add_skip("stm.empty_candidate", 1);
    } else {
        let mut content = str_field(&result.stm_summary, "final_answer");
        if content.is_empty() {
            content = str_field(&result.stm_summary, "user_request");
        }
        if content.is_empty() {
            content = "(empty summary)".into();
        }
        let mut stm_summary = result.stm_summary.clone();
        stm_summary.insert("conversation_id".into(), json!(job.conversation_id));
        stm_summary.insert("round_id".into(), json!(job.round_id));
        let mut meta = Map::new();
        meta.insert("user_id".into(), json!(job.user_id));
        meta.insert("conversation_id".into(), json!(job.conversation_id));
        meta.insert("round_id".into(), json!(job.round_id));
        meta.insert("source".into(), json!("distill"));
        meta.insert("stm_summary".into(), Value::Object(stm_summary));
        if should_persist_distilled_memory(&content, &meta, &user_refs, false) {
            let dedupe = content_hash_hex(&[
                &job.tenant_id,
                &job.workspace_id,
                &job.user_id,
                &job.conversation_id,
                &content,
            ]);
            meta.insert("distill_dedupe".into(), json!(dedupe));
            let mut nested = meta
                .get("stm_summary")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            nested.insert("distill_dedupe".into(), json!(dedupe));
            meta.insert("stm_summary".into(), Value::Object(nested));
            if !already_written(&backend, job, "stm", &dedupe).await {
                backend
                    .write(WriteRequest {
                        tenant_id: job.tenant_id.clone(),
                        workspace_id: job.workspace_id.clone(),
                        tier: "stm".into(),
                        scope: "conversation".into(),
                        content: content.clone(),
                        metadata: meta,
                        target: Some("stm".into()),
                        conversation_id: Some(job.conversation_id.clone()),
                        task_id: None,
                        user_id: Some(job.user_id.clone()),
                        key: None,
                        value: None,
                        subject: None,
                        relation: None,
                        obj: None,
                        state: None,
                        ttl_s: None,
                        actor_user_id: Some(job.user_id.clone()),
                        actor_role: Some("user".into()),
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            }
            bump_written("stm");
        } else {
            add_skip("stm.safety_filter", 1);
        }
    }

    if allow_durable {
        for fact in &result.semantic_facts {
            let text = str_field(fact, "text");
            if text.is_empty() {
                add_skip("semantic.empty_text", 1);
                continue;
            }
            let importance = num_field(fact, "importance");
            if importance < semantic_min_importance {
                add_skip("semantic.low_importance", 1);
                continue;
            }
            if is_response_preference_text(&text, &pref_candidates) {
                add_skip("semantic.response_preference", 1);
                continue;
            }
            let mut meta = Map::new();
            meta.insert("user_id".into(), json!(job.user_id));
            meta.insert("conversation_id".into(), json!(job.conversation_id));
            meta.insert("round_id".into(), json!(job.round_id));
            meta.insert("source".into(), json!("distill"));
            meta.insert("importance".into(), json!(importance));
            meta.insert(
                "tags".into(),
                fact.get("tags")
                    .cloned()
                    .filter(|v| v.is_array())
                    .unwrap_or_else(|| json!([])),
            );
            if !should_persist_distilled_memory(&text, &meta, &user_refs, require_user_grounding) {
                add_skip("semantic.safety_filter", 1);
                continue;
            }
            let dedupe = content_hash_hex(&[&job.tenant_id, &job.workspace_id, "semantic", &text]);
            meta.insert("distill_dedupe".into(), json!(dedupe));
            if !already_written(&backend, job, "semantic", &dedupe).await {
                backend
                    .write(WriteRequest {
                        tenant_id: job.tenant_id.clone(),
                        workspace_id: job.workspace_id.clone(),
                        tier: "semantic".into(),
                        scope: "project".into(),
                        content: text,
                        metadata: meta,
                        target: Some("daily".into()),
                        conversation_id: None,
                        task_id: None,
                        user_id: None,
                        key: None,
                        value: None,
                        subject: None,
                        relation: None,
                        obj: None,
                        state: None,
                        ttl_s: None,
                        actor_user_id: Some(job.user_id.clone()),
                        actor_role: Some("user".into()),
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            }
            bump_written("semantic");
        }
    } else if !result.semantic_facts.is_empty() {
        add_skip(
            "semantic.durable_not_allowed",
            result.semantic_facts.len() as i64,
        );
    }

    if allow_durable && store_prefs && !pref_require_confirm {
        for pref in &result.preferences {
            let key = str_field(pref, "key");
            if key.is_empty() {
                add_skip("preferences.empty_key", 1);
                continue;
            }
            let value = pref.get("value").cloned().unwrap_or(Value::Null);
            let conf = num_field(pref, "confidence");
            if conf < pref_min_conf {
                add_skip("preferences.low_confidence", 1);
                continue;
            }
            if !is_safe_preference(&key, &value) {
                add_skip("preferences.unsafe", 1);
                continue;
            }
            let val_text = value_text(&value);
            let grounded_direct = should_persist_distilled_memory(
                &format!("{key}: {}", value_text(&value)),
                pref,
                &user_refs,
                require_user_grounding,
            );
            let grounded_val = !val_text.is_empty()
                && should_persist_distilled_memory(
                    &val_text,
                    pref,
                    &user_refs,
                    require_user_grounding,
                );
            if !grounded_direct && !grounded_val {
                add_skip("preferences.no_user_evidence", 1);
                continue;
            }
            let mut meta = Map::new();
            meta.insert("user_id".into(), json!(job.user_id));
            meta.insert("key".into(), json!(key));
            meta.insert("value".into(), value.clone());
            meta.insert("confidence".into(), json!(conf));
            meta.insert("source".into(), json!("distill"));
            meta.insert("conversation_id".into(), json!(job.conversation_id));
            meta.insert("round_id".into(), json!(job.round_id));
            backend
                .write(WriteRequest {
                    tenant_id: job.tenant_id.clone(),
                    workspace_id: job.workspace_id.clone(),
                    tier: "preferences".into(),
                    scope: "user".into(),
                    content: format!("{key}: {val_text}"),
                    metadata: meta,
                    target: Some("preferences".into()),
                    conversation_id: None,
                    task_id: None,
                    user_id: Some(job.user_id.clone()),
                    key: Some(key.clone()),
                    value: Some(value),
                    subject: None,
                    relation: None,
                    obj: None,
                    state: None,
                    ttl_s: None,
                    actor_user_id: Some(job.user_id.clone()),
                    actor_role: Some("user".into()),
                })
                .await
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            bump_written("preferences");
        }
    } else if !result.preferences.is_empty() {
        if !allow_durable {
            add_skip(
                "preferences.durable_not_allowed",
                result.preferences.len() as i64,
            );
        } else if !store_prefs {
            add_skip("preferences.disabled", result.preferences.len() as i64);
        } else if pref_require_confirm {
            add_skip(
                "preferences.confirmation_required",
                result.preferences.len() as i64,
            );
        }
    }

    // Optional WM items emitted by a custom provider (`wm` list or stm_summary.wm with task_id).
    let wm_items: Vec<Map<String, Value>> = result.wm.clone();
    for wm in wm_items {
        let task_id = wm.get("task_id").map(value_text).unwrap_or_default();
        if task_id.is_empty() {
            add_skip("wm.missing_task_id", 1);
            continue;
        }
        let state = wm
            .get("state")
            .cloned()
            .unwrap_or(Value::Object(Map::new()));
        let mut meta = Map::new();
        meta.insert("user_id".into(), json!(job.user_id));
        meta.insert("task_id".into(), json!(task_id));
        meta.insert("state".into(), state.clone());
        meta.insert("source".into(), json!("distill"));
        let content = state.to_string();
        backend
            .write(WriteRequest {
                tenant_id: job.tenant_id.clone(),
                workspace_id: job.workspace_id.clone(),
                tier: "wm".into(),
                scope: "user".into(),
                content,
                metadata: meta,
                target: Some("wm".into()),
                conversation_id: None,
                task_id: Some(task_id),
                user_id: Some(job.user_id.clone()),
                key: None,
                value: None,
                subject: None,
                relation: None,
                obj: None,
                state: Some(state),
                ttl_s: wm.get("ttl_s").and_then(|v| v.as_i64()),
                actor_user_id: Some(job.user_id.clone()),
                actor_role: Some("user".into()),
            })
            .await
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
        add_skip("wm.written", 1);
    }

    if allow_durable {
        for rel in &result.kg_relations {
            let subject = str_field(rel, "subject");
            let relation = str_field(rel, "relation");
            let obj = str_field(rel, "obj");
            if subject.is_empty() || relation.is_empty() || obj.is_empty() {
                add_skip("graph.incomplete_relation", 1);
                continue;
            }
            let conf = num_field(rel, "confidence");
            if conf < graph_min_confidence {
                add_skip("graph.low_confidence", 1);
                continue;
            }
            if is_user_response_pref_relation(&subject, &relation, &obj, &pref_candidates) {
                add_skip("graph.response_preference", 1);
                continue;
            }
            let rel_text = format!("{subject} -[{relation}]-> {obj}");
            let mut meta = Map::new();
            meta.insert("subject".into(), json!(subject));
            meta.insert("relation".into(), json!(relation));
            meta.insert("obj".into(), json!(obj));
            meta.insert("source".into(), json!("distill"));
            meta.insert("conversation_id".into(), json!(job.conversation_id));
            meta.insert("round_id".into(), json!(job.round_id));
            if !should_persist_distilled_memory(
                &format!("{subject} {obj}"),
                &meta,
                &user_refs,
                require_user_grounding,
            ) {
                add_skip("graph.safety_filter", 1);
                continue;
            }
            let dedupe = content_hash_hex(&[
                &job.tenant_id,
                &job.workspace_id,
                "graph",
                &subject,
                &relation,
                &obj,
            ]);
            meta.insert("distill_dedupe".into(), json!(dedupe));
            if !already_written(&backend, job, "graph", &dedupe).await {
                backend
                    .write(WriteRequest {
                        tenant_id: job.tenant_id.clone(),
                        workspace_id: job.workspace_id.clone(),
                        tier: "graph".into(),
                        scope: "project".into(),
                        content: rel_text,
                        metadata: meta,
                        target: Some("graph".into()),
                        conversation_id: None,
                        task_id: None,
                        user_id: None,
                        key: None,
                        value: None,
                        subject: Some(subject),
                        relation: Some(relation),
                        obj: Some(obj),
                        state: None,
                        ttl_s: None,
                        actor_user_id: Some(job.user_id.clone()),
                        actor_role: Some("user".into()),
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            }
            bump_written("graph");
        }
    } else if !result.kg_relations.is_empty() {
        add_skip(
            "graph.durable_not_allowed",
            result.kg_relations.len() as i64,
        );
    }

    Ok(json!({
        "job_id": job.job_id,
        "round_id": job.round_id,
        "tenant_id": job.tenant_id,
        "workspace_id": job.workspace_id,
        "conversation_id": job.conversation_id,
        "allow_durable_distill": allow_durable,
        "candidate_counts": {
            "stm": if result.stm_summary.is_empty() { 0 } else { 1 },
            "semantic": result.semantic_facts.len(),
            "preferences": result.preferences.len(),
            "graph": result.kg_relations.len(),
        },
        "written": written,
        "skipped": Value::Object(skip_counts),
    }))
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

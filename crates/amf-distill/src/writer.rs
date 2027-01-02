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
use amf_memory_core::canonical::parse_timestamp_value;
use amf_memory_core::canonical::{
    category_lenient, importance_lenient, salvage_relationship, tags_lenient,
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
        Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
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

/// Parse a JSON-ish timestamp for storage: valid values normalize to strict `YYYY-MM-DDTHH:MM:SSZ`,
/// anything else (missing / null / garbage like `"昨晚"`) becomes `Value::Null`. Never fabricates.
fn z_or_null(v: Option<&Value>) -> Value {
    match v.and_then(parse_timestamp_value) {
        Some((iso, _)) => Value::String(iso),
        None => Value::Null,
    }
}

fn epoch_of(v: &Value) -> Option<i64> {
    parse_timestamp_value(v).map(|(_, ep)| ep)
}

fn as_turn_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn item_turn_field(item: &Value, field: &str) -> Option<i64> {
    for cand in [
        item.get(field),
        item.get("data").and_then(|d| d.get(field)),
        item.get("metadata").and_then(|m| m.get(field)),
    ] {
        if let Some(n) = cand.and_then(as_turn_int).filter(|n| *n >= 1) {
            return Some(n);
        }
    }
    None
}

fn item_summary_text(item: &Value) -> Option<String> {
    for cand in [
        item.get("summary"),
        item.get("content"),
        item.get("data").and_then(|d| d.get("summary")),
        item.get("data").and_then(|d| d.get("content")),
        item.get("metadata")
            .and_then(|m| m.get("stm_summary"))
            .and_then(|m| m.get("summary")),
        item.get("metadata").and_then(|m| m.get("summary")),
    ] {
        if let Some(s) = cand.and_then(Value::as_str).map(str::trim) {
            if !s.is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

/// Extract STM items from a `/v1/memory/read` response (array or `{items:[...]}` / `{results:[...]}`).
fn extract_read_items(data: &Value) -> Vec<Value> {
    match data {
        Value::Array(arr) => arr.clone(),
        Value::Object(obj) => {
            if let Some(Value::Array(arr)) = obj.get("items").or_else(|| obj.get("results")) {
                arr.clone()
            } else if let Some(Value::Array(arr)) = obj
                .get("data")
                .and_then(|d| d.get("items").or_else(|| d.get("results")).or(Some(d)))
            {
                arr.clone()
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

/// Prior STM chunk state computed from stored `/read` entries for this conversation.
#[derive(Debug, Default, Clone)]
struct PriorStmState {
    max_covers_to: Option<i64>,
}

/// STM idempotency without relying on `metadata` being present in strict 15-key `/read` items:
/// same non-empty summary text, OR same non-null `(covers_from_turn, covers_to_turn)` pair.
fn stm_already_covered(
    existing: &[Value],
    summary: &str,
    covers_from: Option<i64>,
    covers_to: Option<i64>,
) -> bool {
    let want = summary.trim();
    for item in existing {
        if let Some(s) = item_summary_text(item) {
            if s == want {
                return true;
            }
        }
        if let (Some(cf), Some(ct)) = (covers_from, covers_to) {
            let ef = item_turn_field(item, "covers_from_turn");
            let et = item_turn_field(item, "covers_to_turn");
            if ef == Some(cf) && et == Some(ct) {
                return true;
            }
        }
    }
    false
}

fn prior_stm_state(existing: &[Value]) -> PriorStmState {
    let mut state = PriorStmState {
        max_covers_to: None,
    };
    for item in existing {
        if let Some(t) = item_turn_field(item, "covers_to_turn") {
            state.max_covers_to = Some(state.max_covers_to.map_or(t, |m| m.max(t)));
        }
    }
    state
}

/// Deterministic chunk-frozen turn range for a new STM chunk:
/// - `covers_from_turn = (prev_max + 1).min(covers_to).max(1)` (1 for the first chunk)
/// - `covers_to_turn = job.round_id` when `> 0`, else `prev_max + chunk_rounds`
/// - `covers_from_turn <= covers_to_turn` is always guaranteed (never inverted).
fn compute_stm_turn_range(
    prior: &PriorStmState,
    round_id: i64,
    chunk_rounds: Option<i64>,
) -> (i64, i64) {
    let prev_max = prior.max_covers_to.unwrap_or(0);
    let chunk = chunk_rounds.unwrap_or(1).max(1);
    let covers_to = if round_id > 0 {
        round_id
    } else {
        (prev_max + chunk).max(1)
    };
    let covers_from = (prev_max + 1).min(covers_to).max(1);
    (covers_from, covers_to)
}

/// Chunk conversation time span from message timestamps (`timestamp` / `created_at` / `ts`).
fn message_time_span(messages: &[Map<String, Value>]) -> (Option<i64>, Option<i64>) {
    let mut min_ep: Option<i64> = None;
    let mut max_ep: Option<i64> = None;
    for m in messages {
        for key in ["timestamp", "created_at", "ts"] {
            if let Some((_, ep)) = m.get(key).and_then(parse_timestamp_value) {
                min_ep = Some(min_ep.map_or(ep, |v| v.min(ep)));
                max_ep = Some(max_ep.map_or(ep, |v| v.max(ep)));
                break;
            }
        }
    }
    (min_ep, max_ep)
}

fn key_points_from_summary(stm_summary: &Map<String, Value>) -> Vec<Value> {
    stm_summary
        .get("key_points")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(str::trim))
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

/// Check whether a semantic fact (identified by `text`) was already written.
///
/// Searches by text prefix (more reliable for FTS than the dedupe hash, which is not in content)
/// and accepts either the mirrored `metadata.distill_dedupe` hash OR a normalized `data.text` match.
async fn semantic_already_written(
    backend: &Arc<dyn MemoryBackend>,
    job: &DistillJob,
    text: &str,
    dedupe_hash: &str,
) -> bool {
    let query: String = text.chars().take(60).collect();
    let hits = match backend
        .search(SearchRequest {
            tenant_id: job.tenant_id.clone(),
            workspace_id: job.workspace_id.clone(),
            query,
            top_k: 20,
            tiers: Some(vec!["semantic".to_string()]),
            actor_user_id: Some(job.user_id.clone()),
            actor_role: Some("user".into()),
            ..Default::default()
        })
        .await
    {
        Ok(h) => h,
        Err(_) => return false,
    };
    if value_contains_dedupe(&hits, dedupe_hash) {
        return true;
    }
    let want = text.trim();
    let hit_arr = hits
        .get("hits")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    hit_arr.iter().any(|hit| {
        hit.get("data")
            .and_then(|d| d.get("text"))
            .and_then(|t| t.as_str())
            .map(|t| t.trim() == want)
            .unwrap_or(false)
    })
}

pub async fn store_distilled_memories(
    backend: Arc<dyn MemoryBackend>,
    job: &DistillJob,
    result: &DistillResult,
) -> anyhow::Result<Value> {
    let event_id = content_hash_hex(&[
        &job.tenant_id,
        &job.workspace_id,
        &job.user_id,
        &job.conversation_id,
        &job.round_id.to_string(),
    ]);
    let semantic_min_importance = env_f64("MEMORY_DISTILL_SEMANTIC_MIN_IMPORTANCE", 0.6);
    let require_user_grounding = env_bool("MEMORY_DISTILL_REQUIRE_USER_GROUNDING", true);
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

    let mut written = json!({"stm": 0, "semantic": 0, "preferences": 0});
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

    // ------------------------------------------------------------------
    // STM: chunk-frozen, non-overlapping, immutable summaries (3-tier only)
    // ------------------------------------------------------------------
    if result.stm_summary.is_empty() {
        add_skip("stm.empty_candidate", 1);
    } else {
        let mut content = str_field(&result.stm_summary, "summary");
        if content.is_empty() {
            content = str_field(&result.stm_summary, "final_answer");
        }
        if content.is_empty() {
            content = str_field(&result.stm_summary, "user_request");
        }
        if content.is_empty() {
            add_skip("stm.empty_candidate", 1);
        } else {
            let mut meta = Map::new();
            meta.insert("user_id".into(), json!(job.user_id));
            meta.insert("conversation_id".into(), json!(job.conversation_id));
            meta.insert("round_id".into(), json!(job.round_id));
            meta.insert("source".into(), json!("distill"));
            meta.insert("source_event_id".into(), json!(event_id));
            if should_persist_distilled_memory(&content, &meta, &user_refs, false) {
                // Read existing STM chunks for this (tenant, workspace, conversation, owner) to
                // deterministically compute the next non-overlapping turn range.
                let existing_read = backend
                    .read(ReadRequest {
                        tenant_id: job.tenant_id.clone(),
                        workspace_id: job.workspace_id.clone(),
                        tier: "stm".into(),
                        conversation_id: Some(job.conversation_id.clone()),
                        user_id: Some(job.user_id.clone()),
                        limit: Some(100),
                        actor_user_id: Some(job.user_id.clone()),
                        actor_role: Some("user".into()),
                        include_superseded: false,
                        ..Default::default()
                    })
                    .await
                    .unwrap_or(Value::Null);
                let existing_items = extract_read_items(&existing_read);
                let prior = prior_stm_state(&existing_items);
                let (covers_from, covers_to) =
                    compute_stm_turn_range(&prior, job.round_id, job.chunk_rounds);

                if stm_already_covered(
                    &existing_items,
                    &content,
                    Some(covers_from),
                    Some(covers_to),
                ) {
                    add_skip("stm.already_written", 1);
                } else {
                    // Relationship for stm_summary (optional nullable object) — sanitized.
                    let stm_relationship = salvage_relationship(
                        result
                            .stm_summary
                            .get("relationship")
                            .unwrap_or(&Value::Null),
                    )
                    .0;
                    // occurred_from / occurred_to: LLM values if valid & ordered, else message timestamps.
                    let mut occ_from = z_or_null(result.stm_summary.get("occurred_from"));
                    let mut occ_to = z_or_null(result.stm_summary.get("occurred_to"));
                    let (llm_from_ep, llm_to_ep) = (epoch_of(&occ_from), epoch_of(&occ_to));
                    let llm_pair_valid = match (llm_from_ep, llm_to_ep) {
                        (Some(f), Some(t)) => f <= t,
                        _ => true,
                    };
                    if !llm_pair_valid {
                        occ_from = Value::Null;
                        occ_to = Value::Null;
                    }
                    if occ_from.is_null() && occ_to.is_null() {
                        let (min_ep, max_ep) = message_time_span(&job.messages);
                        occ_from = min_ep
                            .map(|e| Value::String(amf_memory_core::canonical::epoch_to_z(e)))
                            .unwrap_or(Value::Null);
                        occ_to = max_ep
                            .map(|e| Value::String(amf_memory_core::canonical::epoch_to_z(e)))
                            .unwrap_or(Value::Null);
                    }
                    // occurred_at: LLM value if valid, else occurred_to.
                    let mut occ_at = z_or_null(result.stm_summary.get("occurred_at"));
                    if occ_at.is_null() {
                        occ_at = occ_to.clone();
                    }
                    let key_points = key_points_from_summary(&result.stm_summary);
                    let dedupe = content_hash_hex(&[
                        &job.tenant_id,
                        &job.workspace_id,
                        &job.user_id,
                        &job.conversation_id,
                        &content,
                    ]);

                    let mut stm_data = Map::new();
                    stm_data.insert("summary".into(), Value::String(content.clone()));
                    stm_data.insert("content".into(), Value::String(content.clone()));
                    stm_data.insert("covers_from_turn".into(), json!(covers_from));
                    stm_data.insert("covers_to_turn".into(), json!(covers_to));
                    stm_data.insert("round_id".into(), json!(job.round_id.to_string()));
                    stm_data.insert("conversation_id".into(), json!(job.conversation_id));
                    stm_data.insert("key_points".into(), Value::Array(key_points.clone()));
                    stm_data.insert("occurred_at".into(), occ_at.clone());
                    stm_data.insert("occurred_from".into(), occ_from.clone());
                    stm_data.insert("occurred_to".into(), occ_to.clone());
                    stm_data.insert("relationship".into(), stm_relationship.clone());
                    stm_data.insert("source".into(), json!("distill"));

                    // Nested structured stm_summary for backward-compat metadata readers.
                    let mut nested = result.stm_summary.clone();
                    nested.insert("summary".into(), Value::String(content.clone()));
                    nested.insert("final_answer".into(), Value::String(content.clone()));
                    nested.insert("content".into(), Value::String(content.clone()));
                    nested.insert("covers_from_turn".into(), json!(covers_from));
                    nested.insert("covers_to_turn".into(), json!(covers_to));
                    nested.insert("key_points".into(), Value::Array(key_points.clone()));
                    nested.insert("conversation_id".into(), json!(job.conversation_id));
                    nested.insert("round_id".into(), json!(job.round_id));
                    nested.insert("occurred_at".into(), occ_at.clone());
                    nested.insert("occurred_from".into(), occ_from.clone());
                    nested.insert("occurred_to".into(), occ_to.clone());
                    nested.insert("relationship".into(), stm_relationship.clone());
                    nested.insert("distill_dedupe".into(), json!(dedupe));

                    let mut out_meta = Map::new();
                    out_meta.insert("user_id".into(), json!(job.user_id));
                    out_meta.insert("conversation_id".into(), json!(job.conversation_id));
                    out_meta.insert("round_id".into(), json!(job.round_id));
                    out_meta.insert("source".into(), json!("distill"));
                    out_meta.insert("source_event_id".into(), json!(event_id));
                    out_meta.insert("distill_dedupe".into(), json!(dedupe));
                    // Mirror canonical fields at top-level metadata.
                    for (k, v) in &stm_data {
                        if k != "source" {
                            out_meta.insert(k.clone(), v.clone());
                        }
                    }
                    out_meta.insert("stm_summary".into(), Value::Object(nested));
                    let stm_meta = out_meta;

                    backend
                        .write(WriteRequest {
                            tenant_id: job.tenant_id.clone(),
                            workspace_id: job.workspace_id.clone(),
                            tier: "stm".into(),
                            scope: "conversation".into(),
                            content: content.clone(),
                            metadata: stm_meta,
                            target: Some("stm".into()),
                            conversation_id: Some(job.conversation_id.clone()),
                            user_id: Some(job.user_id.clone()),
                            data: Some(Value::Object(stm_data)),
                            occurred_at: Some(occ_at),
                            occurred_from: Some(occ_from),
                            occurred_to: Some(occ_to),
                            actor_user_id: Some(job.user_id.clone()),
                            actor_role: Some("user".into()),
                            ..Default::default()
                        })
                        .await
                        .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                    bump_written("stm");
                }
            } else {
                add_skip("stm.safety_filter", 1);
            }
        }
    }

    // ------------------------------------------------------------------
    // semantic facts
    // ------------------------------------------------------------------
    if allow_durable {
        for fact in &result.semantic_facts {
            let text = str_field(fact, "text");
            if text.is_empty() {
                add_skip("semantic.empty_text", 1);
                continue;
            }
            let importance = importance_lenient(fact.get("importance"));
            if importance < semantic_min_importance {
                add_skip("semantic.low_importance", 1);
                continue;
            }
            if is_response_preference_text(&text, &pref_candidates) {
                add_skip("semantic.response_preference", 1);
                continue;
            }
            let category = category_lenient(fact.get("category"));
            let tags = tags_lenient(fact.get("tags"));
            let (relationship, _rel_note) =
                salvage_relationship(fact.get("relationship").unwrap_or(&Value::Null));
            let occurred_at = z_or_null(fact.get("occurred_at"));
            let mut valid_from = z_or_null(fact.get("valid_from"));
            let mut valid_until = z_or_null(fact.get("valid_until"));
            if let (Some((_, f)), Some((_, u))) = (
                parse_timestamp_value(&valid_from),
                parse_timestamp_value(&valid_until),
            ) {
                if f >= u {
                    valid_from = Value::Null;
                    valid_until = Value::Null;
                }
            }

            let mut meta = Map::new();
            meta.insert("user_id".into(), json!(job.user_id));
            meta.insert("conversation_id".into(), json!(job.conversation_id));
            meta.insert("round_id".into(), json!(job.round_id));
            meta.insert("source".into(), json!("distill"));
            meta.insert("source_event_id".into(), json!(event_id));
            meta.insert("category".into(), json!(category));
            meta.insert("importance".into(), json!(importance));
            meta.insert("tags".into(), json!(tags));
            meta.insert("relationship".into(), relationship.clone());
            if !occurred_at.is_null() {
                meta.insert("occurred_at".into(), occurred_at.clone());
            }
            if !valid_from.is_null() {
                meta.insert("valid_from".into(), valid_from.clone());
            }
            if !valid_until.is_null() {
                meta.insert("valid_until".into(), valid_until.clone());
            }
            if !should_persist_distilled_memory(&text, &meta, &user_refs, require_user_grounding) {
                add_skip("semantic.safety_filter", 1);
                continue;
            }
            let dedupe = content_hash_hex(&[&job.tenant_id, &job.workspace_id, "semantic", &text]);
            meta.insert("distill_dedupe".into(), json!(dedupe));
            if semantic_already_written(&backend, job, &text, &dedupe).await {
                add_skip("semantic.already_written", 1);
                continue;
            }

            let mut data = Map::new();
            data.insert("text".into(), Value::String(text.clone()));
            data.insert("category".into(), json!(category));
            data.insert("tags".into(), json!(tags));
            data.insert("importance".into(), json!(importance));
            data.insert("source".into(), json!("distill"));
            data.insert("occurred_at".into(), occurred_at.clone());
            data.insert("valid_from".into(), valid_from.clone());
            data.insert("valid_until".into(), valid_until.clone());
            data.insert("relationship".into(), relationship.clone());

            let outcome = backend
                .write(WriteRequest {
                    tenant_id: job.tenant_id.clone(),
                    workspace_id: job.workspace_id.clone(),
                    tier: "semantic".into(),
                    scope: "project".into(),
                    content: text,
                    metadata: meta,
                    target: Some("daily".into()),
                    user_id: Some(job.user_id.clone()),
                    data: Some(Value::Object(data)),
                    occurred_at: Some(occurred_at),
                    valid_from: Some(valid_from),
                    valid_until: Some(valid_until),
                    auto_supersede: Some(true),
                    actor_user_id: Some(job.user_id.clone()),
                    actor_role: Some("user".into()),
                    ..Default::default()
                })
                .await
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            if outcome["candidate"] == true {
                add_skip("semantic.awaiting_confirmation", 1);
            } else {
                bump_written("semantic");
            }
        }
    } else if !result.semantic_facts.is_empty() {
        add_skip(
            "semantic.durable_not_allowed",
            result.semantic_facts.len() as i64,
        );
    }

    // ------------------------------------------------------------------
    // preferences
    // ------------------------------------------------------------------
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
            let valid_from = z_or_null(pref.get("valid_from"));
            let valid_until = z_or_null(pref.get("valid_until"));
            let mut meta = Map::new();
            meta.insert("user_id".into(), json!(job.user_id));
            meta.insert("key".into(), json!(key));
            meta.insert("value".into(), value.clone());
            meta.insert("confidence".into(), json!(conf));
            meta.insert("source".into(), json!("distill"));
            meta.insert("source_event_id".into(), json!(event_id));
            meta.insert("conversation_id".into(), json!(job.conversation_id));
            meta.insert("round_id".into(), json!(job.round_id));
            if !valid_from.is_null() {
                meta.insert("valid_from".into(), valid_from.clone());
            }
            if !valid_until.is_null() {
                meta.insert("valid_until".into(), valid_until.clone());
            }
            let data = json!({
                "key": key,
                "value": value,
                "valid_from": valid_from,
                "valid_until": valid_until,
            });
            backend
                .write(WriteRequest {
                    tenant_id: job.tenant_id.clone(),
                    workspace_id: job.workspace_id.clone(),
                    tier: "preferences".into(),
                    scope: "user".into(),
                    content: format!("{key}: {val_text}"),
                    metadata: meta,
                    target: Some("preferences".into()),
                    user_id: Some(job.user_id.clone()),
                    key: Some(key.clone()),
                    value: Some(value),
                    data: Some(data),
                    valid_from: Some(valid_from),
                    valid_until: Some(valid_until),
                    actor_user_id: Some(job.user_id.clone()),
                    actor_role: Some("user".into()),
                    ..Default::default()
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
        },
        "written": written,
        "skipped": Value::Object(skip_counts),
    }))
}

fn to_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::job::new_job;
    use amf_contract::{
        BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, RetrieveData,
        SearchRequest, WriteRequest,
    };
    use std::sync::Mutex;

    /// Mock backend: records writes, serves canned STM `/read` items, and canned semantic search.
    #[derive(Default)]
    struct MockBackend {
        writes: Mutex<Vec<WriteRequest>>,
        reads: Mutex<Vec<ReadRequest>>,
        searches: Mutex<Vec<SearchRequest>>,
        stm_existing: Mutex<Vec<Value>>,
        semantic_existing: Mutex<Vec<Value>>,
    }

    impl MockBackend {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }
        fn with_stm(existing: Vec<Value>) -> Arc<Self> {
            let b = Self::new();
            *b.stm_existing.lock().unwrap() = existing;
            b
        }
        fn with_semantic_hits(hits: Vec<Value>) -> Arc<Self> {
            let b = Self::new();
            *b.semantic_existing.lock().unwrap() = hits;
            b
        }
        fn writes_snapshot(&self) -> Vec<WriteRequest> {
            self.writes.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl MemoryBackend for MockBackend {
        fn name(&self) -> &str {
            "mock"
        }
        async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
            self.writes.lock().unwrap().push(req);
            Ok(json!({"entry_id": "e_mock"}))
        }
        async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
            self.searches.lock().unwrap().push(req.clone());
            let tiers = req.tiers.clone().unwrap_or_default();
            if tiers.iter().any(|t| t == "semantic") {
                let existing = self.semantic_existing.lock().unwrap().clone();
                return Ok(json!({"hits": existing}));
            }
            Ok(json!({"hits": []}))
        }
        async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
            self.reads.lock().unwrap().push(req.clone());
            if req.tier == "stm" {
                return Ok(Value::Array(self.stm_existing.lock().unwrap().clone()));
            }
            Ok(json!([]))
        }
        async fn get(&self, _: GetRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn delete(&self, _: DeleteRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn stats(&self, _: &str, _: &str) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn rebuild_index(&self, _: &str, _: &str) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn retrieve(
            &self,
            _: amf_contract::RetrieveRequest,
        ) -> Result<RetrieveData, BackendError> {
            Ok(RetrieveData {
                results: vec![],
                backend_calls: 0,
            })
        }
        async fn status(&self) -> Value {
            json!({"status": "healthy"})
        }
    }

    fn umap(role: &str, content: &str) -> Map<String, Value> {
        json!({"role": role, "content": content})
            .as_object()
            .unwrap()
            .clone()
    }

    fn base_job(round_id: i64, messages: Vec<Map<String, Value>>) -> DistillJob {
        new_job(
            "t_dist",
            "ws_dist",
            "alice",
            "conv_1",
            round_id,
            messages,
            "以后请用中文简洁回答。请记住项目预算是500万元。",
            "好的",
            None,
            None,
            None,
            true,
        )
    }

    fn writes_of<'a>(writes: &'a [WriteRequest], tier: &str) -> Vec<&'a WriteRequest> {
        writes.iter().filter(|w| w.tier == tier).collect()
    }

    #[tokio::test]
    async fn writer_never_emits_removed_tiers_and_written_has_only_three_keys() {
        let backend = MockBackend::new();
        let job = base_job(
            5,
            vec![
                umap("user", "以后请用中文简洁回答。请记住项目预算是500万元。请记住 output_language 是 zh-CN。"),
                umap("assistant", "好的"),
            ],
        );
        let mut stm = Map::new();
        stm.insert(
            "summary".into(),
            json!("项目预算500万元，回答使用中文简洁风格。"),
        );
        stm.insert(
            "final_answer".into(),
            json!("项目预算500万元，回答使用中文简洁风格。"),
        );
        stm.insert("covers_to_turn".into(), json!(5));
        // A custom provider might stuff removed-tier fields into stm_summary; they must be ignored.
        stm.insert("wm".into(), json!([{"task_id": "t", "state": {"x": 1}}]));
        stm.insert(
            "kg_relations".into(),
            json!([{"subject": "a", "relation": "b", "obj": "c"}]),
        );
        let result = DistillResult {
            stm_summary: stm,
            semantic_facts: vec![json!({
                "text": "项目预算是500万元",
                "category": "constraint",
                "importance": 0.95,
                "tags": ["budget"]
            })
            .as_object()
            .unwrap()
            .clone()],
            preferences: vec![json!({
                "key": "output_language",
                "value": "zh-CN",
                "confidence": 0.95
            })
            .as_object()
            .unwrap()
            .clone()],
        };
        let summary = store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        let written = summary["written"].as_object().unwrap();
        let mut written_keys: Vec<&String> = written.keys().collect();
        written_keys.sort();
        assert_eq!(written_keys, vec!["preferences", "semantic", "stm"]);
        assert_eq!(written["stm"], json!(1));
        assert_eq!(written["semantic"], json!(1));
        assert_eq!(written["preferences"], json!(1));
        assert!(summary["written"].get("graph").is_none());
        let cc = summary["candidate_counts"].as_object().unwrap();
        let mut cc_keys: Vec<&String> = cc.keys().collect();
        cc_keys.sort();
        assert_eq!(cc_keys, vec!["preferences", "semantic", "stm"]);
        assert!(summary["candidate_counts"].get("graph").is_none());

        let writes = backend.writes_snapshot();
        for w in &writes {
            assert!(
                w.tier == "stm" || w.tier == "semantic" || w.tier == "preferences",
                "unexpected tier written: {}",
                w.tier
            );
            assert_ne!(w.tier, "wm");
            assert_ne!(w.tier, "graph");
            assert!(w.data.is_some(), "every write must carry canonical data");
        }
    }

    #[tokio::test]
    async fn semantic_writes_carry_canonical_sanitized_data() {
        let backend = MockBackend::new();
        let job = base_job(
            7,
            vec![
                umap(
                    "user",
                    "请记住：灰度发布高峰期流量上限为 15%，billing-service 依赖 auth-gateway。",
                ),
                umap("user", "昨晚的发布记录在 release_notes。"),
            ],
        );
        let result = DistillResult {
            stm_summary: Map::new(),
            semantic_facts: vec![
                // synonym category "rule" -> "constraint"; string tags -> array; importance clamped
                json!({
                    "text": "灰度发布高峰期流量上限为 15%",
                    "category": "rule",
                    "tags": "release, canary",
                    "importance": 3.5,
                    "occurred_at": "2027-01-01T23:40:00Z",
                    "relationship": {"subject": "billing-service", "relation": "depends_on", "obj": "auth-gateway"}
                })
                .as_object()
                .unwrap()
                .clone(),
                // unknown category -> "fact"; alias obj -> object; garbage occurred_at -> null;
                // invalid valid_from/valid_until (from after until) -> null
                json!({
                    "text": "billing-service 依赖 auth-gateway 进行鉴权",
                    "category": "some_weird_label",
                    "tags": ["auth"],
                    "importance": 0.9,
                    "occurred_at": "昨晚",
                    "valid_from": "2027-02-01T00:00:00Z",
                    "valid_until": "2027-01-01T00:00:00Z",
                    "relationship": {"subject": "billing-service", "relation": "depends_on", "obj": "auth-gateway"}
                })
                .as_object()
                .unwrap()
                .clone(),
                // relationship as string -> null; missing importance -> default 0.7 (passes 0.6 threshold)
                json!({
                    "text": "release_notes 记录了灰度发布",
                    "relationship": "not-an-object"
                })
                .as_object()
                .unwrap()
                .clone(),
            ],
            preferences: vec![],
        };
        store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        let writes = backend.writes_snapshot();
        let sem = writes_of(&writes, "semantic");
        assert_eq!(
            sem.len(),
            3,
            "all 3 semantic facts must pass threshold & grounding"
        );

        let d0 = sem[0].data.as_ref().unwrap();
        assert_eq!(d0["text"], json!("灰度发布高峰期流量上限为 15%"));
        assert_eq!(d0["category"], json!("constraint"));
        assert_eq!(d0["tags"], json!(["release", "canary"]));
        assert_eq!(d0["importance"], json!(1.0));
        assert_eq!(d0["source"], json!("distill"));
        assert_eq!(
            d0["relationship"],
            json!({"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"})
        );
        assert_eq!(d0["occurred_at"], json!("2027-01-01T23:40:00Z"));
        assert_eq!(d0["valid_from"], Value::Null);
        assert_eq!(d0["valid_until"], Value::Null);
        assert_eq!(sem[0].auto_supersede, Some(true));
        assert_eq!(sem[0].target.as_deref(), Some("daily"));
        assert_eq!(sem[0].actor_user_id.as_deref(), Some("alice"));
        assert_eq!(sem[0].actor_role.as_deref(), Some("user"));
        assert_eq!(sem[0].user_id.as_deref(), Some("alice"));
        // metadata mirror
        assert_eq!(sem[0].metadata["category"], json!("constraint"));
        assert_eq!(sem[0].metadata["importance"], json!(1.0));
        assert_eq!(sem[0].metadata["tags"], json!(["release", "canary"]));
        assert!(sem[0].metadata.contains_key("distill_dedupe"));
        assert_eq!(
            sem[0].metadata["relationship"],
            json!({"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"})
        );

        let d1 = sem[1].data.as_ref().unwrap();
        assert_eq!(d1["category"], json!("fact"));
        assert_eq!(d1["occurred_at"], Value::Null);
        assert_eq!(d1["valid_from"], Value::Null);
        assert_eq!(d1["valid_until"], Value::Null);
        assert_eq!(
            d1["relationship"],
            json!({"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"})
        );
        assert_eq!(sem[1].auto_supersede, Some(true));

        let d2 = sem[2].data.as_ref().unwrap();
        assert_eq!(d2["category"], json!("fact"));
        assert_eq!(d2["importance"], json!(0.7));
        assert_eq!(d2["relationship"], Value::Null);
        assert_eq!(d2["occurred_at"], Value::Null);
    }

    #[tokio::test]
    async fn preferences_keep_native_value_types() {
        let backend = MockBackend::new();
        let job = base_job(
            2,
            vec![umap(
                "user",
                "Please remember retry_limit 15 and output_language zh-CN",
            )],
        );
        let result = DistillResult {
            stm_summary: Map::new(),
            semantic_facts: vec![],
            preferences: vec![
                json!({"key": "retry_limit", "value": 15, "confidence": 0.95})
                    .as_object()
                    .unwrap()
                    .clone(),
                json!({"key": "output_language", "value": "zh-CN", "confidence": 0.95})
                    .as_object()
                    .unwrap()
                    .clone(),
            ],
        };
        store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        let writes = backend.writes_snapshot();
        let prefs = writes_of(&writes, "preferences");
        assert_eq!(prefs.len(), 2);
        let num = prefs
            .iter()
            .find(|p| p.key.as_deref() == Some("retry_limit"))
            .unwrap();
        assert_eq!(num.value, Some(json!(15)));
        assert_eq!(num.data.as_ref().unwrap()["value"], json!(15));
        assert_eq!(num.metadata["value"], json!(15));
        assert_eq!(num.user_id.as_deref(), Some("alice"));
        assert_eq!(num.target.as_deref(), Some("preferences"));
        assert_eq!(num.content, "retry_limit: 15");
    }

    #[tokio::test]
    async fn stm_chunk_frozen_turn_ranges_continue_from_existing() {
        // Existing STM blocks [1..5] and [6..10]
        let existing = vec![
            json!({"summary": "block one", "content": "block one", "covers_from_turn": 1, "covers_to_turn": 5}),
            json!({"summary": "block two", "content": "block two", "covers_from_turn": 6, "covers_to_turn": 10}),
        ];
        let backend = MockBackend::with_stm(existing);
        let job = base_job(
            15,
            vec![
                umap(
                    "user",
                    "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。",
                ),
                umap("assistant", "收到"),
            ],
        );
        let mut stm = Map::new();
        stm.insert(
            "summary".into(),
            json!("今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。"),
        );
        stm.insert(
            "final_answer".into(),
            json!("今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。"),
        );
        stm.insert(
            "key_points".into(),
            json!(["只发布灰度集群", "不动主生产库"]),
        );
        stm.insert("relationship".into(), json!({"subject": "Helios-Release-V9", "relation": "deployed_in", "object": "gray cluster"}));
        let result = DistillResult {
            stm_summary: stm,
            semantic_facts: vec![],
            preferences: vec![],
        };
        let summary = store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        assert_eq!(summary["written"]["stm"], json!(1));
        let writes = backend.writes_snapshot();
        let stm_w = writes_of(&writes, "stm");
        assert_eq!(stm_w.len(), 1);
        let w = stm_w[0];
        let d = w.data.as_ref().unwrap();
        assert_eq!(d["covers_from_turn"], json!(11));
        assert_eq!(d["covers_to_turn"], json!(15));
        assert_eq!(d["summary"], d["content"]);
        assert_eq!(
            d["summary"],
            json!("今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。")
        );
        assert_eq!(d["key_points"], json!(["只发布灰度集群", "不动主生产库"]));
        assert_eq!(d["round_id"], json!("15"));
        assert_eq!(d["conversation_id"], json!("conv_1"));
        assert_eq!(
            d["relationship"],
            json!({"subject": "Helios-Release-V9", "relation": "deployed_in", "object": "gray cluster"})
        );
        assert_eq!(w.conversation_id.as_deref(), Some("conv_1"));
        assert_eq!(w.target.as_deref(), Some("stm"));
        assert_eq!(w.scope, "conversation");
        assert_eq!(w.user_id.as_deref(), Some("alice"));
        // metadata stm_summary mirrors summary/final_answer/content and turn range
        let ss = w.metadata["stm_summary"].as_object().unwrap();
        assert_eq!(ss["summary"], d["summary"]);
        assert_eq!(ss["final_answer"], d["summary"]);
        assert_eq!(ss["content"], d["summary"]);
        assert_eq!(ss["covers_from_turn"], json!(11));
        assert_eq!(ss["covers_to_turn"], json!(15));
        assert_eq!(w.metadata["covers_from_turn"], json!(11));
        assert_eq!(w.metadata["covers_to_turn"], json!(15));
        assert!(w.metadata.contains_key("distill_dedupe"));
        // The read request must NOT pass exclude_recent_turns (needs all stored ranges).
        let reads = backend.reads.lock().unwrap().clone();
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].tier, "stm");
        assert_eq!(reads[0].conversation_id.as_deref(), Some("conv_1"));
        assert_eq!(reads[0].user_id.as_deref(), Some("alice"));
        assert!(reads[0].exclude_recent_turns.is_none());
    }

    #[tokio::test]
    async fn stm_first_chunk_starts_at_turn_one() {
        let backend = MockBackend::new();
        let job = base_job(
            5,
            vec![umap("user", "今晚只对灰度集群发布 Helios-Release-V9。")],
        );
        let mut stm = Map::new();
        stm.insert(
            "summary".into(),
            json!("今晚只对灰度集群发布 Helios-Release-V9。"),
        );
        let result = DistillResult {
            stm_summary: stm,
            semantic_facts: vec![],
            preferences: vec![],
        };
        store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        let writes = backend.writes_snapshot();
        let stm_w = writes_of(&writes, "stm");
        assert_eq!(stm_w.len(), 1);
        let d = stm_w[0].data.as_ref().unwrap();
        assert_eq!(d["covers_from_turn"], json!(1));
        assert_eq!(d["covers_to_turn"], json!(5));
        // summary falls back to nothing; final_answer gets mirror from worker/parser; here summary==final_answer
        let ss = stm_w[0].metadata["stm_summary"].as_object().unwrap();
        assert_eq!(ss["final_answer"], ss["summary"]);
    }

    #[tokio::test]
    async fn stm_falls_back_to_final_answer_and_skips_duplicates() {
        // Existing block [1..5] with summary "alpha"; a replay at round_id=5 with same range must be skipped.
        let existing = vec![json!({
            "summary": "alpha chunk",
            "content": "alpha chunk",
            "covers_from_turn": 1,
            "covers_to_turn": 5
        })];
        let backend = MockBackend::with_stm(existing);
        let job = base_job(5, vec![umap("user", "alpha chunk")]);
        let mut stm = Map::new();
        stm.insert(
            "final_answer".into(),
            json!("different summary text for round 5"),
        );
        let result = DistillResult {
            stm_summary: stm,
            semantic_facts: vec![],
            preferences: vec![],
        };
        let summary = store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        // Existing max covers_to is 5 → new range [6..5] is clamped to covers_from = 5, covers_to = 5
        // (never inverted); since existing pair is (1,5), this is NOT the same pair, so it writes.
        assert_eq!(summary["written"]["stm"], json!(1));
        let w = writes_of(&backend.writes_snapshot(), "stm")[0].clone();
        let d = w.data.unwrap();
        assert_eq!(d["covers_from_turn"], json!(5));
        assert_eq!(d["covers_to_turn"], json!(5));
        assert_eq!(d["summary"], json!("different summary text for round 5"));

        // Re-issuing the same round_id after that block exists (max covers_to still 5 → [5..5])
        // must be skipped as already covered.
        let existing_after = vec![json!({
            "summary": "different summary text for round 5",
            "covers_from_turn": 5,
            "covers_to_turn": 5
        })];
        let backend_replay = MockBackend::with_stm(existing_after);
        let summary_replay = store_distilled_memories(backend_replay.clone(), &job, &result)
            .await
            .unwrap();
        assert_eq!(summary_replay["written"]["stm"], json!(0));
        assert_eq!(summary_replay["skipped"]["stm.already_written"], json!(1));
        assert!(writes_of(&backend_replay.writes_snapshot(), "stm").is_empty());

        // Same summary text as existing (different range) is also skipped.
        let existing2 =
            vec![json!({"summary": "same text", "covers_from_turn": 1, "covers_to_turn": 5})];
        let backend2 = MockBackend::with_stm(existing2);
        let job2 = base_job(15, vec![umap("user", "same text")]);
        let mut stm2 = Map::new();
        stm2.insert("summary".into(), json!("same text"));
        let result2 = DistillResult {
            stm_summary: stm2,
            semantic_facts: vec![],
            preferences: vec![],
        };
        let summary2 = store_distilled_memories(backend2.clone(), &job2, &result2)
            .await
            .unwrap();
        assert_eq!(summary2["written"]["stm"], json!(0));
        assert_eq!(summary2["skipped"]["stm.already_written"], json!(1));
        assert!(writes_of(&backend2.writes_snapshot(), "stm").is_empty());
    }

    #[tokio::test]
    async fn stm_empty_candidate_is_skipped_without_fabricating_text() {
        let backend = MockBackend::new();
        let job = base_job(1, vec![umap("user", "hi")]);
        let mut stm = Map::new();
        stm.insert("summary".into(), json!("   "));
        let result = DistillResult {
            stm_summary: stm,
            semantic_facts: vec![],
            preferences: vec![],
        };
        let summary = store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        assert_eq!(summary["written"]["stm"], json!(0));
        assert_eq!(summary["skipped"]["stm.empty_candidate"], json!(1));
        assert!(backend.writes_snapshot().is_empty());
    }

    #[tokio::test]
    async fn stm_occurred_span_from_llm_then_message_timestamps() {
        // LLM provides a valid ordered span → used directly.
        let backend = MockBackend::new();
        let job = base_job(
            10,
            vec![
                json!({"role": "user", "content": "hi", "timestamp": "2027-01-01T23:00:00Z"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ],
        );
        let mut stm = Map::new();
        stm.insert("summary".into(), json!("chunk with llm span"));
        stm.insert("occurred_from".into(), json!("2027-01-01T23:40:00Z"));
        stm.insert("occurred_to".into(), json!("2027-01-02T00:10:00Z"));
        let result = DistillResult {
            stm_summary: stm,
            semantic_facts: vec![],
            preferences: vec![],
        };
        store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        let d = writes_of(&backend.writes_snapshot(), "stm")[0]
            .data
            .clone()
            .unwrap();
        assert_eq!(d["occurred_from"], json!("2027-01-01T23:40:00Z"));
        assert_eq!(d["occurred_to"], json!("2027-01-02T00:10:00Z"));
        // occurred_at defaults to occurred_to
        assert_eq!(d["occurred_at"], json!("2027-01-02T00:10:00Z"));

        // LLM omits span → filled from chunk message timestamps (min/max).
        let backend2 = MockBackend::new();
        let msgs = vec![
            json!({"role": "user", "content": "a", "created_at": "2027-01-01T23:00:05Z"})
                .as_object()
                .unwrap()
                .clone(),
            json!({"role": "assistant", "content": "b", "ts": 1800000000})
                .as_object()
                .unwrap()
                .clone(),
        ];
        let job2 = base_job(20, msgs);
        let mut stm2 = Map::new();
        stm2.insert("summary".into(), json!("chunk without llm span"));
        let result2 = DistillResult {
            stm_summary: stm2,
            semantic_facts: vec![],
            preferences: vec![],
        };
        store_distilled_memories(backend2.clone(), &job2, &result2)
            .await
            .unwrap();
        let d2 = writes_of(&backend2.writes_snapshot(), "stm")[0]
            .data
            .clone()
            .unwrap();
        let from_ep = epoch_of(&d2["occurred_from"]);
        let to_ep = epoch_of(&d2["occurred_to"]);
        assert!(from_ep.is_some() && to_ep.is_some());
        assert!(from_ep.unwrap() <= to_ep.unwrap());
        assert_eq!(d2["occurred_from"], json!("2027-01-01T23:00:05Z"));

        // Neither LLM nor message timestamps → null (never invented).
        let backend3 = MockBackend::new();
        let job3 = base_job(30, vec![umap("user", "no timestamps here")]);
        let mut stm3 = Map::new();
        stm3.insert("summary".into(), json!("chunk without any timestamps"));
        let result3 = DistillResult {
            stm_summary: stm3,
            semantic_facts: vec![],
            preferences: vec![],
        };
        store_distilled_memories(backend3.clone(), &job3, &result3)
            .await
            .unwrap();
        let d3 = writes_of(&backend3.writes_snapshot(), "stm")[0]
            .data
            .clone()
            .unwrap();
        assert_eq!(d3["occurred_from"], Value::Null);
        assert_eq!(d3["occurred_to"], Value::Null);
        assert_eq!(d3["occurred_at"], Value::Null);
    }

    #[tokio::test]
    async fn semantic_dedupe_uses_search_text_match_and_dedupe_hash() {
        // Canned search hits: one hit whose data.text equals the fact text (strict 15-key shape, no metadata).
        let hits = vec![json!({
            "tier": "semantic",
            "snippet": "项目预算是500万元",
            "path": "",
            "line": 0,
            "score": 0.9,
            "entry_id": "e1",
            "data": {"text": "项目预算是500万元"},
            "metadata": {}
        })];
        let backend = MockBackend::with_semantic_hits(hits);
        let job = base_job(3, vec![umap("user", "请记住项目预算是500万元")]);
        let result = DistillResult {
            stm_summary: Map::new(),
            semantic_facts: vec![json!({"text": "项目预算是500万元", "importance": 0.9})
                .as_object()
                .unwrap()
                .clone()],
            preferences: vec![],
        };
        let summary = store_distilled_memories(backend.clone(), &job, &result)
            .await
            .unwrap();
        assert_eq!(summary["written"]["semantic"], json!(0));
        assert_eq!(summary["skipped"]["semantic.already_written"], json!(1));
        assert!(writes_of(&backend.writes_snapshot(), "semantic").is_empty());
        // Search must have used the text prefix, not the hash.
        let searches = backend.searches.lock().unwrap().clone();
        assert_eq!(searches.len(), 1);
        assert!(searches[0].query.contains("项目预算是500万元"));
        assert_eq!(searches[0].tiers, Some(vec!["semantic".to_string()]));

        // Dedupe hash present inside hit metadata also counts.
        let hits2 = vec![json!({
            "tier": "semantic",
            "data": {"text": "other text"},
            "metadata": {"distill_dedupe": content_hash_hex(&["t_dist", "ws_dist", "semantic", "项目预算是500万元"])}
        })];
        let backend2 = MockBackend::with_semantic_hits(hits2);
        let summary2 = store_distilled_memories(backend2.clone(), &job, &result)
            .await
            .unwrap();
        assert_eq!(summary2["written"]["semantic"], json!(0));
        assert!(writes_of(&backend2.writes_snapshot(), "semantic").is_empty());
    }
}

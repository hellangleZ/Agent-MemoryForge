use crate::canonical::{
    assert_supported_tier, canonical_data_for_item, canonical_target_for_tier, is_canonical_tier,
    item_matches_entity_relation, item_passes_filters, normalize_search_hit,
    normalize_stm_read_list, normalize_write, overfetch_top_k, salvage_entity_relation,
    validate_entity_relation_filters, validate_search_tiers, NormalizedWrite, TimeFilters,
    CANONICAL_TIERS,
};
use crate::entry_expired;
use amf_contract::*;
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub struct ByragHttpBackend {
    client: Client,
    pub base_url: String,
    service_key: Option<String>,
    timeout: Duration,
    max_retries: usize,
    fail_open_read: bool,
    fail_open_search: bool,
    retrieve_enabled: bool,
    retrieve_supported: AtomicBool,
    upstream_degraded: AtomicBool,
    startup_checked: AtomicBool,
}

impl ByragHttpBackend {
    pub async fn list(&self, mut body: Value) -> Result<Value, BackendError> {
        encode_request_identities(&mut body);
        let mut out = self
            .request_json(Method::POST, "/v1/memory/list", Some(&body), true)
            .await?;
        decode_response_identities(&mut out);
        Ok(out)
    }

    pub fn from_env() -> Result<Self, String> {
        let base_url = std::env::var("AGENT_MEMORY_BYRAG_BASE_URL")
            .or_else(|_| std::env::var("BYRAG_BASE_URL"))
            .or_else(|_| std::env::var("BY_RAG_BASE_URL"))
            .or_else(|_| std::env::var("AGENT_MEMORY_BYRAG_URL"))
            .map_err(|_| "AGENT_MEMORY_BYRAG_BASE_URL (or BYRAG_BASE_URL) is required for AGENT_MEMORY_BACKEND=byrag_http".to_string())?;
        Self::new(
            Client::builder()
                .pool_max_idle_per_host(64)
                .timeout(Duration::from_secs(15))
                .connect_timeout(Duration::from_millis(1500))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?,
            base_url,
            amf_contract::first_non_empty_env(&[
                "AGENT_MEMORY_BYRAG_SERVICE_KEY",
                "AGENT_MEMORY_SERVICE_API_KEY",
                "MEMORY_SERVICE_API_KEY",
            ]),
            Duration::from_millis(
                std::env::var("AGENT_MEMORY_BYRAG_TIMEOUT_MS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(7500),
            ),
            std::env::var("AGENT_MEMORY_BYRAG_MAX_RETRIES")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2),
            env_bool("AGENT_MEMORY_BYRAG_FAIL_OPEN_READ", true),
            env_bool("AGENT_MEMORY_BYRAG_FAIL_OPEN_SEARCH", true),
        )
    }

    pub fn new(
        client: Client,
        base_url: String,
        service_key: Option<String>,
        timeout: Duration,
        max_retries: usize,
        fail_open_read: bool,
        fail_open_search: bool,
    ) -> Result<Self, String> {
        let url = url::Url::parse(base_url.trim())
            .map_err(|e| format!("invalid BY_RAG base URL: {e}"))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err("BY_RAG base URL must use http or https".into());
        }
        Ok(Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            service_key,
            timeout,
            max_retries,
            fail_open_read,
            fail_open_search,
            retrieve_enabled: env_bool("AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED", true),
            retrieve_supported: AtomicBool::new(env_bool(
                "AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED",
                true,
            )),
            upstream_degraded: AtomicBool::new(false),
            startup_checked: AtomicBool::new(false),
        })
    }

    pub fn with_retrieve_enabled(mut self, enabled: bool) -> Self {
        self.retrieve_enabled = enabled;
        self.retrieve_supported = AtomicBool::new(enabled);
        self
    }

    pub fn retrieve_enabled(&self) -> bool {
        self.retrieve_enabled && self.retrieve_supported.load(Ordering::Relaxed)
    }

    pub fn retrieve_bulk_supported(&self) -> bool {
        self.retrieve_enabled()
    }

    /// Whether bulk `/v1/memory/retrieve` is enabled by operator configuration.
    /// False when the operator intentionally disabled bulk retrieve to use fan-out,
    /// as opposed to `retrieve_bulk_supported()` which is also false for upstream fallback.
    pub fn retrieve_bulk_config_enabled(&self) -> bool {
        self.retrieve_enabled
    }

    pub fn is_upstream_degraded(&self) -> bool {
        self.upstream_degraded.load(Ordering::Relaxed)
    }

    pub fn startup_checked(&self) -> bool {
        self.startup_checked.load(Ordering::Relaxed)
    }

    /// Fast health probe for `/health`: checks upstream `/v1/memory/status`
    /// with a short timeout and updates cached upstream degraded state.
    pub async fn upstream_healthy(&self, budget: Duration) -> bool {
        let fut = self.request_json(Method::GET, "/v1/memory/status", None, false);
        let ok = tokio::time::timeout(budget, fut)
            .await
            .ok()
            .is_some_and(|r| r.is_ok());
        self.upstream_degraded.store(!ok, Ordering::Relaxed);
        self.startup_checked.store(true, Ordering::Relaxed);
        ok
    }

    /// Probe `/v1/memory/status` and `/v1/memory/retrieve` at startup.
    /// 404/501 disables bulk retrieve for this instance (uses <=4 fan-out).
    pub async fn probe_startup(&self) -> (bool, bool) {
        let status_ok = self
            .request_json(Method::GET, "/v1/memory/status", None, true)
            .await
            .is_ok();
        self.upstream_degraded.store(!status_ok, Ordering::Relaxed);
        self.startup_checked.store(true, Ordering::Relaxed);
        if !self.retrieve_enabled {
            self.retrieve_supported.store(false, Ordering::Relaxed);
            return (status_ok, false);
        }
        let probe = json!({
            "tenant_id": "__amf_probe__",
            "workspace_id": "__amf_probe__",
            "queries": [],
        });
        match self
            .request_json(Method::POST, "/v1/memory/retrieve", Some(&probe), true)
            .await
        {
            Ok(_) => {
                self.retrieve_supported.store(true, Ordering::Relaxed);
            }
            Err(e) if e.status == 404 || e.status == 501 => {
                self.retrieve_supported.store(false, Ordering::Relaxed);
                amf_metrics::METRICS.inc_counter("byrag_retrieve_fallback");
                tracing::warn!(
                    status = e.status,
                    "BY_RAG /v1/memory/retrieve unsupported; falling back to <=4 fan-out calls"
                );
            }
            Err(e) if e.status == 422 || e.status == 400 => {
                // Empty probe list rejected by schema validation: endpoint exists.
                self.retrieve_supported.store(true, Ordering::Relaxed);
            }
            Err(e) => {
                tracing::warn!(
                    status = e.status,
                    "BY_RAG retrieve probe failed; will retry on use"
                );
            }
        }
        (status_ok, self.retrieve_enabled())
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Effective per-HTTP-call timeout: never below `self.timeout`, and when the caller
    /// supplied an explicit `timeout_ms` (e.g. retrieve budget), allow `timeout_ms` plus a
    /// 2s network round-trip margin so cross-machine deploys never get cut by client timeout.
    fn request_http_timeout(&self, body: Option<&Value>) -> Duration {
        let budget_ms = body
            .and_then(|b| b.get("timeout_ms"))
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let needed_ms = budget_ms.saturating_add(2_000);
        self.timeout.max(Duration::from_millis(needed_ms))
    }

    async fn request_json(
        &self,
        method: Method,
        path: &str,
        body: Option<&Value>,
        idempotent: bool,
    ) -> Result<Value, BackendError> {
        let max_attempts = if idempotent { self.max_retries + 1 } else { 1 };
        let start = Instant::now();
        let mut last_err: Option<BackendError> = None;
        for attempt in 0..max_attempts {
            let mut req = self
                .client
                .request(method.clone(), self.endpoint(path))
                .timeout(self.request_http_timeout(body))
                .header("accept", "application/json");
            // Never forward end-user Authorization headers; only service key.
            if let Some(key) = &self.service_key {
                req = req.header("x-agent-memory-service-key", key.as_str());
            }
            if let Some(b) = body {
                req = req.json(b);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        let val: Value = resp.json().await.map_err(|e| {
                            BackendError::internal(format!("BY_RAG invalid JSON: {e}"))
                        })?;
                        if let Some(obj) = val.as_object() {
                            if obj.get("status").and_then(|v| v.as_str()) == Some("error") {
                                return Err(BackendError::new(
                                    502,
                                    format!(
                                        "BY_RAG error envelope: {}",
                                        obj.get("message").unwrap_or(&Value::Null)
                                    ),
                                ));
                            }
                        }
                        amf_metrics::METRICS.observe(
                            match path {
                                "/v1/memory/search" => "byrag_search",
                                "/v1/memory/write" => "byrag_write",
                                "/v1/memory/read" => "byrag_read",
                                "/v1/memory/retrieve" => "byrag_retrieve",
                                _ => "byrag_other",
                            },
                            start.elapsed(),
                        );
                        self.upstream_degraded.store(false, Ordering::Relaxed);
                        return Ok(extract_data(&val));
                    }
                    let text = resp.text().await.unwrap_or_default();
                    let detail = extract_error_detail(&text, status.as_u16());
                    let err = BackendError::new(status.as_u16(), detail);
                    let retryable = status == StatusCode::TOO_MANY_REQUESTS
                        || status == StatusCode::BAD_GATEWAY
                        || status == StatusCode::SERVICE_UNAVAILABLE
                        || status == StatusCode::GATEWAY_TIMEOUT;
                    if idempotent && retryable && attempt + 1 < max_attempts {
                        tokio::time::sleep(Duration::from_millis(20 * (1u64 << attempt.min(5))))
                            .await;
                        last_err = Some(err);
                        continue;
                    }
                    return Err(err);
                }
                Err(e) => {
                    let err = if e.is_timeout() {
                        BackendError::new(504, format!("BY_RAG timeout: {e}"))
                    } else {
                        BackendError::unavailable(format!("BY_RAG connection error: {e}"))
                    };
                    self.upstream_degraded.store(true, Ordering::Relaxed);
                    if idempotent && attempt + 1 < max_attempts {
                        tokio::time::sleep(Duration::from_millis(20 * (1u64 << attempt.min(5))))
                            .await;
                        last_err = Some(err);
                        continue;
                    }
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| BackendError::unavailable("BY_RAG request failed")))
    }
}

/// Extract a human-readable `detail` string from upstream BY_RAG error bodies.
/// Supports FastAPI `{"detail": "..."}` (string or structured) and BY_RAG memory's
/// `{"status":"error","message":"...","code":...}` envelope.
fn extract_error_detail(text: &str, http_status: u16) -> String {
    if let Ok(val) = serde_json::from_str::<Value>(text) {
        if let Some(d) = val.get("detail") {
            if !d.is_null() {
                return d
                    .as_str()
                    .map(str::to_string)
                    .unwrap_or_else(|| d.to_string());
            }
        }
        if let Some(m) = val.get("message").and_then(Value::as_str) {
            if !m.trim().is_empty() {
                return m.to_string();
            }
        }
    }
    if text.is_empty() {
        format!("BY_RAG HTTP {http_status}")
    } else {
        text.chars().take(300).collect()
    }
}

/// Keep caller identities verbatim on outbound requests. Trimming only (we never rewrite
/// `user_id`/`actor_user_id` to a different namespace, so AMF, byrag-mem and BY_RAG doc
/// projection (`X-Tenant-Id`/`X-Workspace-Id`/`X-Actor-User-Id`) all share the exact same
/// identity strings). Also ensure non-empty scope fields are present.
fn encode_request_identities(val: &mut Value) {
    let Some(obj) = val.as_object_mut() else {
        return;
    };
    for key in ["tenant_id", "workspace_id"] {
        if let Some(Value::String(s)) = obj.get(key) {
            let t = s.trim().to_string();
            if &t != s {
                obj.insert(key.to_string(), Value::String(t));
            }
        }
    }
}

/// Response normalization hook: upstream preserves original identity strings verbatim.
fn decode_response_identities(_val: &mut Value) {}
/// Prevent cross-user / cross-tenant `entry_id` hijack and Qdrant point collisions on
/// upstream BY_RAG memory: BY_RAG uses `metadata.id` verbatim as its global `entry_id`
/// (`entries.entry_id UNIQUE` + Qdrant `point_id = UUIDv5(entry_id)`), so a caller-supplied
/// `metadata.id` lets one tenant/user overwrite another's row or vector point.
/// Upstream always receives a fresh UUID; the caller's original `metadata.id` (if any)
/// is preserved in `metadata.client_id` and returned as `client_id` by callers that care.
fn isolate_upstream_entry_id(meta: &mut serde_json::Map<String, Value>) {
    let custom = meta
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let uuid_hex = uuid::Uuid::new_v4().simple().to_string();
    meta.insert("id".into(), Value::String(uuid_hex));
    if let Some(orig) = custom {
        if orig.len() <= 256 {
            meta.entry("client_id".to_string())
                .or_insert_with(|| Value::String(orig));
        }
    }
}

/// Normalize upstream stats payload to AMF's canonical 3-tier shape.
/// Legacy `wm` / `knowledge_graph` / `graph` / `graph_enabled` are removed everywhere;
/// `by_tier` is rebuilt with only `preferences`, `semantic`, `stm` and `entries` is
/// recomputed from those three counts when `by_tier` was present.
fn normalize_upstream_stats(data: Value, file_root: &str) -> Value {
    let Some(mut obj) = data.as_object().cloned() else {
        return data;
    };
    let by_tier = obj.get("by_tier").and_then(Value::as_object).cloned();
    let count_from = |map: Option<&Map<String, Value>>, key: &str| -> i64 {
        map.and_then(|m| m.get(key))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let count_section = |section: &str, fallback: i64| -> i64 {
        obj.get(section)
            .and_then(Value::as_object)
            .and_then(|m| m.get("count"))
            .and_then(Value::as_i64)
            .unwrap_or(fallback)
    };
    // Prefer the upstream `by_tier` counts; fall back to per-section counts when absent.
    let pref_fallback = count_section("preferences", 0);
    let sem_fallback = count_section("semantic", 0);
    let stm_fallback = count_section("stm", 0);
    let p = count_from(by_tier.as_ref(), "preferences").max(0);
    let s = count_from(by_tier.as_ref(), "semantic").max(0);
    let st = count_from(by_tier.as_ref(), "stm").max(0);
    let p_eff = if by_tier.is_some() { p } else { pref_fallback };
    let s_eff = if by_tier.is_some() { s } else { sem_fallback };
    let st_eff = if by_tier.is_some() { st } else { stm_fallback };

    obj.remove("wm");
    obj.remove("knowledge_graph");
    obj.remove("graph_enabled");
    obj.remove("graph");

    if let Some(mut bt) = by_tier {
        bt.remove("wm");
        bt.remove("graph");
        bt.remove("knowledge_graph");
        bt.insert("preferences".into(), json!(p_eff));
        bt.insert("semantic".into(), json!(s_eff));
        bt.insert("stm".into(), json!(st_eff));
        obj.insert("by_tier".into(), Value::Object(bt));
        obj.insert("entries".into(), json!(p_eff + s_eff + st_eff));
    } else if let Some(e) = obj.get("entries").and_then(Value::as_i64) {
        obj.insert("entries".into(), json!(e.max(p_eff + s_eff + st_eff)));
    }

    let size_in = |section: &str| -> i64 {
        obj.get(section)
            .and_then(Value::as_object)
            .and_then(|m| m.get("size_bytes"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let pref_size = size_in("preferences");
    let sem_size = size_in("semantic");
    let stm_size = size_in("stm");

    obj.insert(
        "preferences".into(),
        json!({"count": p_eff, "size_bytes": pref_size}),
    );
    obj.insert(
        "semantic".into(),
        json!({"count": s_eff, "size_bytes": sem_size}),
    );
    obj.insert(
        "stm".into(),
        json!({"count": st_eff, "size_bytes": stm_size}),
    );
    obj.insert(
        "ltm".into(),
        json!({"count": p_eff + s_eff, "size_bytes": pref_size + sem_size}),
    );
    obj.insert("entries".into(), json!(p_eff + s_eff + st_eff));

    let files = obj.get("files").and_then(Value::as_i64).unwrap_or_else(|| {
        obj.get("file_first")
            .and_then(Value::as_object)
            .and_then(|m| m.get("files"))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    });
    let mut file_first = obj
        .get("file_first")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    file_first.insert("files".into(), json!(files));
    file_first
        .entry("size_bytes".to_string())
        .or_insert_with(|| json!(0));
    file_first
        .entry("root".to_string())
        .or_insert_with(|| json!(file_root));
    obj.insert("file_first".into(), Value::Object(file_first));
    Value::Object(obj)
}

/// 4xx upstream responses are never swallowed by fail-open (only transport/5xx errors are).
fn is_fail_open_eligible(err: &BackendError) -> bool {
    !(400..=499).contains(&err.status)
}

fn original_limit(req: &ReadRequest) -> i64 {
    req.limit.or(req.top_k).filter(|v| *v > 0).unwrap_or(15)
}

/// Canonicalize a preferences `/read` payload without touching native value types.
fn normalize_preferences_read(data: Value, has_key: bool) -> Value {
    if has_key {
        // Upstream returns the native value directly (`15`, `"123"`, `true`, `{..}`, `null`).
        if let Some(list) = data.as_array() {
            if let Some(item) = list
                .iter()
                .find(|v| v.get("key").is_some() || v.get("value").is_some())
            {
                if let Some(v) = item.get("value") {
                    return v.clone();
                }
            }
        }
        return data;
    }
    match data {
        Value::Null => json!({}),
        Value::Array(items) => {
            // Defensive: legacy list of `{key, value}` objects -> `{k: native}` map.
            let mut map = Map::new();
            for obj in items.iter().filter_map(Value::as_object) {
                if let Some(k) = obj.get("key").and_then(Value::as_str) {
                    map.insert(
                        k.to_string(),
                        obj.get("value").cloned().unwrap_or(Value::Null),
                    );
                }
            }
            Value::Object(map)
        }
        other => other,
    }
}

/// Extract the raw list of items from a `/read` stm payload (`[...]`, `{items:[...]}`, `{results:[...]}`).
fn raw_list_from_read(val: &Value) -> Vec<Value> {
    match val {
        Value::Array(items) => items.clone(),
        Value::Object(obj) => obj
            .get("items")
            .or_else(|| obj.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_else(|| {
                if obj.get("tier").is_some() || obj.get("metadata").is_some() {
                    vec![val.clone()]
                } else {
                    Vec::new()
                }
            }),
        _ => Vec::new(),
    }
}

/// Canonicalize an upstream stm `/read` payload: lifecycle/time filter the RAW items first
/// (superseded_by/TTL/timestamps live in `metadata`), then project to exact 15-key items in
/// chronological order, then truncate to `limit`.
fn normalize_stm_read(data: Value, filters: &TimeFilters, limit: i64) -> Vec<Value> {
    // `null` for a list-tier read means "no items"; never return null for stm.
    if data.is_null() {
        return Vec::new();
    }
    let raw = raw_list_from_read(&data);
    let kept: Vec<Value> = raw
        .into_iter()
        .filter(|it| it.is_object() && item_passes_filters(it, filters))
        .collect();
    let mut items = normalize_stm_read_list(Value::Array(kept));
    let keep = limit.max(0) as usize;
    if items.len() > keep {
        // Chronological oldest -> newest: keep the newest `keep` entries.
        let start = items.len() - keep;
        items = items.split_off(start);
    }
    items
}

/// Filter + canonicalize upstream search hits.
/// `tiers` (validated canonical subset) additionally drops hits from non-requested tiers
/// when an upstream ignores the `tiers` filter.
fn normalize_search_hits(
    val: &Value,
    filters: &TimeFilters,
    entity: &Option<String>,
    relation: &Option<String>,
    tiers: &Option<Vec<String>>,
    top_k: usize,
) -> Vec<Value> {
    let raw_hits: Vec<Value> = match val {
        Value::Array(arr) => arr.clone(),
        Value::Object(obj) => obj
            .get("hits")
            .or_else(|| obj.get("items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let fallback_tier: Option<&str> = tiers.as_ref().and_then(|t| {
        if t.len() == 1 {
            Some(t[0].as_str())
        } else {
            None
        }
    });
    let mut out = Vec::new();
    for hit in raw_hits {
        if !item_passes_filters(&hit, filters) {
            continue;
        }
        let fallback_owned: Option<Value> = match (
            fallback_tier,
            hit.get("tier").and_then(Value::as_str),
            hit.get("metadata")
                .and_then(|m| m.get("tier"))
                .and_then(Value::as_str),
        ) {
            (Some(ft), None, None) => {
                let mut h = hit.clone();
                if let Some(obj) = h.as_object_mut() {
                    obj.insert("tier".to_string(), json!(ft));
                }
                Some(h)
            }
            _ => None,
        };
        let hit_ref = fallback_owned.as_ref().unwrap_or(&hit);
        let Some(normalized) = normalize_search_hit(hit_ref) else {
            // Non-canonical tiers (`wm`, `graph`, unknown) are dropped.
            continue;
        };
        if let Some(allowed) = tiers {
            let hit_tier = normalized.get("tier").and_then(Value::as_str).unwrap_or("");
            if !allowed.iter().any(|t| t == hit_tier) {
                continue;
            }
        }
        if !item_matches_entity_relation(&normalized, entity, relation) {
            continue;
        }
        out.push(normalized);
        if out.len() >= top_k {
            break;
        }
    }
    out
}

/// Build the outbound `/v1/memory/write` body from the normalized write + original request.
fn build_write_body(req: &WriteRequest, norm: &NormalizedWrite) -> Value {
    let mut body = Map::new();
    body.insert("tenant_id".into(), json!(req.tenant_id.trim()));
    body.insert("workspace_id".into(), json!(req.workspace_id.trim()));
    body.insert("tier".into(), json!(norm.tier));
    body.insert("scope".into(), json!(norm.scope));
    // Send raw caller `content` (fallback text) rather than `norm.content` so upstream's
    // text fallback precedence (`data.text` -> `data` string -> `content` -> `data` stringified)
    // sees the exact same raw inputs `normalize_write` just validated locally.
    body.insert("content".into(), json!(req.content));
    if let Some(conv) = &norm.conversation_id {
        body.insert("conversation_id".into(), json!(conv));
    } else if let Some(c) = &req.conversation_id {
        body.insert("conversation_id".into(), json!(c));
    }
    if let Some(target) = canonical_target_for_tier(&norm.tier) {
        body.insert("target".into(), json!(target));
    }
    match norm.tier.as_str() {
        "preferences" | "stm" => {
            body.insert("user_id".into(), json!(norm.owner));
        }
        _ => {
            if let Some(uid) = &req.user_id {
                body.insert("user_id".into(), json!(uid));
            }
        }
    }
    if let Some(key) = &norm.key {
        body.insert("key".into(), json!(key));
    }
    if let Some(value) = &req.value {
        body.insert("value".into(), value.clone());
    }
    if let Some(actor) = &req.actor_user_id {
        body.insert("actor_user_id".into(), json!(actor));
    }
    if let Some(role) = &req.actor_role {
        body.insert("actor_role".into(), json!(role));
    }

    // Pass caller's RAW `data` (if any) through verbatim so `byrag-mem` applies the
    // identical tolerant salvage + `format_repaired` audit on identical inputs.
    if let Some(d) = &req.data {
        body.insert("data".into(), d.clone());
    }

    // Open metadata bag (custom business keys + explicit metadata fields) preserved as-is;
    // mirror legacy `subject`/`relation`/`obj` (if provided and no explicit `relationship`) into
    // `metadata.relationship` so `byrag-mem` and `local` store identical `data.relationship`.
    // `metadata.id` is isolated so callers cannot overwrite another row via `metadata.id`.
    let mut meta = req.metadata.clone();
    if norm.tier == "preferences" {
        meta.insert("retain_preference_history".into(), json!(true));
    }
    if meta.get("relationship").is_none_or(Value::is_null) {
        if let Some(rel) = norm.data.get("relationship").filter(|v| !v.is_null()) {
            meta.insert("relationship".into(), rel.clone());
        }
    }
    isolate_upstream_entry_id(&mut meta);
    if let Some(task_id) = req
        .task_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        meta.entry("task_id".to_string())
            .or_insert_with(|| json!(task_id));
    }
    body.insert("metadata".into(), Value::Object(meta));

    for (field, v) in [
        ("occurred_at", &req.occurred_at),
        ("occurred_from", &req.occurred_from),
        ("occurred_to", &req.occurred_to),
        ("valid_from", &req.valid_from),
        ("valid_until", &req.valid_until),
        ("expires_at", &req.expires_at),
    ] {
        if let Some(val) = v {
            body.insert(field.into(), val.clone());
        } else if let Some(val) = norm.data.get(field).filter(|x| !x.is_null()) {
            body.insert(field.into(), val.clone());
        }
    }
    if let Some(sup) = &req.supersedes {
        if !sup.is_empty() {
            body.insert("supersedes".into(), json!(sup));
        }
    }
    if req.auto_supersede == Some(true) {
        body.insert("auto_supersede".into(), json!(true));
    }
    if let Some(ttl) = req.ttl_s {
        body.insert("ttl_s".into(), json!(ttl));
    }
    Value::Object(body)
}

/// Enrich the upstream `/v1/memory/write` response into the canonical write result.
fn normalize_write_response(mut val: Value, norm: &NormalizedWrite) -> Value {
    let Some(obj) = val.as_object_mut() else {
        return val;
    };
    let actual_entry_id = obj
        .get("entry_id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            obj.get("data")
                .and_then(|d| d.get("entry_id"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    // Normalize `superseded`: keep both conventions (`superseded` + `superseded_entry_ids`).
    let from_superseded = obj.get("superseded").and_then(Value::as_array).cloned();
    let from_ids = obj
        .get("superseded_entry_ids")
        .and_then(Value::as_array)
        .cloned();
    if from_superseded.is_none() {
        if let Some(ids) = &from_ids {
            obj.insert("superseded".into(), Value::Array(ids.clone()));
        } else {
            obj.insert("superseded".into(), Value::Array(Vec::new()));
        }
    }
    if from_ids.is_none() {
        if let Some(sup) = &from_superseded {
            obj.insert("superseded_entry_ids".into(), Value::Array(sup.clone()));
        }
    }
    // Canonical `data` (exact 11/15/15 keys) with the upstream-assigned entry_id.
    let mut resp_data = obj
        .get("data")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| norm.data.clone());
    if !actual_entry_id.is_empty() {
        resp_data.insert("entry_id".into(), json!(actual_entry_id));
    }
    let view = json!({
        "data": Value::Object(resp_data),
        "metadata": Value::Object(norm.metadata.clone()),
        "entry_id": actual_entry_id,
    });
    let canonical = canonical_data_for_item(&norm.tier, &view);
    obj.insert("data".into(), Value::Object(canonical));
    val
}

/// Build the outbound `/v1/memory/search` body with explicit canonical tiers and over-fetch.
fn build_search_body(req: &SearchRequest, tiers: &Option<Vec<String>>) -> Value {
    let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    let Some(obj) = body.as_object_mut() else {
        return body;
    };
    let requested_top_k = req.top_k.clamp(1, 100);
    let tiers_out: Vec<String> = match tiers {
        Some(list) if !list.is_empty() => list.clone(),
        _ => CANONICAL_TIERS.iter().map(|s| (*s).to_string()).collect(),
    };
    obj.insert("tiers".into(), json!(tiers_out));
    obj.insert("top_k".into(), json!(overfetch_top_k(requested_top_k)));
    // `include_superseded` is only sent when true (skip_serializing_if already handles it).
    if let Some(Value::Null) = obj.get("as_of") {
        obj.remove("as_of");
    }
    if let Some(Value::Null) = obj.get("valid_at") {
        obj.remove("valid_at");
    }
    let (entity, relation) = salvage_entity_relation(&req.entity, &req.relation);
    obj.remove("entity");
    obj.remove("relation");
    if let Some(e) = entity {
        obj.insert("entity".into(), json!(e));
    }
    if let Some(r) = relation {
        obj.insert("relation".into(), json!(r));
    }
    body
}

/// Build the outbound `/v1/memory/read` body (serialized request + over-fetch limit).
fn build_read_body(req: &ReadRequest, limit: i64) -> Value {
    let mut body = serde_json::to_value(req).unwrap_or_else(|_| json!({}));
    let Some(obj) = body.as_object_mut() else {
        return body;
    };
    obj.remove("limit");
    obj.remove("top_k");
    obj.insert("limit".into(), json!(limit));
    if let Some(Value::Null) = obj.get("as_of") {
        obj.remove("as_of");
    }
    if let Some(Value::Null) = obj.get("valid_at") {
        obj.remove("valid_at");
    }
    body
}

/// Build the outbound `/v1/memory/retrieve` body. Each query item carries its own
/// `as_of`/`valid_at`/`exclude_recent_turns`/`include_superseded`/`entity`/`relation`;
/// none of those are placed on the request envelope.
fn build_retrieve_body(req: &RetrieveRequest) -> Value {
    let mut body = json!({
        "tenant_id": req.tenant_id.trim(),
        "workspace_id": req.workspace_id.trim(),
        "queries": [],
    });
    if let Some(actor) = &req.actor_user_id {
        body["actor_user_id"] = json!(actor);
    }
    if let Some(role) = &req.actor_role {
        body["actor_role"] = json!(role);
    }
    if let Some(timeout_ms) = req.timeout_ms {
        body["timeout_ms"] = json!(timeout_ms);
    }
    let mut queries_out = Vec::with_capacity(req.queries.len());
    for q in &req.queries {
        let mut item = serde_json::to_value(q).unwrap_or_else(|_| json!({}));
        let Some(obj) = item.as_object_mut() else {
            queries_out.push(item);
            continue;
        };
        // Lift any `as_of`/`valid_at`/`exclude_recent_turns` the caller put in `extra`.
        if obj.get("as_of").is_none_or(Value::is_null) {
            obj.remove("as_of");
        }
        if obj.get("valid_at").is_none_or(Value::is_null) {
            obj.remove("valid_at");
        }
        if obj.get("include_superseded") == Some(&Value::Bool(false)) {
            obj.remove("include_superseded");
        }
        let (entity, relation) = salvage_entity_relation(&q.entity, &q.relation);
        obj.remove("entity");
        obj.remove("relation");
        if let Some(e) = entity {
            obj.insert("entity".into(), json!(e));
        }
        if let Some(r) = relation {
            obj.insert("relation".into(), json!(r));
        }
        let kind = q.kind.trim().to_ascii_lowercase();
        if kind == "search" {
            // Explicit tiers only contain canonical tiers; drop legacy `wm`/`graph`.
            let cleaned: Vec<String> = q
                .tiers
                .as_ref()
                .map(|list| {
                    list.iter()
                        .map(|t| t.trim().to_ascii_lowercase())
                        .filter(|t| is_canonical_tier(t))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let tiers_out: Vec<String> = if cleaned.is_empty() {
                if let Some(tier) = q.tier.as_deref().map(|t| t.trim().to_ascii_lowercase()) {
                    if is_canonical_tier(&tier) {
                        vec![tier]
                    } else {
                        Vec::new()
                    }
                } else {
                    CANONICAL_TIERS.iter().map(|s| (*s).to_string()).collect()
                }
            } else {
                cleaned
            };
            obj.remove("tiers");
            if !tiers_out.is_empty() {
                obj.insert("tiers".into(), json!(tiers_out));
            }
            let requested_top_k = q.top_k.unwrap_or(5).clamp(1, 100);
            obj.insert("top_k".into(), json!(overfetch_top_k(requested_top_k)));
            if let Some(t) = obj.get("tier").and_then(Value::as_str) {
                if !is_canonical_tier(t) {
                    obj.remove("tier");
                }
            }
        }
        queries_out.push(item);
    }
    body["queries"] = Value::Array(queries_out);
    body
}

/// Find the original query for a retrieve lane result (match by name first, then by position).
fn find_query_for_result<'a>(
    queries: &'a [RetrieveQuery],
    result: &RetrieveItemResult,
    idx: usize,
) -> Option<&'a RetrieveQuery> {
    queries
        .iter()
        .find(|q| q.name == result.name)
        .or_else(|| queries.get(idx))
}

fn lane_time_filters(q: &RetrieveQuery) -> TimeFilters {
    let include = q.include_superseded.unwrap_or(false);
    TimeFilters::from_request_parts(&q.as_of, &q.valid_at, include).unwrap_or_default()
}

fn lane_top_k(q: &RetrieveQuery, is_search: bool) -> usize {
    if is_search {
        q.top_k
            .filter(|v| *v > 0)
            .map(|v| v.min(100) as usize)
            .unwrap_or(usize::MAX)
    } else {
        usize::MAX
    }
}

/// Post-process a successful retrieve lane payload according to its query kind & tier.
fn normalize_retrieve_lane_data(q: &RetrieveQuery, data: Value) -> Value {
    let kind = q.kind.trim().to_ascii_lowercase();
    let tier = q
        .tier
        .as_deref()
        .map(|t| t.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if kind == "search" {
        let filters = lane_time_filters(q);
        let (entity, relation) = salvage_entity_relation(&q.entity, &q.relation);
        let top_k = lane_top_k(q, true);
        let lane_tiers: Option<Vec<String>> = q
            .tiers
            .as_ref()
            .map(|list| {
                list.iter()
                    .map(|t| t.trim().to_ascii_lowercase())
                    .filter(|t| is_canonical_tier(t))
                    .collect::<Vec<_>>()
            })
            .filter(|list| !list.is_empty())
            .or_else(|| {
                q.tier
                    .as_deref()
                    .map(|t| t.trim().to_ascii_lowercase())
                    .filter(|t| is_canonical_tier(t))
                    .map(|t| vec![t])
            });
        let hits = normalize_search_hits(&data, &filters, &entity, &relation, &lane_tiers, top_k);
        if let Some(mut obj) = data.as_object().cloned() {
            obj.insert("hits".into(), Value::Array(hits));
            Value::Object(obj)
        } else {
            json!({"hits": hits})
        }
    } else if tier == "stm" {
        let filters = lane_time_filters(q);
        let limit = q
            .limit
            .filter(|v| *v > 0)
            .unwrap_or_else(|| q.top_k.filter(|v| *v > 0).unwrap_or(15));
        // Upstream already applied `exclude_recent_turns` (passed inside `queries[]`);
        // do NOT re-apply it here to avoid double-filtering the tail.
        // (Retrieve lanes do NOT over-fetch `limit`: upstream returns the newest N.)
        Value::Array(normalize_stm_read(data, &filters, limit))
    } else if tier == "preferences" {
        let has_key = q
            .key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        if q.extra.get("include_provenance") == Some(&Value::Bool(true)) && data.is_array() {
            data
        } else {
            normalize_preferences_read(data, has_key)
        }
    } else {
        data
    }
}

fn extract_data(val: &Value) -> Value {
    if let Some(obj) = val.as_object() {
        if obj.get("status").and_then(|v| v.as_str()) == Some("success") {
            if let Some(data) = obj.get("data") {
                return data.clone();
            }
        }
    }
    val.clone()
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name).ok().map(|s| s.trim().to_lowercase()) {
        Some(v) if ["1", "true", "yes", "on"].contains(&v.as_str()) => true,
        Some(v) if ["0", "false", "no", "off"].contains(&v.as_str()) => false,
        _ => default,
    }
}

/// Filter expired items from upstream BY_RAG search/read/retrieve responses when
/// the upstream exposes `metadata.expires_at_s`, `metadata.ttl_s`, or top-level equivalents.
fn filter_expired_value(val: Value) -> Value {
    match val {
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .map(filter_expired_value)
                .filter(|item| !item.is_null())
                .collect(),
        ),
        Value::Object(mut obj) => {
            if let Some(Value::Array(hits)) = obj.get("hits") {
                let filtered: Vec<Value> =
                    hits.iter().filter(|h| !item_expired(h)).cloned().collect();
                obj.insert("hits".into(), Value::Array(filtered));
            }
            if let Some(Value::Array(items)) = obj.get("items") {
                let filtered: Vec<Value> =
                    items.iter().filter(|h| !item_expired(h)).cloned().collect();
                obj.insert("items".into(), Value::Array(filtered));
            }
            if let Some(Value::Array(results)) = obj.get("results") {
                if results.iter().any(|r| r.get("ok").is_some()) {
                    // Batch retrieve envelope: keep every lane result (`ok`/`error`)
                    // intact and filter expired hits inside each lane's `data`.
                    let mut updated = results.clone();
                    for item in &mut updated {
                        if let Some(data) = item.get_mut("data") {
                            let filtered = filter_expired_value(std::mem::take(data));
                            *data = filtered;
                        }
                    }
                    obj.insert("results".into(), Value::Array(updated));
                } else {
                    let filtered: Vec<Value> = results
                        .iter()
                        .filter(|h| !item_expired(h))
                        .cloned()
                        .collect();
                    obj.insert("results".into(), Value::Array(filtered));
                }
            }
            if obj.contains_key("hits") || obj.contains_key("results") || obj.contains_key("items")
            {
                Value::Object(obj)
            } else if let Some(meta) = obj.get("metadata").and_then(Value::as_object) {
                if entry_expired(meta) {
                    Value::Null
                } else {
                    Value::Object(obj)
                }
            } else if entry_expired(&obj) {
                Value::Null
            } else {
                Value::Object(obj)
            }
        }
        other => other,
    }
}

fn item_expired(item: &Value) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    if let Some(meta) = obj.get("metadata").and_then(Value::as_object) {
        if entry_expired(meta) {
            return true;
        }
    }
    entry_expired(obj)
}

#[async_trait::async_trait]
impl MemoryBackend for ByragHttpBackend {
    fn name(&self) -> &str {
        "byrag_http"
    }

    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        // Local 422/403 + tolerant salvage parity with `profile=simple`. `wm`/`graph`
        // tiers and targets are rejected here BEFORE any upstream HTTP call.
        let norm = normalize_write(&req)?;
        let mut body = build_write_body(&req, &norm);
        encode_request_identities(&mut body);
        self.request_json(Method::POST, "/v1/memory/write", Some(&body), false)
            .await
            .map(|mut v| {
                decode_response_identities(&mut v);
                normalize_write_response(v, &norm)
            })
    }

    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        // Explicit `wm`/`graph` tiers -> local 422, never forwarded, never fail-open.
        let tiers = validate_search_tiers(&req.tiers)?;
        let filters = TimeFilters::from_search(&req)?;
        let (entity, relation) = validate_entity_relation_filters(&req.entity, &req.relation)?;
        let top_k = req.top_k.max(1) as usize;
        let mut body = build_search_body(&req, &tiers);
        if let Some(obj) = body.as_object_mut() {
            if let Some(r) = &relation {
                obj.insert("relation".into(), json!(r));
            }
            if let Some(e) = &entity {
                obj.insert("entity".into(), json!(e));
            }
        }
        encode_request_identities(&mut body);
        match self
            .request_json(Method::POST, "/v1/memory/search", Some(&body), true)
            .await
        {
            Ok(v) => {
                let hits = normalize_search_hits(&v, &filters, &entity, &relation, &tiers, top_k);
                let mut out = json!({"hits": hits});
                if let Some(degraded) = v.get("degraded") {
                    out["degraded"] = degraded.clone();
                }
                decode_response_identities(&mut out);
                Ok(out)
            }
            Err(e) if self.fail_open_search && is_fail_open_eligible(&e) => {
                amf_metrics::METRICS.inc_counter("byrag_fail_open_search");
                tracing::warn!(status = e.status, "BY_RAG search failed; failing open");
                Ok(json!({"hits": [], "degraded": true}))
            }
            Err(e) if e.status == 401 || e.status == 403 => {
                amf_metrics::METRICS.inc_counter("byrag_auth_error_search");
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        // `wm`/`graph` (or unknown) tiers -> local 422 even when fail_open_read is true.
        let tier = assert_supported_tier(&req.tier)?;
        let filters = TimeFilters::from_read(&req)?;
        let has_key = req
            .key
            .as_deref()
            .map(str::trim)
            .is_some_and(|k| !k.is_empty());
        let requested_limit = original_limit(&req);
        // Over-fetch so local lifecycle/time filtering can still fill the requested limit.
        let upstream_limit = overfetch_top_k(requested_limit);
        let mut body = build_read_body(&req, upstream_limit);
        encode_request_identities(&mut body);
        match self
            .request_json(Method::POST, "/v1/memory/read", Some(&body), true)
            .await
        {
            Ok(v) => {
                let out = match tier.as_str() {
                    "stm" => {
                        // `exclude_recent_turns` is forwarded to upstream (inside the body)
                        // and trusted there; it is NOT re-applied locally (no double-filter).
                        Value::Array(normalize_stm_read(v, &filters, requested_limit))
                    }
                    "preferences"
                        if req.extra.get("include_provenance") == Some(&Value::Bool(true))
                            && v.is_array() =>
                    {
                        let rows = v.as_array().expect("checked above");
                        Value::Array(
                            rows.iter()
                                .skip(rows.len().saturating_sub(requested_limit.max(1) as usize))
                                .cloned()
                                .collect(),
                        )
                    }
                    "preferences" => normalize_preferences_read(v, has_key),
                    _ => v,
                };
                let mut out = out;
                decode_response_identities(&mut out);
                Ok(out)
            }
            Err(e) if self.fail_open_read && is_fail_open_eligible(&e) => {
                amf_metrics::METRICS.inc_counter("byrag_fail_open_read");
                tracing::warn!(status = e.status, tier = %tier, "BY_RAG read failed; failing open");
                Ok(match tier.as_str() {
                    "stm" => Value::Array(Vec::new()),
                    "preferences" if has_key => Value::Null,
                    "preferences" => json!({}),
                    _ => Value::Null,
                })
            }
            Err(e) if e.status == 401 || e.status == 403 => {
                amf_metrics::METRICS.inc_counter("byrag_auth_error_read");
                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    async fn get(&self, req: GetRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let mut body = serde_json::to_value(req)?;
        encode_request_identities(&mut body);
        self.request_json(Method::POST, "/v1/memory/get", Some(&body), true)
            .await
            .map(|mut v| {
                let mut filtered = filter_expired_value(std::mem::take(&mut v));
                decode_response_identities(&mut filtered);
                filtered
            })
    }

    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let mut body = serde_json::to_value(req)?;
        encode_request_identities(&mut body);
        self.request_json(Method::POST, "/v1/memory/delete", Some(&body), false)
            .await
            .map(|mut v| {
                decode_response_identities(&mut v);
                if let Some(obj) = v.as_object_mut() {
                    if let Some(d) = obj.get("deleted").and_then(Value::as_i64) {
                        obj.insert("deleted".into(), Value::Bool(d > 0));
                        obj.entry("deleted_count".to_string())
                            .or_insert_with(|| json!(d));
                    }
                }
                v
            })
    }

    async fn stats(&self, tenant_id: &str, workspace_id: &str) -> Result<Value, BackendError> {
        require_scope(tenant_id, workspace_id)?;
        let mut body = json!({"tenant_id": tenant_id, "workspace_id": workspace_id});
        encode_request_identities(&mut body);
        self.request_json(Method::POST, "/v1/memory/stats", Some(&body), true)
            .await
            .map(|data| normalize_upstream_stats(data, ""))
    }

    async fn rebuild_index(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Result<Value, BackendError> {
        require_scope(tenant_id, workspace_id)?;
        let mut body = json!({"tenant_id": tenant_id, "workspace_id": workspace_id});
        encode_request_identities(&mut body);
        self.request_json(Method::POST, "/v1/memory/index/rebuild", Some(&body), false)
            .await
    }

    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        if !self.retrieve_enabled() {
            return Err(BackendError::new(
                501,
                "batch retrieve disabled by AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED",
            ));
        }
        if req.queries.is_empty() {
            return Ok(RetrieveData {
                results: Vec::new(),
                backend_calls: 0,
            });
        }
        let queries = req.queries.clone();
        let mut body = build_retrieve_body(&req);
        encode_request_identities(&mut body);
        let val = match self
            .request_json(Method::POST, "/v1/memory/retrieve", Some(&body), true)
            .await
        {
            Ok(v) => {
                let mut filtered = filter_expired_value(v);
                decode_response_identities(&mut filtered);
                filtered
            }
            Err(e) if e.status == 404 || e.status == 501 => {
                self.retrieve_supported.store(false, Ordering::Relaxed);
                amf_metrics::METRICS.inc_counter("byrag_retrieve_fallback");
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        let mut data: RetrieveData = if val.is_array() {
            RetrieveData {
                results: serde_json::from_value(val)?,
                backend_calls: 1,
            }
        } else {
            serde_json::from_value::<RetrieveData>(val).map_err(|e| {
                BackendError::internal(format!("BY_RAG invalid retrieve payload: {e}"))
            })?
        };
        // AMF issued ONE HTTP call to upstream /v1/memory/retrieve.
        data.backend_calls = 1;
        for (idx, result) in data.results.iter_mut().enumerate() {
            if !result.ok {
                continue;
            }
            let Some(q) = find_query_for_result(&queries, result, idx) else {
                continue;
            };
            if let Some(lane_data) = result.data.take() {
                result.data = Some(normalize_retrieve_lane_data(q, lane_data));
            }
        }
        Ok(data)
    }

    async fn status(&self) -> Value {
        let base = match self
            .request_json(Method::GET, "/v1/memory/status", None, true)
            .await
        {
            Ok(v) => json!({
                "backend": "byrag_http",
                "store": "byrag",
                "retrieve": if self.retrieve_enabled() { "batch_or_fanout" } else { "fanout" },
                "bulk_retrieve": self.retrieve_enabled(),
                "upstream": v,
                "delegated_capabilities": "Qdrant/Neo4j/rerank/vector are reported by upstream BY_RAG status",
                "base_url": self.base_url,
                "degraded": false,
            }),
            Err(e) => {
                json!({
                    "backend": "byrag_http",
                    "store": "byrag",
                    "retrieve": "fanout",
                    "bulk_retrieve": self.retrieve_enabled(),
                    "base_url": self.base_url,
                    "delegated_capabilities": "Qdrant/Neo4j/rerank/vector are reported by upstream BY_RAG status",
                    "upstream_error": e.detail,
                    "degraded": true,
                })
            }
        };
        base
    }
}

#[cfg(test)]
mod interop_tests {
    use super::*;

    #[test]
    fn identities_pass_through_verbatim_without_namespace_rewriting() {
        let mut body = json!({
            "tenant_id": "acme.com",
            "workspace_id": "ws.default",
            "actor_user_id": "alice.chen@example.com",
            "user_id": "alice.chen@example.com"
        });
        encode_request_identities(&mut body);
        assert_eq!(body["tenant_id"], "acme.com");
        assert_eq!(body["workspace_id"], "ws.default");
        assert_eq!(body["actor_user_id"], "alice.chen@example.com");
        assert_eq!(body["user_id"], "alice.chen@example.com");
    }

    #[test]
    fn isolate_upstream_entry_id_replaces_metadata_id_with_fresh_uuid() {
        let mut m1 = serde_json::from_value::<serde_json::Map<String, Value>>(
            json!({"id": "shared-id", "key": "k"}),
        )
        .unwrap();
        let mut m2 = m1.clone();
        isolate_upstream_entry_id(&mut m1);
        isolate_upstream_entry_id(&mut m2);
        assert_ne!(
            m1.get("id"),
            m2.get("id"),
            "two writes must never share entry_id"
        );
        assert_eq!(
            m1.get("client_id").and_then(Value::as_str),
            Some("shared-id")
        );
        assert_eq!(m1.get("key").and_then(Value::as_str), Some("k"));

        let mut clean = serde_json::Map::new();
        isolate_upstream_entry_id(&mut clean);
        assert!(clean.get("id").and_then(Value::as_str).is_some());
        assert!(clean.get("client_id").is_none());
    }

    #[test]
    fn extract_error_detail_handles_byrag_envelope_and_fastapi_detail() {
        assert_eq!(
            extract_error_detail(
                r#"{"status":"error","message":"Invalid tenant_id","code":422}"#,
                422
            ),
            "Invalid tenant_id"
        );
        assert_eq!(
            extract_error_detail(r#"{"detail":"memory user scope denied"}"#, 403),
            "memory user scope denied"
        );
        let structured = extract_error_detail(r#"{"detail":[{"loc":["body","key"]}]}"#, 422);
        assert!(structured.contains("body"), "{structured}");
        assert_eq!(extract_error_detail("upstream down", 503), "upstream down");
        assert_eq!(extract_error_detail("", 502), "BY_RAG HTTP 502");
    }

    #[test]
    fn normalize_upstream_stats_maps_by_tier_to_canonical_shape() {
        let raw = json!({
            "entries": 15,
            "by_tier": {"preferences": 2, "stm": 3, "wm": 1, "semantic": 4, "graph": 5},
            "files": 6,
            "index": {"vector_enabled": true}
        });
        let out = normalize_upstream_stats(raw, "");
        assert_eq!(out["stm"]["count"], 3);
        assert_eq!(out["preferences"]["count"], 2);
        assert_eq!(out["semantic"]["count"], 4);
        assert_eq!(out["ltm"]["count"], 6);
        assert_eq!(out["entries"], 9, "entries = preferences + semantic + stm");
        assert_eq!(
            out["by_tier"],
            json!({"preferences": 2, "semantic": 4, "stm": 3}),
            "by_tier must only expose canonical tiers"
        );
        assert!(out.get("wm").is_none(), "wm must be removed");
        assert!(
            out.get("knowledge_graph").is_none(),
            "knowledge_graph must be removed"
        );
        assert!(
            out.get("graph_enabled").is_none(),
            "graph_enabled must be removed"
        );
        assert!(out.get("graph").is_none(), "graph must be removed");
        assert_eq!(out["file_first"]["files"], 6);
        assert_eq!(out["file_first"]["size_bytes"], 0);
        assert_eq!(out["index"], json!({"vector_enabled": true}));
        for v in [
            &out["preferences"],
            &out["semantic"],
            &out["stm"],
            &out["ltm"],
        ] {
            assert_eq!(v["size_bytes"], 0);
        }
    }
}

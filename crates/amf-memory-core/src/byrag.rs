use crate::entry_expired;
use amf_contract::*;
use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Value};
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
                    let detail = serde_json::from_str::<Value>(&text)
                        .ok()
                        .and_then(|v| {
                            v.get("detail")
                                .and_then(|d| d.as_str())
                                .map(|s| s.to_string())
                        })
                        .unwrap_or_else(|| {
                            if text.is_empty() {
                                format!("BY_RAG HTTP {status}")
                            } else {
                                text.chars().take(300).collect()
                            }
                        });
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
        let body = serde_json::to_value(req)?;
        self.request_json(Method::POST, "/v1/memory/write", Some(&body), false)
            .await
    }

    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let body = serde_json::to_value(req)?;
        match self
            .request_json(Method::POST, "/v1/memory/search", Some(&body), true)
            .await
        {
            Ok(v) => {
                // Normalize raw list into {"hits": [...]} when upstream returns an array
                let filtered = filter_expired_value(v);
                if filtered.is_array() {
                    Ok(json!({"hits": filtered}))
                } else {
                    Ok(filtered)
                }
            }
            Err(e) if self.fail_open_search && e.status != 401 && e.status != 403 => {
                amf_metrics::METRICS.inc_counter("byrag_fail_open_search");
                tracing::warn!(status = e.status, "BY_RAG search failed; failing open");
                let degraded = json!({"hits": [], "degraded": true});
                Ok(degraded)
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
        let tier = req.tier.trim().to_lowercase();
        let body = serde_json::to_value(req)?;
        match self
            .request_json(Method::POST, "/v1/memory/read", Some(&body), true)
            .await
        {
            Ok(v) => {
                let filtered = filter_expired_value(v);
                if filtered.is_null() && tier == "preferences" {
                    Ok(json!({}))
                } else {
                    Ok(filtered)
                }
            }
            Err(e) if self.fail_open_read && e.status != 401 && e.status != 403 => {
                amf_metrics::METRICS.inc_counter("byrag_fail_open_read");
                tracing::warn!(status = e.status, tier = %tier, "BY_RAG read failed; failing open");
                Ok(match tier.as_str() {
                    "stm" => Value::Array(Vec::new()),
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
        let body = serde_json::to_value(req)?;
        self.request_json(Method::POST, "/v1/memory/get", Some(&body), true)
            .await
            .map(filter_expired_value)
    }

    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let body = serde_json::to_value(req)?;
        self.request_json(Method::POST, "/v1/memory/delete", Some(&body), false)
            .await
    }

    async fn stats(&self, tenant_id: &str, workspace_id: &str) -> Result<Value, BackendError> {
        require_scope(tenant_id, workspace_id)?;
        self.request_json(
            Method::POST,
            "/v1/memory/stats",
            Some(&json!({"tenant_id": tenant_id, "workspace_id": workspace_id})),
            true,
        )
        .await
    }

    async fn rebuild_index(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Result<Value, BackendError> {
        require_scope(tenant_id, workspace_id)?;
        self.request_json(
            Method::POST,
            "/v1/memory/index/rebuild",
            Some(&json!({"tenant_id": tenant_id, "workspace_id": workspace_id})),
            false,
        )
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
        let body = serde_json::to_value(req)?;
        let val = match self
            .request_json(Method::POST, "/v1/memory/retrieve", Some(&body), true)
            .await
        {
            Ok(v) => filter_expired_value(v),
            Err(e) if e.status == 404 || e.status == 501 => {
                self.retrieve_supported.store(false, Ordering::Relaxed);
                amf_metrics::METRICS.inc_counter("byrag_retrieve_fallback");
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        if val.is_array() {
            return Ok(RetrieveData {
                results: serde_json::from_value(val)?,
                backend_calls: 1,
            });
        }
        serde_json::from_value::<RetrieveData>(val)
            .map_err(|e| BackendError::internal(format!("BY_RAG invalid retrieve payload: {e}")))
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

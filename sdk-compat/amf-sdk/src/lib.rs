//! First-class Rust client SDK for Agent-MemoryForge's `/v1/memory/*` and `/v1/chat/stream` APIs.
//!
//! Mirrors Python's `agent_memory_lib.MemoryClient` contract:
//! - Service key header is `x-agent-memory-service-key`, JWT header is `Authorization: Bearer <jwt>`,
//!   and workspace routing header is `x-workspace-id`.
//! - `with_scope`, `with_actor`, and `builder` share the underlying `reqwest::Client` connection pool.

use futures::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

pub const SDK_MEMORY_CONTEXT_RULES: &str = "## Memory Use Rules\n\
- Use the memory context as supporting evidence for the next answer.\n\
- Prefer the user's current message if it conflicts with memory.\n\
- Do not expose internal memory identifiers or storage details unless the user asks for sources.";

#[derive(Debug, thiserror::Error)]
pub enum MemoryClientError {
    #[error("HTTP error {status}: {message}")]
    Http {
        status: u16,
        message: String,
        body: Option<Value>,
    },
    #[error("Request timeout after {attempts} attempts ({timeout:?})")]
    Timeout { attempts: usize, timeout: Duration },
    #[error("Connection failed after {attempts} attempts: {message}")]
    Connection { attempts: usize, message: String },
    #[error("Invalid JSON response from memory service: {0}")]
    InvalidJson(String),
    #[error("API failure: {0}")]
    Api(String),
    #[error("Invalid URL: {0}")]
    InvalidUrl(String),
}

impl MemoryClientError {
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::Http { status, .. } => Some(*status),
            Self::Timeout { .. } => Some(408),
            Self::Connection { .. } => Some(503),
            _ => None,
        }
    }
}

pub type Result<T> = std::result::Result<T, MemoryClientError>;

#[derive(Debug, Clone)]
pub struct MemoryClientConfig {
    pub base_url: String,
    pub timeout: Duration,
    pub max_retries: usize,
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
    pub api_key: Option<String>,
    pub access_token: Option<String>,
    pub actor_user_id: Option<String>,
    pub actor_role: Option<String>,
}

impl Default for MemoryClientConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8001".into(),
            timeout: Duration::from_secs(15),
            max_retries: 3,
            tenant_id: None,
            workspace_id: None,
            api_key: std::env::var("MEMORY_SERVICE_API_KEY")
                .ok()
                .or_else(|| std::env::var("AGENT_MEMORY_SERVICE_API_KEY").ok())
                .filter(|s| !s.trim().is_empty()),
            access_token: std::env::var("AGENT_MEMORY_GATEWAY_ACCESS_TOKEN")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            actor_user_id: None,
            actor_role: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub id: Option<String>,
    pub data: String,
}

impl SseEvent {
    pub fn json(&self) -> Result<Value> {
        serde_json::from_str(&self.data).map_err(|e| MemoryClientError::InvalidJson(e.to_string()))
    }

    pub fn text_delta(&self) -> Option<String> {
        let v: Value = serde_json::from_str(&self.data).ok()?;
        for key in ["token", "text", "delta", "answer"] {
            if let Some(s) = v.get(key).and_then(|x| x.as_str()) {
                return Some(s.to_string());
            }
        }
        v.get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("delta"))
            .and_then(|d| d.get("content"))
            .and_then(|s| s.as_str())
            .map(str::to_string)
    }
}

#[derive(Debug, Clone)]
pub struct BuildContextOptions {
    pub query: String,
    pub user_id: Option<String>,
    pub conversation_id: Option<String>,
    pub system_prompt: Option<String>,
    pub top_k: usize,
    pub semantic_top_k: Option<usize>,
    /// Legacy ignored option (graph memory tier removed); kept for source compatibility.
    pub graph_top_k: Option<usize>,
    pub stm_last_k: usize,
    pub preference_limit: usize,
    pub include_preferences: bool,
    pub include_stm: bool,
    pub include_semantic: bool,
    /// Legacy ignored option (graph memory tier removed); never issues a `graph` search.
    pub include_graph: bool,
    /// Legacy ignored option (wm memory tier removed); never issues a `wm` read.
    pub include_wm: bool,
    pub include_sources: bool,
    pub fail_open: bool,
    pub max_chars: usize,
    pub max_search_queries: usize,
}

impl BuildContextOptions {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            user_id: None,
            conversation_id: None,
            system_prompt: None,
            top_k: 5,
            semantic_top_k: None,
            graph_top_k: None,
            stm_last_k: 2,
            preference_limit: 50,
            include_preferences: true,
            include_stm: true,
            include_semantic: true,
            include_graph: false,
            include_wm: false,
            include_sources: false,
            fail_open: true,
            max_chars: 6000,
            max_search_queries: 2,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct WriteParams {
    pub tier: String,
    pub scope: String,
    pub content: String,
    pub metadata: Option<Map<String, Value>>,
    pub target: Option<String>,
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
    pub conversation_id: Option<String>,
    /// Legacy optional metadata tag (wm tier removed; never routes to wm).
    pub task_id: Option<String>,
    pub user_id: Option<String>,
    pub key: Option<String>,
    pub value: Option<Value>,
    pub subject: Option<String>,
    pub relation: Option<String>,
    pub obj: Option<String>,
    /// Canonical per-tier JSON payload (object or plain string). Takes precedence over
    /// legacy fields when present.
    pub data: Option<Value>,
    /// Entry ids this write supersedes.
    pub supersedes: Option<Vec<String>>,
    /// Auto-supersede single-valued semantic relationships (`hosted_in`, `reports_to`, ...).
    pub auto_supersede: Option<bool>,
    /// Optional event/valid-time and expiry fields forwarded when set.
    pub occurred_at: Option<Value>,
    pub valid_from: Option<Value>,
    pub valid_until: Option<Value>,
    pub expires_at: Option<Value>,
}

impl WriteParams {
    pub fn new(
        tier: impl Into<String>,
        scope: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            tier: tier.into(),
            scope: scope.into(),
            content: content.into(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone)]
pub struct SearchParams {
    pub query: String,
    pub top_k: i64,
    pub tiers: Option<Vec<String>>,
    pub scopes: Option<Vec<String>>,
    pub memory_kinds: Option<Vec<String>>,
    pub path_prefixes: Option<Vec<String>>,
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
    /// System/record-time point-in-time filter (`recorded_at <= as_of`).
    pub as_of: Option<Value>,
    /// Event/valid-time point-in-time filter.
    pub valid_at: Option<Value>,
    /// Match `relationship.subject` or `relationship.object` (case-insensitive).
    pub entity: Option<String>,
    /// Match canonical `relationship.relation`.
    pub relation: Option<String>,
    /// Include superseded entries in results.
    pub include_superseded: Option<bool>,
    /// STM lane exclusion of the newest N turns.
    pub exclude_recent_turns: Option<i64>,
}

impl SearchParams {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            top_k: 5,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            tenant_id: None,
            workspace_id: None,
            as_of: None,
            valid_at: None,
            entity: None,
            relation: None,
            include_superseded: None,
            exclude_recent_turns: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReadParams {
    pub tier: String,
    pub conversation_id: Option<String>,
    /// Legacy optional metadata tag (wm tier removed; never routes to wm).
    pub task_id: Option<String>,
    pub user_id: Option<String>,
    pub key: Option<String>,
    pub query: Option<String>,
    pub limit: Option<i64>,
    pub top_k: Option<i64>,
    pub scopes: Option<Vec<String>>,
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
    /// STM lane: drop the newest N turns (`covers_to_turn <= max_turn - N`).
    pub exclude_recent_turns: Option<i64>,
    /// System/record-time point-in-time filter (`recorded_at <= as_of`).
    pub as_of: Option<Value>,
    /// Event/valid-time point-in-time filter.
    pub valid_at: Option<Value>,
    /// Include superseded entries in results.
    pub include_superseded: Option<bool>,
}

impl ReadParams {
    pub fn new(tier: impl Into<String>) -> Self {
        Self {
            tier: tier.into(),
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            tenant_id: None,
            workspace_id: None,
            exclude_recent_turns: None,
            as_of: None,
            valid_at: None,
            include_superseded: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct GetParams {
    pub path: String,
    pub start_line: Option<i64>,
    pub max_lines: Option<i64>,
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
}

impl GetParams {
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            start_line: None,
            max_lines: None,
            tenant_id: None,
            workspace_id: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DeleteParams {
    pub path: Option<String>,
    pub key: Option<String>,
    pub entry_id: Option<String>,
    pub tenant_id: Option<String>,
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RetrieveRequest {
    pub queries: Vec<Value>,
    pub timeout_ms: Option<u64>,
}

#[derive(Clone)]
pub struct MemoryClient {
    config: Arc<MemoryClientConfig>,
    http: reqwest::Client,
}

impl std::fmt::Debug for MemoryClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MemoryClient")
            .field("base_url", &self.config.base_url)
            .field("tenant_id", &self.config.tenant_id)
            .field("workspace_id", &self.config.workspace_id)
            .field("timeout", &self.config.timeout)
            .field("max_retries", &self.config.max_retries)
            .finish()
    }
}

pub struct MemoryClientBuilder {
    config: MemoryClientConfig,
    http_builder: Option<reqwest::ClientBuilder>,
}

impl Default for MemoryClientBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryClientBuilder {
    pub fn new() -> Self {
        Self {
            config: MemoryClientConfig::default(),
            http_builder: None,
        }
    }

    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.config.base_url = url.into();
        self
    }

    pub fn with_timeout(mut self, secs: u64) -> Self {
        self.config.timeout = Duration::from_secs(secs);
        self
    }

    pub fn with_timeout_duration(mut self, d: Duration) -> Self {
        self.config.timeout = d;
        self
    }

    pub fn with_retries(mut self, max_retries: usize) -> Self {
        self.config.max_retries = max_retries;
        self
    }

    pub fn with_api_key(mut self, key: impl Into<String>) -> Self {
        self.config.api_key = Some(key.into());
        self
    }

    pub fn with_service_key(self, key: impl Into<String>) -> Self {
        self.with_api_key(key)
    }

    pub fn with_access_token(mut self, token: impl Into<String>) -> Self {
        self.config.access_token = Some(token.into());
        self
    }

    pub fn with_jwt(self, token: impl Into<String>) -> Self {
        self.with_access_token(token)
    }

    pub fn with_tenant_id(mut self, tenant_id: impl Into<String>) -> Self {
        self.config.tenant_id = Some(tenant_id.into());
        self
    }

    pub fn with_workspace_id(mut self, workspace_id: impl Into<String>) -> Self {
        self.config.workspace_id = Some(workspace_id.into());
        self
    }

    pub fn with_scope(
        mut self,
        tenant_id: impl Into<String>,
        workspace_id: impl Into<String>,
    ) -> Self {
        self.config.tenant_id = Some(tenant_id.into());
        self.config.workspace_id = Some(workspace_id.into());
        self
    }

    pub fn with_actor(
        mut self,
        actor_user_id: impl Into<String>,
        actor_role: impl Into<String>,
    ) -> Self {
        self.config.actor_user_id = Some(actor_user_id.into());
        self.config.actor_role = Some(actor_role.into());
        self
    }

    pub fn build(self) -> Result<MemoryClient> {
        MemoryClient::from_config(self.config, self.http_builder)
    }
}

impl MemoryClient {
    pub fn new(base_url: impl Into<String>) -> Result<Self> {
        Self::builder().with_url(base_url).build()
    }

    pub fn builder() -> MemoryClientBuilder {
        MemoryClientBuilder::new()
    }

    pub fn with_config(config: MemoryClientConfig) -> Result<Self> {
        Self::from_config(config, None)
    }

    fn from_config(
        mut config: MemoryClientConfig,
        http_builder: Option<reqwest::ClientBuilder>,
    ) -> Result<Self> {
        config.base_url = config.base_url.trim_end_matches('/').to_string();
        let parsed = reqwest::Url::parse(&config.base_url)
            .map_err(|e| MemoryClientError::InvalidUrl(e.to_string()))?;
        if parsed.scheme() != "http" && parsed.scheme() != "https" {
            return Err(MemoryClientError::InvalidUrl(format!(
                "unsupported scheme: {}",
                parsed.scheme()
            )));
        }
        let builder =
            http_builder.unwrap_or_else(|| reqwest::Client::builder().timeout(config.timeout));
        let http = builder.build().map_err(|e| MemoryClientError::Connection {
            attempts: 1,
            message: e.to_string(),
        })?;
        Ok(Self {
            config: Arc::new(config),
            http,
        })
    }

    pub fn config(&self) -> &MemoryClientConfig {
        &self.config
    }

    pub fn base_url(&self) -> &str {
        &self.config.base_url
    }

    pub fn with_scope(
        &self,
        tenant_id: impl Into<String>,
        workspace_id: impl Into<String>,
    ) -> Self {
        let mut cfg = (*self.config).clone();
        cfg.tenant_id = Some(tenant_id.into());
        cfg.workspace_id = Some(workspace_id.into());
        Self {
            config: Arc::new(cfg),
            http: self.http.clone(),
        }
    }

    pub fn with_actor(
        &self,
        actor_user_id: impl Into<String>,
        actor_role: impl Into<String>,
    ) -> Self {
        let mut cfg = (*self.config).clone();
        cfg.actor_user_id = Some(actor_user_id.into());
        cfg.actor_role = Some(actor_role.into());
        Self {
            config: Arc::new(cfg),
            http: self.http.clone(),
        }
    }

    fn headers(
        &self,
        req: reqwest::RequestBuilder,
        workspace_override: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let mut req = req;
        if let Some(k) = &self.config.api_key {
            req = req.header("x-agent-memory-service-key", k.as_str());
        }
        if let Some(t) = &self.config.access_token {
            req = req.bearer_auth(t);
        }
        let ws = workspace_override.or(self.config.workspace_id.as_deref());
        if let Some(ws) = ws.filter(|s| !s.trim().is_empty()) {
            req = req.header("x-workspace-id", ws);
        }
        req
    }

    fn inject_scope(&self, mut obj: Map<String, Value>) -> Map<String, Value> {
        if let Some(t) = &self.config.tenant_id {
            if obj.get("tenant_id").map(|v| v.is_null()).unwrap_or(true) {
                obj.insert("tenant_id".into(), json!(t));
            }
        }

        if let Some(w) = &self.config.workspace_id {
            if obj.get("workspace_id").map(|v| v.is_null()).unwrap_or(true) {
                obj.insert("workspace_id".into(), json!(w));
            }
        }
        obj
    }

    fn inject_actor(&self, mut obj: Map<String, Value>) -> Map<String, Value> {
        if let Some(a) = &self.config.actor_user_id {
            if !obj.contains_key("actor_user_id") {
                obj.insert("actor_user_id".into(), json!(a));
            }
            if self.config.actor_role.is_none() && !obj.contains_key("actor_role") {
                obj.insert("actor_role".into(), json!("user"));
            }
        }
        if let Some(r) = &self.config.actor_role {
            if !obj.contains_key("actor_role") {
                obj.insert("actor_role".into(), json!(r));
            }
        }
        obj
    }

    async fn request_json(
        &self,
        method: reqwest::Method,
        endpoint: &str,
        payload: Option<Value>,
        workspace_header: Option<&str>,
    ) -> Result<Value> {
        let endpoint_clean = endpoint.trim_start_matches('/');
        let url = format!("{}/{}", self.config.base_url, endpoint_clean);
        let is_write = method == reqwest::Method::POST && endpoint_clean == "v1/memory/write";
        let max_attempts = if is_write {
            1
        } else {
            self.config.max_retries.max(1)
        };
        let retryable_status = |s: u16| matches!(s, 429 | 502 | 503 | 504 | 500);

        let mut last_err: Option<MemoryClientError> = None;
        for attempt in 0..max_attempts {
            let mut req = self.http.request(method.clone(), &url);
            req = self.headers(req, workspace_header);
            if let Some(p) = &payload {
                req = req.json(p);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status();
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<f64>().ok())
                        .filter(|v| *v > 0.0);
                    let text = resp.text().await.unwrap_or_default();
                    if status.is_success() {
                        return serde_json::from_str::<Value>(&text).map_err(|_| {
                            MemoryClientError::InvalidJson(text.chars().take(200).collect())
                        });
                    }
                    let body_val = serde_json::from_str::<Value>(&text).ok();
                    let message = body_val
                        .as_ref()
                        .and_then(|b| b.get("detail").or_else(|| b.get("message")))
                        .map(|d| {
                            d.as_str()
                                .map(str::to_string)
                                .unwrap_or_else(|| d.to_string())
                        })
                        .unwrap_or_else(|| text.chars().take(300).collect());
                    last_err = Some(MemoryClientError::Http {
                        status: status.as_u16(),
                        message,
                        body: body_val,
                    });
                    if retryable_status(status.as_u16()) && attempt + 1 < max_attempts {
                        let sleep_s = retry_after
                            .map(|r| r.min(30.0))
                            .unwrap_or_else(|| 2f64.powi(attempt as i32).min(15.0));
                        tokio::time::sleep(Duration::from_secs_f64(sleep_s)).await;
                        continue;
                    }
                    return Err(last_err.unwrap());
                }
                Err(e) if e.is_timeout() => {
                    last_err = Some(MemoryClientError::Timeout {
                        attempts: attempt + 1,
                        timeout: self.config.timeout,
                    });
                    if attempt + 1 < max_attempts {
                        tokio::time::sleep(Duration::from_secs_f64(
                            2f64.powi(attempt as i32).min(10.0),
                        ))
                        .await;
                        continue;
                    }
                }
                Err(e) => {
                    last_err = Some(MemoryClientError::Connection {
                        attempts: attempt + 1,
                        message: e.to_string(),
                    });
                    if attempt + 1 < max_attempts {
                        tokio::time::sleep(Duration::from_secs_f64(
                            2f64.powi(attempt as i32).min(10.0),
                        ))
                        .await;
                        continue;
                    }
                }
            }
        }
        Err(last_err.unwrap_or(MemoryClientError::Timeout {
            attempts: max_attempts,
            timeout: self.config.timeout,
        }))
    }

    fn check_envelope(result: Value, op: &str) -> Result<Value> {
        if let Some(obj) = result.as_object() {
            if let Some(status) = obj.get("status").and_then(|v| v.as_str()) {
                if status != "success" {
                    let msg = obj
                        .get("message")
                        .and_then(|m| m.as_str())
                        .unwrap_or("Unknown error");
                    return Err(MemoryClientError::Api(format!("{op} failed: {msg}")));
                }
            }
        }
        Ok(result)
    }

    async fn post_checked(
        &self,
        endpoint: &str,
        payload: Map<String, Value>,
        ws: Option<&str>,
    ) -> Result<Value> {
        let r = self
            .request_json(
                reqwest::Method::POST,
                endpoint,
                Some(Value::Object(payload)),
                ws,
            )
            .await?;
        Self::check_envelope(r, endpoint)
    }

    pub async fn stats(&self, params: Option<Map<String, Value>>) -> Result<Value> {
        let payload = self.inject_scope(params.unwrap_or_default());
        self.post_checked("v1/memory/stats", payload, None).await
    }

    pub async fn memory_write(&self, req: WriteParams) -> Result<Value> {
        let ws = req
            .workspace_id
            .clone()
            .or_else(|| self.config.workspace_id.clone());
        let mut m = Map::new();
        m.insert(
            "tenant_id".into(),
            json!(req
                .tenant_id
                .clone()
                .or_else(|| self.config.tenant_id.clone())),
        );
        m.insert("workspace_id".into(), json!(ws));
        m.insert("tier".into(), json!(req.tier));
        m.insert("scope".into(), json!(req.scope));
        m.insert("content".into(), json!(req.content));
        m.insert(
            "metadata".into(),
            Value::Object(req.metadata.unwrap_or_default()),
        );
        m.insert("target".into(), json!(req.target));
        m.insert("conversation_id".into(), json!(req.conversation_id));
        m.insert("task_id".into(), json!(req.task_id));
        if let Some(u) = req.user_id {
            m.insert("user_id".into(), json!(u));
        }
        if let Some(k) = req.key {
            m.insert("key".into(), json!(k));
        }
        if let Some(v) = req.value {
            m.insert("value".into(), v);
        }
        if let Some(s) = req.subject {
            m.insert("subject".into(), json!(s));
        }
        if let Some(r) = req.relation {
            m.insert("relation".into(), json!(r));
        }
        if let Some(o) = req.obj {
            m.insert("obj".into(), json!(o));
        }
        if let Some(d) = req.data {
            m.insert("data".into(), d);
        }
        if let Some(s) = req.supersedes {
            m.insert("supersedes".into(), json!(s));
        }
        if let Some(a) = req.auto_supersede {
            m.insert("auto_supersede".into(), json!(a));
        }
        if let Some(v) = req.occurred_at {
            m.insert("occurred_at".into(), v);
        }
        if let Some(v) = req.valid_from {
            m.insert("valid_from".into(), v);
        }
        if let Some(v) = req.valid_until {
            m.insert("valid_until".into(), v);
        }
        if let Some(v) = req.expires_at {
            m.insert("expires_at".into(), v);
        }
        let m = self.inject_actor(m);
        self.post_checked("v1/memory/write", m, ws.as_deref()).await
    }

    pub async fn write(&self, req: WriteParams) -> Result<Value> {
        self.memory_write(req).await
    }

    pub async fn memory_search(&self, req: SearchParams) -> Result<Value> {
        let ws = req
            .workspace_id
            .clone()
            .or_else(|| self.config.workspace_id.clone());
        let mut m = Map::new();
        m.insert(
            "tenant_id".into(),
            json!(req
                .tenant_id
                .clone()
                .or_else(|| self.config.tenant_id.clone())),
        );
        m.insert("workspace_id".into(), json!(ws));
        m.insert("query".into(), json!(req.query));
        m.insert("top_k".into(), json!(req.top_k));
        m.insert("tiers".into(), json!(req.tiers));
        m.insert("scopes".into(), json!(req.scopes));
        m.insert("memory_kinds".into(), json!(req.memory_kinds));
        m.insert("path_prefixes".into(), json!(req.path_prefixes));
        if let Some(v) = req.as_of {
            m.insert("as_of".into(), v);
        }
        if let Some(v) = req.valid_at {
            m.insert("valid_at".into(), v);
        }
        if let Some(v) = req.entity {
            m.insert("entity".into(), json!(v));
        }
        if let Some(v) = req.relation {
            m.insert("relation".into(), json!(v));
        }
        if let Some(v) = req.include_superseded {
            m.insert("include_superseded".into(), json!(v));
        }
        if let Some(v) = req.exclude_recent_turns {
            m.insert("exclude_recent_turns".into(), json!(v));
        }
        let m = self.inject_actor(m);
        self.post_checked("v1/memory/search", m, ws.as_deref())
            .await
    }

    pub async fn search(&self, req: SearchParams) -> Result<Value> {
        self.memory_search(req).await
    }

    pub async fn memory_read(&self, req: ReadParams) -> Result<Value> {
        let ws = req
            .workspace_id
            .clone()
            .or_else(|| self.config.workspace_id.clone());
        let mut m = Map::new();
        m.insert(
            "tenant_id".into(),
            json!(req
                .tenant_id
                .clone()
                .or_else(|| self.config.tenant_id.clone())),
        );
        m.insert("workspace_id".into(), json!(ws));
        m.insert("tier".into(), json!(req.tier));
        m.insert("conversation_id".into(), json!(req.conversation_id));
        m.insert("task_id".into(), json!(req.task_id));
        m.insert("user_id".into(), json!(req.user_id));
        m.insert("key".into(), json!(req.key));
        m.insert("query".into(), json!(req.query));
        m.insert("limit".into(), json!(req.limit));
        m.insert("top_k".into(), json!(req.top_k));
        m.insert("scopes".into(), json!(req.scopes));
        if let Some(v) = req.exclude_recent_turns {
            m.insert("exclude_recent_turns".into(), json!(v));
        }
        if let Some(v) = req.as_of {
            m.insert("as_of".into(), v);
        }
        if let Some(v) = req.valid_at {
            m.insert("valid_at".into(), v);
        }
        if let Some(v) = req.include_superseded {
            m.insert("include_superseded".into(), json!(v));
        }
        let m = self.inject_actor(m);
        self.post_checked("v1/memory/read", m, ws.as_deref()).await
    }

    pub async fn read(&self, req: ReadParams) -> Result<Value> {
        self.memory_read(req).await
    }

    pub async fn memory_get(&self, req: GetParams) -> Result<Value> {
        let ws = req
            .workspace_id
            .clone()
            .or_else(|| self.config.workspace_id.clone());
        let mut m = Map::new();
        m.insert(
            "tenant_id".into(),
            json!(req
                .tenant_id
                .clone()
                .or_else(|| self.config.tenant_id.clone())),
        );
        m.insert("workspace_id".into(), json!(ws));
        m.insert("path".into(), json!(req.path));
        m.insert("start_line".into(), json!(req.start_line));
        m.insert("max_lines".into(), json!(req.max_lines));
        let m = self.inject_actor(m);
        self.post_checked("v1/memory/get", m, ws.as_deref()).await
    }

    pub async fn get(&self, req: GetParams) -> Result<Value> {
        self.memory_get(req).await
    }

    pub async fn memory_delete(&self, req: DeleteParams) -> Result<Value> {
        let ws = req
            .workspace_id
            .clone()
            .or_else(|| self.config.workspace_id.clone());
        let mut m = Map::new();
        m.insert(
            "tenant_id".into(),
            json!(req
                .tenant_id
                .clone()
                .or_else(|| self.config.tenant_id.clone())),
        );
        m.insert("workspace_id".into(), json!(ws));
        if let Some(p) = req.path {
            m.insert("path".into(), json!(p));
        }
        if let Some(k) = req.key {
            m.insert("key".into(), json!(k));
        }
        if let Some(id) = req.entry_id {
            m.insert("entry_id".into(), json!(id));
        }
        let m = self.inject_actor(m);
        self.post_checked("v1/memory/delete", m, ws.as_deref())
            .await
    }

    pub async fn delete(&self, req: DeleteParams) -> Result<Value> {
        self.memory_delete(req).await
    }

    pub async fn memory_index_rebuild(
        &self,
        tenant_id: Option<&str>,
        workspace_id: Option<&str>,
    ) -> Result<Value> {
        let ws = workspace_id
            .or(self.config.workspace_id.as_deref())
            .map(str::to_string);
        let mut m = Map::new();
        m.insert(
            "tenant_id".into(),
            json!(tenant_id.or(self.config.tenant_id.as_deref())),
        );
        m.insert("workspace_id".into(), json!(ws));
        self.post_checked("v1/memory/index/rebuild", m, ws.as_deref())
            .await
    }

    pub async fn retrieve(&self, req: RetrieveRequest) -> Result<Value> {
        let mut m = Map::new();
        m.insert("tenant_id".into(), json!(self.config.tenant_id));
        m.insert("workspace_id".into(), json!(self.config.workspace_id));
        m.insert("queries".into(), Value::Array(req.queries));
        if let Some(t) = req.timeout_ms {
            m.insert("timeout_ms".into(), json!(t));
        }
        let m = self.inject_actor(m);
        self.post_checked("v1/memory/retrieve", m, None).await
    }

    pub async fn status(&self) -> Result<Value> {
        self.request_json(reqwest::Method::GET, "v1/memory/status", None, None)
            .await
    }

    pub async fn health_check(&self) -> bool {
        let req = self
            .http
            .get(format!("{}/health", self.config.base_url))
            .timeout(Duration::from_secs(5));
        match req.send().await {
            Ok(r) => r.status().is_success(),
            Err(_) => false,
        }
    }

    pub fn close(&self) {
        // reqwest::Client connections close when the last Arc reference drops.
    }

    pub async fn store_stm(
        &self,
        conversation_id: &str,
        round_id: i64,
        summary: &str,
        user_id: Option<&str>,
    ) -> Result<Value> {
        let owner = user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.config.actor_user_id.clone());
        let mut meta = json!({
            "conversation_id": conversation_id,
            "round_id": round_id,
            "stm_summary": {"final_answer": summary},
        })
        .as_object()
        .cloned()
        .unwrap_or_default();
        if let Some(o) = &owner {
            meta.insert("user_id".into(), json!(o));
        }
        let data = json!({
            "summary": summary,
            "content": summary,
            "round_id": round_id,
            "conversation_id": conversation_id,
        });
        self.memory_write(WriteParams {
            tier: "stm".into(),
            scope: "user".into(),
            content: summary.to_string(),
            metadata: Some(meta),
            target: Some("stm".into()),
            conversation_id: Some(conversation_id.to_string()),
            user_id: owner,
            data: Some(data),
            ..Default::default()
        })
        .await
    }

    pub async fn retrieve_stm(
        &self,
        conversation_id: &str,
        last_k: i64,
        user_id: Option<&str>,
    ) -> Result<Value> {
        let owner = user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| self.config.actor_user_id.clone());
        self.memory_read(ReadParams {
            tier: "stm".into(),
            conversation_id: Some(conversation_id.to_string()),
            user_id: owner,
            limit: Some(last_k),
            ..ReadParams::new("stm")
        })
        .await
    }

    /// Write a user preference (tier `preferences`) keeping the native JSON value
    /// (numbers stay numbers, strings stay strings, booleans stay booleans).
    pub async fn store_preference(&self, user_id: &str, key: &str, value: Value) -> Result<Value> {
        self.store_ltm_preference(user_id, key, value).await
    }

    /// Read a single user preference by key (tier `preferences`, native value).
    pub async fn read_preference(&self, user_id: &str, key: &str) -> Result<Value> {
        self.retrieve_ltm_preference(user_id, key).await
    }

    /// Read short-term memory entries for a conversation, optionally skipping the
    /// newest `exclude_recent_turns` turns.
    pub async fn read_stm(
        &self,
        user_id: &str,
        conversation_id: &str,
        limit: Option<i64>,
        exclude_recent_turns: Option<i64>,
    ) -> Result<Value> {
        let owner = user_id.trim();
        self.memory_read(ReadParams {
            tier: "stm".into(),
            conversation_id: Some(conversation_id.to_string()),
            user_id: (!owner.is_empty()).then(|| owner.to_string()),
            limit,
            exclude_recent_turns,
            ..ReadParams::new("stm")
        })
        .await
    }

    /// Write a `semantic` memory. `data_extra` merges into the canonical `data` payload
    /// (for example `occurred_at`, `valid_from`, `valid_until`, `expires_at`, `category`,
    /// `tags`, `importance`, `relationship`).
    pub async fn write_semantic(
        &self,
        text: &str,
        data_extra: Option<Map<String, Value>>,
    ) -> Result<Value> {
        let mut data = data_extra.unwrap_or_default();
        data.entry("text".to_string())
            .or_insert_with(|| json!(text.to_string()));
        self.memory_write(WriteParams {
            tier: "semantic".into(),
            scope: "project".into(),
            content: text.to_string(),
            target: Some("daily".into()),
            data: Some(Value::Object(data)),
            ..Default::default()
        })
        .await
    }

    pub async fn store_ltm_preference(
        &self,
        user_id: &str,
        key: &str,
        value: Value,
    ) -> Result<Value> {
        let content = value
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| value.to_string());
        let mut data = Map::new();
        data.insert("key".into(), json!(key));
        data.insert("value".into(), value.clone());
        self.memory_write(WriteParams {
            tier: "preferences".into(),
            scope: "user".into(),
            content,
            metadata: Some(
                json!({"user_id": user_id, "key": key, "value": value})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            target: Some("preferences".into()),
            key: Some(key.to_string()),
            value: Some(value),
            user_id: Some(user_id.to_string()),
            data: Some(Value::Object(data)),
            ..Default::default()
        })
        .await
    }

    pub async fn retrieve_ltm_preference(&self, user_id: &str, key: &str) -> Result<Value> {
        self.memory_read(ReadParams {
            tier: "preferences".into(),
            user_id: Some(user_id.to_string()),
            key: Some(key.to_string()),
            ..ReadParams::new("preferences")
        })
        .await
    }

    pub async fn list_ltm_preferences(&self, user_id: &str, limit: i64) -> Result<Value> {
        self.memory_read(ReadParams {
            tier: "preferences".into(),
            user_id: Some(user_id.to_string()),
            limit: Some(limit),
            ..ReadParams::new("preferences")
        })
        .await
    }
}

impl MemoryClient {
    /// Use the server's current versions, selection rules and budget in one memory-only call.
    pub async fn build_context(&self, opts: BuildContextOptions) -> Result<Vec<Value>> {
        match self.build_context_server(&opts).await {
            Ok(mut response) => {
                let data = response
                    .get_mut("data")
                    .ok_or_else(|| MemoryClientError::Api("Missing context data".into()))?;
                let messages = data
                    .get_mut("messages")
                    .and_then(Value::as_array_mut)
                    .ok_or_else(|| MemoryClientError::Api("Missing context messages".into()))?;
                Ok(std::mem::take(messages))
            }
            Err(err)
                if opts.fail_open && matches!(err.status_code(), Some(408 | 429 | 500..=599)) =>
            {
                // Never retry through the archive read/search paths after a failed selection.
                let prompt = opts.system_prompt.as_deref().unwrap_or_default().trim();
                let text = [prompt, SDK_MEMORY_CONTEXT_RULES]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n\n");
                Ok(vec![json!({"role":"system","content":text})])
            }
            Err(err) => Err(err),
        }
    }

    /// Compatibility with servers predating the context endpoint. Raw reads can include history.
    pub async fn build_context_locally(&self, opts: BuildContextOptions) -> Result<Vec<Value>> {
        let mut sections: Vec<String> = Vec::new();
        if let Some(sp) = &opts.system_prompt {
            if !sp.trim().is_empty() {
                sections.push(sp.trim().to_string());
            }
        }
        sections.push(SDK_MEMORY_CONTEXT_RULES.trim().to_string());

        if opts.include_preferences {
            if let Some(uid) = &opts.user_id {
                if opts.preference_limit > 0 {
                    let r = self
                        .memory_read(ReadParams {
                            tier: "preferences".into(),
                            user_id: Some(uid.clone()),
                            limit: Some(opts.preference_limit as i64),
                            ..ReadParams::new("preferences")
                        })
                        .await;
                    match r {
                        Ok(val) => {
                            if let Some(p) = format_preferences_context(&val) {
                                sections.push(p);
                            }
                        }
                        Err(e) if opts.fail_open => {
                            let _ = e;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }

        if opts.include_stm {
            if let Some(cid) = &opts.conversation_id {
                if opts.stm_last_k > 0 {
                    let r = self
                        .memory_read(ReadParams {
                            tier: "stm".into(),
                            conversation_id: Some(cid.clone()),
                            limit: Some(opts.stm_last_k as i64),
                            ..ReadParams::new("stm")
                        })
                        .await;
                    match r {
                        Ok(val) => {
                            if let Some(p) = format_stm_context(&val) {
                                sections.push(p);
                            }
                        }
                        Err(e) if opts.fail_open => {
                            let _ = e;
                        }
                        Err(e) => return Err(e),
                    }
                }
            }
        }

        let q = opts.query.trim();
        let sem_k = opts.semantic_top_k.unwrap_or(opts.top_k);
        if !q.is_empty() && opts.include_semantic && sem_k > 0 {
            let r = self
                .search_with_fallback(q, sem_k as i64, "semantic", opts.max_search_queries)
                .await;
            match r {
                Ok(val) => {
                    if let Some(p) =
                        format_hits_context("Relevant Semantic Facts", &val, opts.include_sources)
                    {
                        sections.push(p);
                    }
                }
                Err(e) if opts.fail_open => {
                    let _ = e;
                }
                Err(e) => return Err(e),
            }
        }

        // Legacy note: `include_graph`, `graph_top_k` and `include_wm` are accepted for
        // source compatibility but ignored — the graph/wm memory tiers were removed.
        // Context never issues a `graph` or `wm` tier search/read.
        let mut content = sections
            .into_iter()
            .filter(|s| !s.trim().is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if opts.max_chars > 0 && content.chars().count() > opts.max_chars {
            content = content
                .chars()
                .take(opts.max_chars)
                .collect::<String>()
                .trim_end()
                .to_string()
                + "\n...";
        }
        Ok(vec![json!({"role": "system", "content": content})])
    }

    /// Direct server `/v1/memory/build_context` endpoint helper.
    pub async fn build_context_server(&self, opts: &BuildContextOptions) -> Result<Value> {
        self.evidence(opts, "memory", false).await
    }

    /// Request scoped evidence. Source is auto, memory, documents, or both.
    pub async fn evidence(
        &self,
        opts: &BuildContextOptions,
        source: &str,
        require_documents: bool,
    ) -> Result<Value> {
        let mut m = Map::new();
        m.insert("source".into(), json!(source));
        m.insert("require_documents".into(), json!(require_documents));
        m.insert("semantic_top_k".into(), json!(opts.semantic_top_k));
        m.insert("preference_limit".into(), json!(opts.preference_limit));
        m.insert("stm_last_k".into(), json!(opts.stm_last_k));
        m.insert("max_chars".into(), json!(opts.max_chars));
        m.insert("include_sources".into(), json!(opts.include_sources));
        m.insert("fail_open".into(), json!(opts.fail_open));
        m.insert("tenant_id".into(), json!(self.config.tenant_id));
        m.insert("workspace_id".into(), json!(self.config.workspace_id));
        m.insert("query".into(), json!(opts.query));
        m.insert("user_id".into(), json!(opts.user_id));
        m.insert("conversation_id".into(), json!(opts.conversation_id));
        m.insert("system_prompt".into(), json!(opts.system_prompt));
        m.insert("top_k".into(), json!(opts.top_k));
        m.insert(
            "include_preferences".into(),
            json!(opts.include_preferences),
        );
        m.insert("include_stm".into(), json!(opts.include_stm));
        m.insert("include_semantic".into(), json!(opts.include_semantic));
        // Legacy `include_graph`/`graph_top_k`/`include_wm` are accepted and ignored by
        // the server (graph/wm tiers removed); never forward them as tier requests.
        m.insert("include_graph".into(), json!(false));
        m.insert("include_wm".into(), json!(false));
        self.post_checked("v1/memory/build_context", self.inject_actor(m), None)
            .await
    }

    /// Report only the selected memory entries actually sent by the caller.
    pub async fn receipt(&self, trace_id: &str, sent_entry_ids: &[String]) -> Result<Value> {
        let mut m = self.inject_scope(Map::new());
        m.insert("trace_id".into(), json!(trace_id));
        m.insert("sent_entry_ids".into(), json!(sent_entry_ids));
        self.post_checked("v1/memory/receipt", self.inject_actor(m), None)
            .await
    }

    async fn search_with_fallback(
        &self,
        query: &str,
        top_k: i64,
        tier: &str,
        max_queries: usize,
    ) -> Result<Value> {
        let queries = context_search_queries(query);
        let limit = max_queries.max(1).min(queries.len());
        let mut last = Value::Null;
        for cand in queries.iter().take(limit) {
            last = self
                .memory_search(SearchParams {
                    query: cand.clone(),
                    top_k,
                    tiers: Some(vec![tier.to_string()]),
                    ..SearchParams::new(cand)
                })
                .await?;
            if extract_hits(&last).map(|h| !h.is_empty()).unwrap_or(false) {
                return Ok(last);
            }
        }
        Ok(last)
    }

    /// Stream chat from `POST /v1/chat/stream`, yielding parsed SSE frames.
    pub fn chat_stream(
        &self,
        messages: Vec<ChatMessage>,
        conversation_id: Option<String>,
        agent: Option<String>,
    ) -> impl futures::Stream<Item = Result<SseEvent>> + Send + 'static {
        self.chat_stream_inner(messages, conversation_id, agent)
    }

    fn chat_stream_inner(
        &self,
        messages: Vec<ChatMessage>,
        conversation_id: Option<String>,
        agent: Option<String>,
    ) -> impl futures::Stream<Item = Result<SseEvent>> + Send + 'static {
        let mut payload = json!({"messages": messages});
        if let Some(c) = conversation_id {
            payload["conversation_id"] = json!(c);
        }
        if let Some(a) = agent {
            payload["agent"] = json!(a);
        }
        let req = self.headers(
            self.http
                .post(format!("{}/v1/chat/stream", self.config.base_url))
                .json(&payload),
            None,
        );
        let state = ChatStreamState::Start(req);
        futures::stream::unfold(state, |mut st| async move {
            loop {
                match &mut st {
                    ChatStreamState::Start(_) => {
                        let ChatStreamState::Start(r) = st else {
                            unreachable!()
                        };
                        match r.send().await {
                            Ok(resp) if resp.status().is_success() => {
                                st = ChatStreamState::Body(
                                    Box::pin(resp.bytes_stream()),
                                    String::new(),
                                    false,
                                );
                                continue;
                            }
                            Ok(resp) => {
                                let status = resp.status().as_u16();
                                let body = resp.text().await.unwrap_or_default();
                                return Some((
                                    Err(MemoryClientError::Http {
                                        status,
                                        message: body,
                                        body: None,
                                    }),
                                    ChatStreamState::Done,
                                ));
                            }
                            Err(e) => {
                                return Some((
                                    Err(MemoryClientError::Connection {
                                        attempts: 1,
                                        message: e.to_string(),
                                    }),
                                    ChatStreamState::Done,
                                ));
                            }
                        }
                    }
                    ChatStreamState::Body(bs, buf, done) => {
                        if *done {
                            return None;
                        }
                        if let Some(pos) = find_sse_boundary(buf) {
                            let raw = buf[..pos].to_string();
                            let consumed = pos + boundary_len(buf, pos);
                            buf.drain(..consumed);
                            let raw_trim = raw.trim();
                            if raw_trim.is_empty() || raw_trim.starts_with(':') {
                                continue;
                            }
                            if let Some(ev_res) = parse_sse_frame(&raw) {
                                if let Ok(ev) = &ev_res {
                                    if ev.data.trim() == "[DONE]" {
                                        *done = true;
                                    }
                                }
                                return Some((ev_res, st));
                            }
                            continue;
                        }
                        match bs.next().await {
                            Some(Ok(chunk)) => {
                                buf.push_str(&String::from_utf8_lossy(&chunk));
                            }
                            Some(Err(e)) => {
                                return Some((
                                    Err(MemoryClientError::Connection {
                                        attempts: 1,
                                        message: e.to_string(),
                                    }),
                                    st,
                                ));
                            }
                            None => {
                                return None;
                            }
                        }
                    }
                    ChatStreamState::Done => return None,
                }
            }
        })
    }
}

enum ChatStreamState {
    Start(reqwest::RequestBuilder),
    Body(
        futures::stream::BoxStream<'static, std::result::Result<bytes::Bytes, reqwest::Error>>,
        String,
        bool,
    ),
    Done,
}

fn find_sse_boundary(s: &str) -> Option<usize> {
    if let Some(p) = s.find("\n\n") {
        let p2 = s.find("\r\n\r\n");
        return match p2 {
            Some(p2) if p2 < p => Some(p2),
            _ => Some(p),
        };
    }
    s.find("\r\n\r\n")
}

fn boundary_len(s: &str, pos: usize) -> usize {
    if s.as_bytes().get(pos..pos + 4) == Some(b"\r\n\r\n") {
        4
    } else {
        2
    }
}

fn parse_sse_frame(raw: &str) -> Option<Result<SseEvent>> {
    let mut ev = SseEvent {
        event: None,
        id: None,
        data: String::new(),
    };
    let mut has_data = false;
    for line in raw.lines() {
        let line = line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, val) = match line.split_once(':') {
            Some((k, v)) => (k, v.trim_start()),
            None => (line, ""),
        };
        match field {
            "event" => ev.event = Some(val.to_string()),
            "id" => ev.id = Some(val.to_string()),
            "data" => {
                if has_data {
                    ev.data.push('\n');
                }
                ev.data.push_str(val);
                has_data = true;
            }
            _ => {}
        }
    }
    if has_data {
        Some(Ok(ev))
    } else {
        None
    }
}

fn clean_context_text(v: &Value) -> String {
    let s = v.as_str().unwrap_or("");
    let re_meta = once_regex(r"<!--\s*am:entry\b.*?-->");
    let mut text = re_meta.replace_all(s, "").into_owned();
    if let Some(idx) = text.rfind("-->") {
        text = text[idx + 3..].to_string();
    }
    if !text.contains("-[") {
        text = text.replace(['[', ']'], "");
    }
    let ws_re = once_regex(r"\s+");
    let text = ws_re.replace_all(&text, " ").trim().to_string();
    let leak = once_regex(
        r#""(?:created_at|entry_id|memory_kind|source|tenant_id|workspace_id|score)"\s*:"#,
    );
    if leak.is_match(&text) {
        return String::new();
    }
    text.trim_matches(|c: char| c == ' ' || c == '…')
        .to_string()
}

fn once_regex(pat: &str) -> regex::Regex {
    regex::Regex::new(pat).expect("valid static regex")
}

fn extract_data(v: &Value) -> Value {
    v.get("data").cloned().unwrap_or_else(|| v.clone())
}

fn extract_hits(v: &Value) -> Option<Vec<Value>> {
    let data = extract_data(v);
    data.get("hits")
        .and_then(|h| h.as_array())
        .cloned()
        .or_else(|| data.as_array().cloned())
}

fn render_pref_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn format_preferences_context(r: &Value) -> Option<String> {
    let data = extract_data(r);
    let mut lines = vec!["## User Preferences".to_string()];
    if let Some(obj) = data.as_object() {
        let mut pairs: Vec<(&String, &Value)> = obj.iter().collect();
        pairs.sort_by(|a, b| a.0.cmp(b.0));
        for (k, v) in pairs.into_iter().take(50) {
            lines.push(format!("- {k}: {}", render_pref_value(v)));
        }
    } else if let Some(arr) = data.as_array() {
        let mut pairs: Vec<(String, String)> = Vec::new();
        for item in arr.iter() {
            let Some(m) = item.as_object() else { continue };
            let key = m
                .get("key")
                .or_else(|| m.get("name"))
                .and_then(|v| v.as_str());
            if let Some(key) = key {
                if let Some(val) = m.get("value").or_else(|| m.get("content")) {
                    pairs.push((key.to_string(), render_pref_value(val)));
                }
            }
        }
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        for (key, val) in pairs.into_iter().take(50) {
            lines.push(format!("- {key}: {val}"));
        }
    }
    if lines.len() > 1 {
        Some(lines.join("\n"))
    } else {
        None
    }
}

/// Render STM items: canonical `summary` first, then `final_answer`,
/// `conversation_summary`, `content`, `snippet`. Identical summary texts are
/// rendered only once and a summary is never printed twice.
fn format_stm_context(r: &Value) -> Option<String> {
    let data = extract_data(r);
    let arr = data.as_array()?;
    if arr.is_empty() {
        return None;
    }
    let mut lines = vec!["## Recent Conversation Memory".to_string()];
    let mut seen: HashSet<String> = HashSet::new();
    for item in arr.iter() {
        if lines.len() > 10 {
            break;
        }
        let raw = if let Some(m) = item.as_object() {
            [
                "summary",
                "final_answer",
                "conversation_summary",
                "content",
                "snippet",
            ]
            .iter()
            .find_map(|k| m.get(*k).filter(|v| !v.is_null()))
            .cloned()
            .unwrap_or(Value::Null)
        } else {
            item.clone()
        };
        let text = clean_context_text(&raw);
        if text.is_empty() || !seen.insert(text.clone()) {
            continue;
        }
        lines.push(format!("- {text}"));
    }
    if lines.len() > 1 {
        Some(lines.join("\n"))
    } else {
        None
    }
}

fn relationship_from_hit<'a>(m: &'a serde_json::Map<String, Value>) -> (&'a str, &'a str, &'a str) {
    let data = m.get("data").and_then(|x| x.as_object());
    let meta = m.get("metadata").and_then(|x| x.as_object());
    let rel = data
        .and_then(|d| d.get("relationship"))
        .or_else(|| meta.and_then(|x| x.get("relationship")))
        .and_then(|x| x.as_object());
    if let Some(r) = rel {
        let s = r.get("subject").and_then(|v| v.as_str()).unwrap_or("");
        let rels = r.get("relation").and_then(|v| v.as_str()).unwrap_or("");
        let o = r.get("object").and_then(|v| v.as_str()).unwrap_or("");
        if !s.is_empty() || !rels.is_empty() || !o.is_empty() {
            return (s, rels, o);
        }
    }
    let get = |k: &str| -> &'a str {
        meta.and_then(|x| x.get(k))
            .and_then(|v| v.as_str())
            .unwrap_or("")
    };
    (get("subject"), get("relation"), get("obj"))
}

fn format_hits_context(title: &str, r: &Value, include_sources: bool) -> Option<String> {
    let hits = extract_hits(r)?;
    if hits.is_empty() {
        return None;
    }
    let mut lines = vec![format!("## {title}")];
    for hit in hits.iter().take(20) {
        let text = if let Some(m) = hit.as_object() {
            let (subject, relation, obj) = relationship_from_hit(m);
            if !subject.is_empty() && !relation.is_empty() && !obj.is_empty() {
                format!("{subject} -[{relation}]-> {obj}")
            } else {
                let data = m.get("data").and_then(|x| x.as_object());
                let clean_snippet = m.get("snippet").map(clean_context_text);
                if let Some(s) = clean_snippet.filter(|s| !s.is_empty()) {
                    s
                } else {
                    let fallback = data
                        .and_then(|d| d.get("text").or_else(|| d.get("summary")))
                        .or_else(|| m.get("content"))
                        .or_else(|| m.get("text"))
                        .cloned()
                        .unwrap_or(Value::Null);
                    clean_context_text(&fallback)
                }
            }
        } else {
            clean_context_text(hit)
        };
        if text.is_empty() {
            continue;
        }
        if include_sources {
            if let Some(m) = hit.as_object() {
                let path = m.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let line = m
                    .get("line")
                    .or_else(|| m.get("line_start"))
                    .and_then(|v| v.as_i64());
                if !path.is_empty() {
                    if let Some(ln) = line {
                        lines.push(format!("- {text} ({path}:{ln})"));
                        continue;
                    }
                    lines.push(format!("- {text} ({path})"));
                    continue;
                }
            }
        }
        lines.push(format!("- {text}"));
    }
    if lines.len() > 1 {
        Some(lines.join("\n"))
    } else {
        None
    }
}

fn push_unique(queries: &mut Vec<String>, seen: &mut HashSet<String>, candidate: &str) {
    let t = candidate.trim().to_string();
    if !t.is_empty() && seen.insert(t.clone()) {
        queries.push(t);
    }
}

fn context_search_queries(query: &str) -> Vec<String> {
    let original = query.trim();
    let mut queries: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    push_unique(&mut queries, &mut seen, original);
    let generic = [
        "answer", "memory", "metadata", "path", "score", "source", "what", "when", "where",
        "which", "不要", "那个", "这个", "什么",
    ];
    let re = once_regex("[A-Za-z][A-Za-z0-9_.-]{2,}");
    let mut raw_tokens: Vec<String> = Vec::new();
    for m in re.find_iter(original) {
        let tok = m.as_str().to_string();
        if !generic.contains(&tok.to_lowercase().as_str()) && !raw_tokens.contains(&tok) {
            raw_tokens.push(tok);
        }
    }
    let mut indexed: Vec<(usize, String)> = raw_tokens.iter().cloned().enumerate().collect();
    indexed.sort_by_key(|(i, t)| {
        (
            if t.contains('_') || t.contains('.') {
                0
            } else {
                1
            },
            *i,
        )
    });
    for (_, tok) in &indexed {
        push_unique(&mut queries, &mut seen, tok);
        if queries.len() >= 6 {
            return queries;
        }
    }
    for pair in raw_tokens.windows(2) {
        push_unique(&mut queries, &mut seen, &format!("{} {}", pair[0], pair[1]));
        if queries.len() >= 8 {
            break;
        }
    }
    queries
}

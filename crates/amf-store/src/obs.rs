use async_trait::async_trait;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::sync::Arc;
use tokio::sync::Mutex;

use crate::error::{StoreError, StoreResult};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuditEvent {
    pub ts_s: f64,
    pub tenant_id: String,
    pub workspace_id: String,
    pub actor: String,
    pub action: String,
    pub resource: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<Map<String, Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MetricPoint {
    pub ts_s: f64,
    pub tenant_id: String,
    pub workspace_id: String,
    pub name: String,
    pub value: f64,
    #[serde(default)]
    pub tags: Map<String, Value>,
}

#[derive(Debug, Clone, Default)]
pub struct AuditQuery {
    pub tenant_id: String,
    pub workspace_id: Option<String>,
    pub limit: usize,
    pub action: Option<String>,
    pub actor: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct MetricQuery {
    pub tenant_id: String,
    pub workspace_id: Option<String>,
    pub limit: usize,
    pub name: Option<String>,
}

#[async_trait]
pub trait ObsStore: Send + Sync {
    async fn record_audit(&self, event: AuditEvent) -> StoreResult<()>;
    async fn record_metric(&self, point: MetricPoint) -> StoreResult<()>;
    /// Returns matching events, newest first.
    async fn query_audit(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>>;
    async fn query_audit_all(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        let mut q = query.clone();
        q.limit = 1_000_000;
        self.query_audit(&q).await
    }
    async fn query_metrics(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>>;

    /// Like `query_metrics` but scans the full retained metric buffer (for exports).
    async fn query_metrics_all(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        let mut q = query.clone();
        q.limit = 1_000_000;
        self.query_metrics(&q).await
    }
}

pub fn redact_value(value: &Value, max_len: usize) -> Value {
    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => Value::String(redact_string(s, max_len)),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| redact_value(v, max_len)).collect())
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if is_secret_key(k) {
                    out.insert(k.clone(), Value::String("[REDACTED]".into()));
                } else {
                    out.insert(k.clone(), redact_value(v, max_len));
                }
            }
            Value::Object(out)
        }
    }
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    // Python `_SECRET_KEY_RE = re.compile(r"(?i)(api[_-]?key|token|secret|password)")`.
    lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
}

fn redact_string(input: &str, max_len: usize) -> String {
    static BEARER_RE: once_cell::sync::Lazy<regex::Regex> = once_cell::sync::Lazy::new(|| {
        regex::Regex::new(r"(?i)\bBearer\s+([A-Za-z0-9._\-]+)").unwrap()
    });
    static OPENAI_KEY_RE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| regex::Regex::new(r"\bsk-[A-Za-z0-9_-]{8,}\b").unwrap());
    static PASSWORD_VALUE_RE: once_cell::sync::Lazy<regex::Regex> =
        once_cell::sync::Lazy::new(|| {
            regex::Regex::new(
                r"(?i)\b(password|passwd|pwd|api[_-]?key|token|secret)\s*[:=]\s*([^\s,;]+)",
            )
            .unwrap()
        });
    let s = BEARER_RE
        .replace_all(input, "Bearer [REDACTED]")
        .to_string();
    let s = OPENAI_KEY_RE.replace_all(&s, "[REDACTED]").to_string();
    let s = PASSWORD_VALUE_RE
        .replace_all(&s, |caps: &regex::Captures<'_>| {
            format!("{}=[REDACTED]", &caps[1])
        })
        .to_string();
    if s.chars().count() > max_len {
        let truncated: String = s.chars().take(max_len).collect();
        format!("{truncated}…")
    } else {
        s
    }
}
struct MemoryObsInner {
    audit: std::collections::VecDeque<AuditEvent>,
    metrics: std::collections::VecDeque<MetricPoint>,
    max_events: usize,
    max_metrics: usize,
}

#[derive(Clone)]
pub struct InMemoryObsStore {
    inner: Arc<Mutex<MemoryObsInner>>,
}

impl Default for InMemoryObsStore {
    fn default() -> Self {
        Self::new(5000, 5000)
    }
}

impl InMemoryObsStore {
    pub fn new(max_events: usize, max_metrics: usize) -> Self {
        Self {
            inner: Arc::new(Mutex::new(MemoryObsInner {
                audit: std::collections::VecDeque::new(),
                metrics: std::collections::VecDeque::new(),
                max_events: max_events.max(1),
                max_metrics: max_metrics.max(1),
            })),
        }
    }
}

fn filter_audit(events: impl Iterator<Item = AuditEvent>, q: &AuditQuery) -> Vec<AuditEvent> {
    let mut items: Vec<AuditEvent> = events
        .filter(|e| q.tenant_id.is_empty() || e.tenant_id == q.tenant_id)
        .filter(|e| {
            q.workspace_id
                .as_deref()
                .filter(|ws| !ws.is_empty())
                .map(|ws| e.workspace_id == ws)
                .unwrap_or(true)
        })
        .filter(|e| {
            q.action
                .as_deref()
                .filter(|a| !a.is_empty())
                .map(|a| e.action == a)
                .unwrap_or(true)
        })
        .filter(|e| {
            q.actor
                .as_deref()
                .filter(|a| !a.is_empty())
                .map(|a| e.actor == a)
                .unwrap_or(true)
        })
        .collect();
    let limit = q.limit.max(1);
    if items.len() > limit {
        items = items[items.len() - limit..].to_vec();
    }
    items.reverse();
    items
}

fn filter_metrics(points: impl Iterator<Item = MetricPoint>, q: &MetricQuery) -> Vec<MetricPoint> {
    let mut items: Vec<MetricPoint> = points
        .filter(|m| q.tenant_id.is_empty() || m.tenant_id == q.tenant_id)
        .filter(|m| {
            q.workspace_id
                .as_deref()
                .filter(|ws| !ws.is_empty())
                .map(|ws| m.workspace_id == ws)
                .unwrap_or(true)
        })
        .filter(|m| {
            q.name
                .as_deref()
                .filter(|n| !n.is_empty())
                .map(|n| m.name == n)
                .unwrap_or(true)
        })
        .collect();
    let limit = q.limit.max(1);
    if items.len() > limit {
        items = items[items.len() - limit..].to_vec();
    }
    items.reverse();
    items
}

#[async_trait]
impl ObsStore for InMemoryObsStore {
    async fn record_audit(&self, event: AuditEvent) -> StoreResult<()> {
        let mut guard = self.inner.lock().await;
        let max = guard.max_events;
        guard.audit.push_back(event);
        while guard.audit.len() > max {
            guard.audit.pop_front();
        }
        Ok(())
    }

    async fn record_metric(&self, point: MetricPoint) -> StoreResult<()> {
        let mut guard = self.inner.lock().await;
        let max = guard.max_metrics;
        guard.metrics.push_back(point);
        while guard.metrics.len() > max {
            guard.metrics.pop_front();
        }
        Ok(())
    }

    async fn query_audit(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        let guard = self.inner.lock().await;
        Ok(filter_audit(guard.audit.iter().cloned(), query))
    }

    async fn query_metrics(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        let guard = self.inner.lock().await;
        Ok(filter_metrics(guard.metrics.iter().cloned(), query))
    }
}

pub struct RedisObsStore {
    client: redis::Client,
    audit_key: String,
    metric_key: String,
    max_events: i64,
    max_metrics: i64,
    fallback: InMemoryObsStore,
}

impl RedisObsStore {
    pub fn new(
        redis_url: &str,
        audit_key: impl Into<String>,
        metric_key: impl Into<String>,
        max_events: i64,
        max_metrics: i64,
    ) -> StoreResult<Self> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| StoreError::Backend(format!("redis url: {e}")))?;
        Ok(Self {
            client,
            audit_key: audit_key.into(),
            metric_key: metric_key.into(),
            max_events: max_events.max(1),
            max_metrics: max_metrics.max(1),
            fallback: InMemoryObsStore::new(
                max_events.max(1) as usize,
                max_metrics.max(1) as usize,
            ),
        })
    }

    pub fn from_env() -> StoreResult<Self> {
        if let Ok(url) = std::env::var("REDIS_URL") {
            if !url.trim().is_empty() {
                let max_events = std::env::var("AGENT_OBSERVABILITY_MAX_EVENTS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(50_000);
                let max_metrics = std::env::var("AGENT_OBSERVABILITY_MAX_METRICS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(50_000);
                return Self::new(
                    &url,
                    std::env::var("AGENT_OBSERVABILITY_AUDIT_KEY")
                        .unwrap_or_else(|_| "agent_gateway:audit".into()),
                    std::env::var("AGENT_OBSERVABILITY_METRIC_KEY")
                        .unwrap_or_else(|_| "agent_gateway:metrics".into()),
                    max_events,
                    max_metrics,
                );
            }
        }
        let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "localhost".into());
        let port = std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".into());
        let db = std::env::var("REDIS_DB").unwrap_or_else(|_| "0".into());
        let max_events = std::env::var("AGENT_OBSERVABILITY_MAX_EVENTS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50_000);
        let max_metrics = std::env::var("AGENT_OBSERVABILITY_MAX_METRICS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50_000);
        Self::new(
            &format!("redis://{host}:{port}/{db}"),
            std::env::var("AGENT_OBSERVABILITY_AUDIT_KEY")
                .unwrap_or_else(|_| "agent_gateway:audit".into()),
            std::env::var("AGENT_OBSERVABILITY_METRIC_KEY")
                .unwrap_or_else(|_| "agent_gateway:metrics".into()),
            max_events,
            max_metrics,
        )
    }

    async fn conn(&self) -> StoreResult<redis::aio::ConnectionManager> {
        let cfg = redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(std::time::Duration::from_millis(500))
            .set_response_timeout(std::time::Duration::from_millis(1500))
            .set_number_of_retries(1);
        redis::aio::ConnectionManager::new_with_config(self.client.clone(), cfg)
            .await
            .map_err(StoreError::from)
    }

    async fn push(&self, key: &str, payload: Value, max_items: i64) -> StoreResult<()> {
        let mut conn = self.conn().await?;
        let body = serde_json::to_string(&payload)?;
        let mut pipe = redis::pipe();
        pipe.rpush(key, body)
            .ltrim(key, -(max_items as isize), -1)
            .query_async::<()>(&mut conn)
            .await?;
        Ok(())
    }
}

#[async_trait]
impl ObsStore for RedisObsStore {
    async fn record_audit(&self, event: AuditEvent) -> StoreResult<()> {
        self.fallback.record_audit(event.clone()).await?;
        self.push(
            &self.audit_key,
            serde_json::to_value(event)?,
            self.max_events,
        )
        .await
    }

    async fn record_metric(&self, point: MetricPoint) -> StoreResult<()> {
        self.fallback.record_metric(point.clone()).await?;
        self.push(
            &self.metric_key,
            serde_json::to_value(point)?,
            self.max_metrics,
        )
        .await
    }

    async fn query_audit(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        let n = ((query.limit.max(1) as i64) * 5).min(self.max_events);
        let mut conn = self.conn().await?;
        match conn
            .lrange::<_, Vec<String>>(&self.audit_key, -(n as isize), -1)
            .await
        {
            Ok(rows) => {
                let items = rows
                    .into_iter()
                    .filter_map(|s| serde_json::from_str::<AuditEvent>(&s).ok());
                Ok(filter_audit(items, query))
            }
            Err(_) => self.fallback.query_audit(query).await,
        }
    }

    async fn query_audit_all(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        let mut conn = self.conn().await?;
        match conn
            .lrange::<_, Vec<String>>(&self.audit_key, -(self.max_events as isize), -1)
            .await
        {
            Ok(rows) => {
                let items = rows
                    .into_iter()
                    .filter_map(|s| serde_json::from_str::<AuditEvent>(&s).ok());
                let mut q = query.clone();
                q.limit = self.max_events.max(1) as usize;
                Ok(filter_audit(items, &q))
            }
            Err(_) => self.fallback.query_audit_all(query).await,
        }
    }

    async fn query_metrics(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        let n = ((query.limit.max(1) as i64) * 5).min(self.max_metrics);
        let mut conn = self.conn().await?;
        match conn
            .lrange::<_, Vec<String>>(&self.metric_key, -(n as isize), -1)
            .await
        {
            Ok(rows) => {
                let items = rows
                    .into_iter()
                    .filter_map(|s| serde_json::from_str::<MetricPoint>(&s).ok());
                Ok(filter_metrics(items, query))
            }
            Err(_) => self.fallback.query_metrics(query).await,
        }
    }

    async fn query_metrics_all(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        let mut conn = self.conn().await?;
        match conn
            .lrange::<_, Vec<String>>(&self.metric_key, -(self.max_metrics as isize), -1)
            .await
        {
            Ok(rows) => {
                let items = rows
                    .into_iter()
                    .filter_map(|s| serde_json::from_str::<MetricPoint>(&s).ok());
                let mut q = query.clone();
                q.limit = self.max_metrics.max(1) as usize;
                Ok(filter_metrics(items, &q))
            }
            Err(_) => self.fallback.query_metrics_all(query).await,
        }
    }
}

pub struct SqliteObsStore {
    inner: InMemoryObsStore,
}

impl SqliteObsStore {
    pub fn open(_path: impl AsRef<std::path::Path>) -> StoreResult<Self> {
        Ok(Self {
            inner: InMemoryObsStore::default(),
        })
    }
}

#[async_trait]
impl ObsStore for SqliteObsStore {
    async fn record_audit(&self, event: AuditEvent) -> StoreResult<()> {
        self.inner.record_audit(event).await
    }
    async fn record_metric(&self, point: MetricPoint) -> StoreResult<()> {
        self.inner.record_metric(point).await
    }
    async fn query_audit(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        self.inner.query_audit(query).await
    }
    async fn query_metrics(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        self.inner.query_metrics(query).await
    }
}

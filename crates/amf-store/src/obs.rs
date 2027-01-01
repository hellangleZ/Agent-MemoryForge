use async_trait::async_trait;
use parking_lot::Mutex as ParkingMutex;
use redis::AsyncCommands;
use rusqlite::{params_from_iter, types::Value as SqlValue, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::Path;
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
        let max_events = std::env::var("AGENT_OBSERVABILITY_MAX_EVENTS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50_000);
        let max_metrics = std::env::var("AGENT_OBSERVABILITY_MAX_METRICS")
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(50_000);
        Self::new(
            &crate::conv::redis_url_from_env(),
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
    conn: ParkingMutex<Connection>,
    max_events: i64,
    max_metrics: i64,
}

impl SqliteObsStore {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create obs db dir: {e}")))?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA busy_timeout=30000;
            CREATE TABLE IF NOT EXISTS obs_audit_events (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              ts_s REAL NOT NULL,
              tenant_id TEXT NOT NULL,
              workspace_id TEXT NOT NULL,
              actor TEXT NOT NULL,
              action TEXT NOT NULL,
              resource TEXT NOT NULL,
              ok INTEGER NOT NULL,
              detail_json TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_obs_audit_tenant_id ON obs_audit_events(tenant_id, id);
            CREATE INDEX IF NOT EXISTS idx_obs_audit_scope_id ON obs_audit_events(tenant_id, workspace_id, id);
            CREATE TABLE IF NOT EXISTS obs_metric_points (
              id INTEGER PRIMARY KEY AUTOINCREMENT,
              ts_s REAL NOT NULL,
              tenant_id TEXT NOT NULL,
              workspace_id TEXT NOT NULL,
              name TEXT NOT NULL,
              value REAL NOT NULL,
              tags_json TEXT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_obs_metrics_tenant_id ON obs_metric_points(tenant_id, id);
            CREATE INDEX IF NOT EXISTS idx_obs_metrics_scope_id ON obs_metric_points(tenant_id, workspace_id, id);
            "#,
        )?;
        let max_events = std::env::var("AGENT_OBSERVABILITY_MAX_EVENTS")
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(50_000)
            .max(1);
        let max_metrics = std::env::var("AGENT_OBSERVABILITY_MAX_METRICS")
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(50_000)
            .max(1);
        Ok(Self {
            conn: ParkingMutex::new(conn),
            max_events,
            max_metrics,
        })
    }

    fn push_eq_filter(
        clauses: &mut Vec<String>,
        binds: &mut Vec<SqlValue>,
        column: &str,
        value: Option<&str>,
    ) {
        if let Some(v) = value.map(str::trim).filter(|s| !s.is_empty()) {
            binds.push(SqlValue::Text(v.to_string()));
            clauses.push(format!("{column}=?{}", binds.len()));
        }
    }

    fn query_audit_inner(
        &self,
        query: &AuditQuery,
        unlimited: bool,
    ) -> StoreResult<Vec<AuditEvent>> {
        let mut clauses = Vec::new();
        let mut binds: Vec<SqlValue> = Vec::new();
        if !query.tenant_id.trim().is_empty() {
            Self::push_eq_filter(
                &mut clauses,
                &mut binds,
                "tenant_id",
                Some(&query.tenant_id),
            );
        }
        Self::push_eq_filter(
            &mut clauses,
            &mut binds,
            "workspace_id",
            query.workspace_id.as_deref(),
        );
        Self::push_eq_filter(&mut clauses, &mut binds, "action", query.action.as_deref());
        Self::push_eq_filter(&mut clauses, &mut binds, "actor", query.actor.as_deref());
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let limit = if unlimited {
            self.max_events
        } else {
            (query.limit.max(1) as i64).min(self.max_events)
        };
        binds.push(SqlValue::Integer(limit));
        let sql = format!(
            "SELECT ts_s, tenant_id, workspace_id, actor, action, resource, ok, detail_json FROM obs_audit_events {where_sql} ORDER BY id DESC LIMIT ?{}",
            binds.len()
        );
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let detail_json: Option<String> = row.get(7)?;
            Ok(AuditEvent {
                ts_s: row.get(0)?,
                tenant_id: row.get(1)?,
                workspace_id: row.get(2)?,
                actor: row.get(3)?,
                action: row.get(4)?,
                resource: row.get(5)?,
                ok: row.get::<_, i64>(6)? != 0,
                detail: detail_json
                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                    .and_then(|v| v.as_object().cloned()),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn query_metrics_inner(
        &self,
        query: &MetricQuery,
        unlimited: bool,
    ) -> StoreResult<Vec<MetricPoint>> {
        let mut clauses = Vec::new();
        let mut binds: Vec<SqlValue> = Vec::new();
        if !query.tenant_id.trim().is_empty() {
            Self::push_eq_filter(
                &mut clauses,
                &mut binds,
                "tenant_id",
                Some(&query.tenant_id),
            );
        }
        Self::push_eq_filter(
            &mut clauses,
            &mut binds,
            "workspace_id",
            query.workspace_id.as_deref(),
        );
        Self::push_eq_filter(&mut clauses, &mut binds, "name", query.name.as_deref());
        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", clauses.join(" AND "))
        };
        let limit = if unlimited {
            self.max_metrics
        } else {
            (query.limit.max(1) as i64).min(self.max_metrics)
        };
        binds.push(SqlValue::Integer(limit));
        let sql = format!(
            "SELECT ts_s, tenant_id, workspace_id, name, value, tags_json FROM obs_metric_points {where_sql} ORDER BY id DESC LIMIT ?{}",
            binds.len()
        );
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(binds), |row| {
            let tags_json: String = row.get(5)?;
            Ok(MetricPoint {
                ts_s: row.get(0)?,
                tenant_id: row.get(1)?,
                workspace_id: row.get(2)?,
                name: row.get(3)?,
                value: row.get(4)?,
                tags: serde_json::from_str::<Value>(&tags_json)
                    .ok()
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

#[async_trait]
impl ObsStore for SqliteObsStore {
    async fn record_audit(&self, event: AuditEvent) -> StoreResult<()> {
        let detail_json = event
            .detail
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO obs_audit_events(ts_s, tenant_id, workspace_id, actor, action, resource, ok, detail_json) VALUES (?,?,?,?,?,?,?,?)",
            rusqlite::params![
                event.ts_s,
                event.tenant_id,
                event.workspace_id,
                event.actor,
                event.action,
                event.resource,
                if event.ok { 1 } else { 0 },
                detail_json,
            ],
        )?;
        tx.execute(
            "DELETE FROM obs_audit_events WHERE id NOT IN (SELECT id FROM obs_audit_events ORDER BY id DESC LIMIT ?1)",
            rusqlite::params![self.max_events],
        )?;
        tx.commit()?;
        Ok(())
    }

    async fn record_metric(&self, point: MetricPoint) -> StoreResult<()> {
        let tags_json = serde_json::to_string(&point.tags)?;
        let mut conn = self.conn.lock();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO obs_metric_points(ts_s, tenant_id, workspace_id, name, value, tags_json) VALUES (?,?,?,?,?,?)",
            rusqlite::params![
                point.ts_s,
                point.tenant_id,
                point.workspace_id,
                point.name,
                point.value,
                tags_json,
            ],
        )?;
        tx.execute(
            "DELETE FROM obs_metric_points WHERE id NOT IN (SELECT id FROM obs_metric_points ORDER BY id DESC LIMIT ?1)",
            rusqlite::params![self.max_metrics],
        )?;
        tx.commit()?;
        Ok(())
    }

    async fn query_audit(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        self.query_audit_inner(query, false)
    }

    async fn query_audit_all(&self, query: &AuditQuery) -> StoreResult<Vec<AuditEvent>> {
        self.query_audit_inner(query, true)
    }

    async fn query_metrics(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        self.query_metrics_inner(query, false)
    }

    async fn query_metrics_all(&self, query: &MetricQuery) -> StoreResult<Vec<MetricPoint>> {
        self.query_metrics_inner(query, true)
    }
}

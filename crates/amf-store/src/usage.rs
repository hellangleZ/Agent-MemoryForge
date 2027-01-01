use async_trait::async_trait;
use chrono::{Datelike, TimeZone, Utc};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::path::Path;

use crate::error::{StoreError, StoreResult};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageEvent {
    pub id: String,
    pub ts_s: f64,
    pub month: String,
    pub tenant_id: String,
    pub workspace_id: String,
    pub user_id: String,
    pub agent_id: String,
    pub model: String,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub status: String,
    pub trace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaRecord {
    pub tenant_id: String,
    pub workspace_id: String,
    pub user_id: String,
    pub monthly_token_quota: i64,
    pub enabled: bool,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct QuotaDecision {
    pub allowed: bool,
    pub blocked: bool,
    pub used_tokens: i64,
    pub estimated_tokens: i64,
    pub monthly_token_quota: Option<i64>,
    pub remaining_tokens: Option<i64>,
    pub quota_enabled: bool,
    pub month: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct UsageSummary {
    pub tenant_id: String,
    pub workspace_id: String,
    pub user_id: String,
    pub month: String,
    pub request_count: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub total_tokens: i64,
    pub monthly_token_quota: Option<i64>,
    pub quota_enabled: bool,
    pub remaining_tokens: Option<i64>,
    pub blocked: bool,
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct UsageQuery {
    pub tenant_id: String,
    pub workspace_id: Option<String>,
    pub user_id: Option<String>,
    pub month: Option<String>,
}

#[async_trait]
pub trait UsageStore: Send + Sync {
    #[allow(clippy::too_many_arguments)]
    async fn record_usage(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        agent_id: &str,
        model: &str,
        input_tokens: i64,
        output_tokens: i64,
        status: &str,
        trace_id: Option<&str>,
    ) -> StoreResult<UsageEvent>;
    async fn set_quota(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        monthly_token_quota: i64,
        enabled: bool,
    ) -> StoreResult<QuotaRecord>;
    async fn get_quota(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
    ) -> StoreResult<Option<QuotaRecord>>;
    async fn list_quotas(
        &self,
        tenant_id: &str,
        workspace_id: Option<&str>,
        user_id: Option<&str>,
    ) -> StoreResult<Vec<QuotaRecord>>;
    async fn delete_quotas_for_user(&self, tenant_id: &str, user_id: &str) -> StoreResult<u64>;
    async fn get_month_usage(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        month: Option<&str>,
    ) -> StoreResult<i64>;
    async fn check_quota(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        estimated_tokens: i64,
        month: Option<&str>,
    ) -> StoreResult<QuotaDecision>;
    async fn list_usage_summary(&self, query: &UsageQuery) -> StoreResult<Vec<UsageSummary>>;
}

pub fn current_usage_month() -> String {
    let now = Utc::now();
    format!("{:04}-{:02}", now.year(), now.month())
}

fn normalize_month(month: Option<&str>) -> StoreResult<String> {
    let raw = month.unwrap_or("").trim();
    if raw.is_empty() {
        return Ok(current_usage_month());
    }
    let parts: Vec<&str> = raw.split('-').collect();
    if parts.len() == 2
        && parts[0].len() == 4
        && parts[1].len() == 2
        && parts[0].chars().all(|c| c.is_ascii_digit())
        && parts[1]
            .parse::<u32>()
            .ok()
            .map(|m| (1..=12).contains(&m))
            .unwrap_or(false)
    {
        Ok(raw.to_string())
    } else {
        Err(StoreError::InvalidInput("month must use YYYY-MM".into()))
    }
}

pub fn estimate_tokens(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }
    let chinese_chars = text
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .count() as i64;
    let mut english_words = 0i64;
    let mut in_word = false;
    for ch in text.chars() {
        if ch.is_ascii_alphabetic() {
            if !in_word {
                english_words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    chinese_chars + (english_words as f64 * 1.3) as i64
}

pub fn estimate_tokens_value(messages: &[serde_json::Value]) -> i64 {
    let mut total = 0i64;
    for raw in messages {
        if let Some(obj) = raw.as_object() {
            let role = obj.get("role").and_then(|v| v.as_str()).unwrap_or("");
            let content = match obj.get("content") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => serde_json::to_string(other).unwrap_or_default(),
                None => String::new(),
            };
            total += estimate_tokens(role) + estimate_tokens(&content) + 1;
        } else {
            total += estimate_tokens(&raw.to_string());
        }
    }
    total.max(0)
}

pub struct SqliteUsageStore {
    conn: Mutex<Connection>,
}

impl SqliteUsageStore {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create usage db dir: {e}")))?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA busy_timeout=30000;
            CREATE TABLE IF NOT EXISTS usage_events (
              id TEXT PRIMARY KEY,
              ts_s REAL NOT NULL,
              month TEXT NOT NULL,
              tenant_id TEXT NOT NULL,
              workspace_id TEXT NOT NULL,
              user_id TEXT NOT NULL,
              agent_id TEXT NOT NULL,
              model TEXT NOT NULL,
              input_tokens INTEGER NOT NULL,
              output_tokens INTEGER NOT NULL,
              total_tokens INTEGER NOT NULL,
              status TEXT NOT NULL,
              trace_id TEXT
            );
            CREATE INDEX IF NOT EXISTS idx_usage_events_scope_month
              ON usage_events(tenant_id, workspace_id, user_id, month);
            CREATE TABLE IF NOT EXISTS usage_quotas (
              tenant_id TEXT NOT NULL,
              workspace_id TEXT NOT NULL,
              user_id TEXT NOT NULL,
              monthly_token_quota INTEGER NOT NULL,
              enabled INTEGER NOT NULL,
              updated_at INTEGER NOT NULL,
              PRIMARY KEY (tenant_id, workspace_id, user_id)
            );
            "#,
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> StoreResult<Self> {
        Self::open(":memory:")
    }
}

fn quota_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<QuotaRecord> {
    Ok(QuotaRecord {
        tenant_id: row.get(0)?,
        workspace_id: row.get(1)?,
        user_id: row.get(2)?,
        monthly_token_quota: row.get(3)?,
        enabled: row.get::<_, i64>(4)? != 0,
        updated_at: row.get(5)?,
    })
}

#[async_trait]
impl UsageStore for SqliteUsageStore {
    async fn record_usage(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        agent_id: &str,
        model: &str,
        input_tokens: i64,
        output_tokens: i64,
        status: &str,
        trace_id: Option<&str>,
    ) -> StoreResult<UsageEvent> {
        let ts_s = crate::now_ts_s();
        let dt = Utc
            .timestamp_opt(ts_s as i64, 0)
            .single()
            .unwrap_or_else(Utc::now);
        let event = UsageEvent {
            id: uuid::Uuid::new_v4().simple().to_string(),
            ts_s,
            month: format!("{:04}-{:02}", dt.year(), dt.month()),
            tenant_id: tenant_id.to_string(),
            workspace_id: workspace_id.to_string(),
            user_id: user_id.to_string(),
            agent_id: agent_id.to_string(),
            model: model.to_string(),
            input_tokens: input_tokens.max(0),
            output_tokens: output_tokens.max(0),
            total_tokens: input_tokens.max(0) + output_tokens.max(0),
            status: if status.is_empty() {
                "success".into()
            } else {
                status.to_string()
            },
            trace_id: trace_id.map(str::to_string),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO usage_events(id, ts_s, month, tenant_id, workspace_id, user_id, agent_id, model, input_tokens, output_tokens, total_tokens, status, trace_id) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                event.id,
                event.ts_s,
                event.month,
                event.tenant_id,
                event.workspace_id,
                event.user_id,
                event.agent_id,
                event.model,
                event.input_tokens,
                event.output_tokens,
                event.total_tokens,
                event.status,
                event.trace_id
            ],
        )?;
        Ok(event)
    }

    async fn set_quota(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        monthly_token_quota: i64,
        enabled: bool,
    ) -> StoreResult<QuotaRecord> {
        let rec = QuotaRecord {
            tenant_id: tenant_id.to_string(),
            workspace_id: workspace_id.to_string(),
            user_id: user_id.to_string(),
            monthly_token_quota: monthly_token_quota.max(0),
            enabled,
            updated_at: chrono::Utc::now().timestamp(),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO usage_quotas(tenant_id, workspace_id, user_id, monthly_token_quota, enabled, updated_at) VALUES (?,?,?,?,?,?) ON CONFLICT(tenant_id, workspace_id, user_id) DO UPDATE SET monthly_token_quota=excluded.monthly_token_quota, enabled=excluded.enabled, updated_at=excluded.updated_at",
            params![
                rec.tenant_id,
                rec.workspace_id,
                rec.user_id,
                rec.monthly_token_quota,
                if rec.enabled { 1 } else { 0 },
                rec.updated_at
            ],
        )?;
        Ok(rec)
    }

    async fn get_quota(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
    ) -> StoreResult<Option<QuotaRecord>> {
        let conn = self.conn.lock();
        conn.query_row(
            "SELECT tenant_id, workspace_id, user_id, monthly_token_quota, enabled, updated_at FROM usage_quotas WHERE tenant_id=? AND workspace_id=? AND user_id=?",
            params![tenant_id, workspace_id, user_id],
            quota_from_row,
        )
        .optional()
        .map_err(StoreError::from)
    }

    async fn list_quotas(
        &self,
        tenant_id: &str,
        workspace_id: Option<&str>,
        user_id: Option<&str>,
    ) -> StoreResult<Vec<QuotaRecord>> {
        let mut sql = String::from(
            "SELECT tenant_id, workspace_id, user_id, monthly_token_quota, enabled, updated_at FROM usage_quotas WHERE tenant_id=?",
        );
        let mut args: Vec<Box<dyn rusqlite::types::ToSql>> = vec![Box::new(tenant_id.to_string())];
        if let Some(w) = workspace_id.filter(|s| !s.is_empty()) {
            sql.push_str(" AND workspace_id=?");
            args.push(Box::new(w.to_string()));
        }
        if let Some(u) = user_id.filter(|s| !s.is_empty()) {
            sql.push_str(" AND user_id=?");
            args.push(Box::new(u.to_string()));
        }
        sql.push_str(" ORDER BY workspace_id ASC, user_id ASC");
        let conn = self.conn.lock();
        let mut stmt = conn.prepare(&sql)?;
        let refs: Vec<&dyn rusqlite::types::ToSql> = args
            .iter()
            .map(|b| b.as_ref() as &dyn rusqlite::types::ToSql)
            .collect();
        let rows = stmt.query_map(refs.as_slice(), quota_from_row)?;
        Ok(rows.filter_map(Result::ok).collect())
    }

    async fn delete_quotas_for_user(&self, tenant_id: &str, user_id: &str) -> StoreResult<u64> {
        let conn = self.conn.lock();
        let n = conn.execute(
            "DELETE FROM usage_quotas WHERE tenant_id=? AND user_id=?",
            params![tenant_id, user_id],
        )?;
        Ok(n as u64)
    }

    async fn get_month_usage(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        month: Option<&str>,
    ) -> StoreResult<i64> {
        let m = normalize_month(month)?;
        let conn = self.conn.lock();
        let total: i64 = conn.query_row(
            "SELECT COALESCE(SUM(total_tokens), 0) FROM usage_events WHERE tenant_id=? AND workspace_id=? AND user_id=? AND month=?",
            params![tenant_id, workspace_id, user_id, m],
            |r| r.get(0),
        )?;
        Ok(total)
    }

    async fn check_quota(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        estimated_tokens: i64,
        month: Option<&str>,
    ) -> StoreResult<QuotaDecision> {
        let m = normalize_month(month)?;
        let quota = self.get_quota(tenant_id, workspace_id, user_id).await?;
        let used = self
            .get_month_usage(tenant_id, workspace_id, user_id, Some(&m))
            .await?;
        let estimate = estimated_tokens.max(0);
        let quota = match quota {
            Some(q) if q.enabled => q,
            other => {
                return Ok(QuotaDecision {
                    allowed: true,
                    blocked: false,
                    used_tokens: used,
                    estimated_tokens: estimate,
                    monthly_token_quota: other.map(|q| q.monthly_token_quota),
                    remaining_tokens: None,
                    quota_enabled: false,
                    month: m,
                })
            }
        };
        let remaining = (quota.monthly_token_quota - used).max(0);
        let blocked = used >= quota.monthly_token_quota || estimate > remaining;
        Ok(QuotaDecision {
            allowed: !blocked,
            blocked,
            used_tokens: used,
            estimated_tokens: estimate,
            monthly_token_quota: Some(quota.monthly_token_quota),
            remaining_tokens: Some(remaining),
            quota_enabled: true,
            month: m,
        })
    }

    async fn list_usage_summary(&self, query: &UsageQuery) -> StoreResult<Vec<UsageSummary>> {
        let m = normalize_month(query.month.as_deref())?;
        let rows: Vec<(String, String, String, String, i64, i64, i64, i64)> = {
            let mut sql = String::from(
                "SELECT tenant_id, workspace_id, user_id, month, COUNT(*) AS request_count, COALESCE(SUM(input_tokens), 0), COALESCE(SUM(output_tokens), 0), COALESCE(SUM(total_tokens), 0) FROM usage_events WHERE tenant_id=? AND month=?",
            );
            let mut args: Vec<Box<dyn rusqlite::types::ToSql + Send>> =
                vec![Box::new(query.tenant_id.clone()), Box::new(m.clone())];
            if let Some(w) = query.workspace_id.as_deref().filter(|s| !s.is_empty()) {
                sql.push_str(" AND workspace_id=?");
                args.push(Box::new(w.to_string()));
            }
            if let Some(u) = query.user_id.as_deref().filter(|s| !s.is_empty()) {
                sql.push_str(" AND user_id=?");
                args.push(Box::new(u.to_string()));
            }
            sql.push_str(" GROUP BY tenant_id, workspace_id, user_id, month ORDER BY user_id");
            let conn = self.conn.lock();
            let mut stmt = conn.prepare(&sql)?;
            let refs: Vec<&dyn rusqlite::types::ToSql> = args
                .iter()
                .map(|b| b.as_ref() as &dyn rusqlite::types::ToSql)
                .collect();
            let mapped = stmt.query_map(refs.as_slice(), |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                ))
            })?;
            mapped.filter_map(Result::ok).collect()
        };
        let mut out = Vec::with_capacity(rows.len());
        for (
            tenant_id,
            workspace_id,
            user_id,
            month,
            request_count,
            input_tokens,
            output_tokens,
            total_tokens,
        ) in rows
        {
            let quota = self.get_quota(&tenant_id, &workspace_id, &user_id).await?;
            let (quota_enabled, monthly_token_quota, remaining_tokens, blocked, updated_at) =
                match quota {
                    Some(q) if q.enabled => {
                        let rem = (q.monthly_token_quota - total_tokens).max(0);
                        let b = total_tokens >= q.monthly_token_quota;
                        (
                            true,
                            Some(q.monthly_token_quota),
                            Some(rem),
                            b,
                            Some(q.updated_at),
                        )
                    }
                    other => (
                        false,
                        other.as_ref().map(|q| q.monthly_token_quota),
                        None,
                        false,
                        other.map(|q| q.updated_at),
                    ),
                };
            out.push(UsageSummary {
                tenant_id,
                workspace_id,
                user_id,
                month,
                request_count,
                input_tokens,
                output_tokens,
                total_tokens,
                monthly_token_quota,
                quota_enabled,
                remaining_tokens,
                blocked,
                updated_at,
            });
        }
        Ok(out)
    }
}

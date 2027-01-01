#![allow(dead_code)]

use amf_index::{clean_index_snippet, LocalHit};
use dashmap::DashMap;
use serde_json::{Map, Value};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions, PgRow};
use sqlx::Row;
use std::str::FromStr;
use std::sync::LazyLock;
use std::time::Duration;

static POOLS: LazyLock<DashMap<String, PgPool>> = LazyLock::new(DashMap::new);

#[derive(Debug, Clone)]
pub struct PgVectorConfig {
    pub dsn: String,
    pub dim: usize,
    pub table_name: String,
    pub connect_timeout_s: f64,
}

pub fn safe_identifier(value: &str) -> Result<String, String> {
    let text = value.trim();
    if text.is_empty() {
        return Err("identifier must not be empty".into());
    }
    if !text.chars().all(|c| c.is_alphanumeric() || c == '_') {
        return Err("identifier may contain only letters, numbers, and underscore".into());
    }
    if text.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return Err("identifier must not start with a number".into());
    }
    Ok(text.to_string())
}

pub fn pgvector_config_from_env() -> Option<PgVectorConfig> {
    let backend = std::env::var("AGENT_MEMORY_VECTOR_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let dsn = std::env::var("AGENT_MEMORY_PGVECTOR_DSN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("AGENT_MEMORY_POSTGRES_DSN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_default();
    if !backend.is_empty() && !matches!(backend.as_str(), "pgvector" | "postgres" | "postgresql") {
        return None;
    }
    if backend != "pgvector" && backend != "postgres" && backend != "postgresql" && dsn.is_empty() {
        return None;
    }
    if dsn.is_empty() {
        return None;
    }
    let dim = std::env::var("AGENT_MEMORY_PGVECTOR_DIM")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .filter(|d| *d > 0)
        .unwrap_or(1536);
    let raw_table = std::env::var("AGENT_MEMORY_PGVECTOR_TABLE")
        .unwrap_or_else(|_| "agent_memory_vectors".to_string());
    let table_name = match safe_identifier(&raw_table) {
        Ok(t) => t,
        Err(e) => {
            tracing::warn!(error = %e, "invalid AGENT_MEMORY_PGVECTOR_TABLE; pgvector disabled");
            return None;
        }
    };
    let connect_timeout_s = std::env::var("AGENT_MEMORY_PGVECTOR_CONNECT_TIMEOUT_S")
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|t| *t > 0.0)
        .unwrap_or(5.0);
    Some(PgVectorConfig {
        dsn,
        dim,
        table_name,
        connect_timeout_s,
    })
}

pub fn vector_literal(values: &[f32]) -> Result<String, String> {
    if values.is_empty() {
        return Err("embedding must not be empty".into());
    }
    let mut parts = Vec::with_capacity(values.len());
    for v in values {
        if !v.is_finite() {
            return Err("embedding contains non-finite value".into());
        }
        if *v == 0.0 {
            parts.push("0".to_string());
        } else {
            parts.push(format!("{v}"));
        }
    }
    Ok(format!("[{}]", parts.join(",")))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PgBind {
    Scalar(String),
    TextArray(Vec<String>),
}

/// Build the parameterized `WHERE` clause for pgvector search. `$1` is reserved for query vector.
pub fn build_search_where(
    tenant_id: &str,
    workspace_id: &str,
    tiers: Option<&[String]>,
    scopes: Option<&[String]>,
    memory_kinds: Option<&[String]>,
    path_prefixes: Option<&[String]>,
    viewer_user_id: Option<&str>,
) -> (String, Vec<PgBind>, usize) {
    let mut clauses = vec![
        "tenant_id = $2".to_string(),
        "workspace_id = $3".to_string(),
    ];
    let mut binds: Vec<PgBind> = vec![
        PgBind::Scalar(tenant_id.to_string()),
        PgBind::Scalar(workspace_id.to_string()),
    ];
    let mut next_idx = 4usize;
    if let Some(t) = tiers.filter(|t| !t.is_empty()) {
        clauses.push(format!("tier = ANY(${next_idx}::text[])"));
        binds.push(PgBind::TextArray(t.to_vec()));
        next_idx += 1;
    }
    if let Some(s) = scopes.filter(|s| !s.is_empty()) {
        clauses.push(format!("scope = ANY(${next_idx}::text[])"));
        binds.push(PgBind::TextArray(s.to_vec()));
        next_idx += 1;
    }
    if let Some(k) = memory_kinds.filter(|k| !k.is_empty()) {
        clauses.push(format!("memory_kind = ANY(${next_idx}::text[])"));
        binds.push(PgBind::TextArray(k.to_vec()));
        next_idx += 1;
    }
    if let Some(p) = path_prefixes.filter(|p| !p.is_empty()) {
        let mut ors = Vec::new();
        for pref in p {
            ors.push(format!("path LIKE ${next_idx}"));
            binds.push(PgBind::Scalar(format!("{pref}%")));
            next_idx += 1;
        }
        clauses.push(format!("({})", ors.join(" OR ")));
    }
    let private_tiers = || PgBind::TextArray(vec!["stm".into(), "wm".into(), "preferences".into()]);
    match viewer_user_id {
        None => {}
        Some("") => {
            clauses.push(format!(
                "(tier IS NULL OR tier <> ALL(${next_idx}::text[]))"
            ));
            binds.push(private_tiers());
        }
        Some(user) => {
            clauses.push(format!(
                "(tier IS NULL OR tier <> ALL(${next_idx}::text[]) OR metadata_json->>'user_id' = ${})",
                next_idx + 1
            ));
            binds.push(private_tiers());
            binds.push(PgBind::Scalar(user.to_string()));
        }
    }
    let limit_idx = binds.len() + 2;
    (clauses.join(" AND "), binds, limit_idx)
}

pub struct PgVectorIndex {
    pub config: PgVectorConfig,
    pub tenant_id: String,
    pub workspace_id: String,
}

impl PgVectorIndex {
    pub fn new(config: PgVectorConfig, tenant_id: &str, workspace_id: &str) -> Self {
        Self {
            config,
            tenant_id: tenant_id.to_string(),
            workspace_id: workspace_id.to_string(),
        }
    }

    pub fn from_env(tenant_id: &str, workspace_id: &str) -> Option<Self> {
        pgvector_config_from_env().map(|cfg| Self::new(cfg, tenant_id, workspace_id))
    }

    pub async fn pool(&self) -> Result<PgPool, String> {
        let key = format!(
            "{}|{}|{}",
            self.config.dsn, self.config.connect_timeout_s, self.config.table_name
        );
        if let Some(p) = POOLS.get(&key) {
            return Ok(p.value().clone());
        }
        let timeout = Duration::from_secs_f64(self.config.connect_timeout_s.max(0.1));
        let opts = PgConnectOptions::from_str(&self.config.dsn)
            .map_err(|e| format!("invalid pgvector DSN: {e}"))?;
        let pool = tokio::time::timeout(
            timeout,
            PgPoolOptions::new()
                .max_connections(4)
                .acquire_timeout(timeout)
                .connect_with(opts),
        )
        .await
        .map_err(|_| "pgvector connect timed out".to_string())?
        .map_err(|e| format!("pgvector connect failed: {e}"))?;
        self.create_schema(&pool).await?;
        POOLS.insert(key, pool.clone());
        Ok(pool)
    }

    async fn create_schema(&self, pool: &PgPool) -> Result<(), String> {
        let table = safe_identifier(&self.config.table_name)?;
        let dim = self.config.dim;
        sqlx::query("CREATE EXTENSION IF NOT EXISTS vector")
            .execute(pool)
            .await
            .map_err(|e| format!("pgvector extension: {e}"))?;
        sqlx::query(&format!(
            "CREATE TABLE IF NOT EXISTS {table} (\
              id BIGSERIAL PRIMARY KEY,\
              tenant_id TEXT NOT NULL,\
              workspace_id TEXT NOT NULL,\
              path TEXT NOT NULL,\
              entry_id TEXT,\
              tier TEXT,\
              scope TEXT,\
              memory_kind TEXT,\
              created_at TEXT,\
              line_start INTEGER NOT NULL DEFAULT 1,\
              embedding vector({dim}) NOT NULL,\
              content TEXT,\
              metadata_json JSONB NOT NULL DEFAULT '{{}}'::jsonb,\
              updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),\
              UNIQUE (tenant_id, workspace_id, path, entry_id, line_start)\
            )"
        ))
        .execute(pool)
        .await
        .map_err(|e| format!("pgvector create table: {e}"))?;
        if let Err(e) = sqlx::query(&format!("ALTER TABLE {table} ADD COLUMN memory_kind TEXT"))
            .execute(pool)
            .await
        {
            tracing::debug!(error = %e, "pgvector ALTER TABLE memory_kind skipped");
        }
        sqlx::query(&format!(
            "CREATE INDEX IF NOT EXISTS {table}_scope_idx ON {table} (tenant_id, workspace_id, tier, scope, memory_kind)"
        ))
        .execute(pool)
        .await
        .map_err(|e| format!("pgvector scope index: {e}"))?;
        if let Err(e) = sqlx::query(&format!(
            "CREATE INDEX IF NOT EXISTS {table}_embedding_hnsw_idx ON {table} USING hnsw (embedding vector_cosine_ops)"
        ))
        .execute(pool)
        .await
        {
            tracing::debug!(error = %e, "pgvector HNSW index skipped");
        }
        Ok(())
    }

    pub async fn ensure_schema(&self) -> Result<(), String> {
        self.pool().await.map(|_| ())
    }

    pub async fn upsert_chunks(&self, rows: &[PgVectorRow]) -> Result<(), String> {
        if rows.is_empty() {
            return Ok(());
        }
        let pool = self.pool().await?;
        let table = safe_identifier(&self.config.table_name)?;
        let mut tx = pool.begin().await.map_err(|e| e.to_string())?;
        for row in rows {
            if row.embedding.len() != self.config.dim {
                return Err(format!(
                    "embedding dim {} does not match pgvector dim {}",
                    row.embedding.len(),
                    self.config.dim
                ));
            }
            let lit = vector_literal(&row.embedding)?;
            let meta_s = serde_json::to_string(&row.metadata).unwrap_or_else(|_| "{}".into());
            sqlx::query(&format!(
                "INSERT INTO {table} \
                 (tenant_id, workspace_id, path, entry_id, tier, scope, memory_kind, created_at, line_start, embedding, content, metadata_json, updated_at) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10::vector, $11, $12::jsonb, now()) \
                 ON CONFLICT (tenant_id, workspace_id, path, entry_id, line_start) DO UPDATE SET \
                 tier = EXCLUDED.tier, scope = EXCLUDED.scope, memory_kind = EXCLUDED.memory_kind, \
                 created_at = EXCLUDED.created_at, embedding = EXCLUDED.embedding, content = EXCLUDED.content, \
                 metadata_json = EXCLUDED.metadata_json, updated_at = now()"
            ))
            .bind(&self.tenant_id)
            .bind(&self.workspace_id)
            .bind(&row.path)
            .bind(&row.entry_id)
            .bind(&row.tier)
            .bind(&row.scope)
            .bind(&row.memory_kind)
            .bind(&row.created_at)
            .bind(row.line_start as i32)
            .bind(&lit)
            .bind(&row.content)
            .bind(&meta_s)
            .execute(&mut *tx)
            .await
            .map_err(|e| format!("pgvector upsert: {e}"))?;
        }
        tx.commit().await.map_err(|e| e.to_string())
    }

    pub async fn delete_by_path(&self, path: &str) -> Result<u64, String> {
        let pool = self.pool().await?;
        let table = safe_identifier(&self.config.table_name)?;
        let res = sqlx::query(&format!(
            "DELETE FROM {table} WHERE tenant_id = $1 AND workspace_id = $2 AND path = $3"
        ))
        .bind(&self.tenant_id)
        .bind(&self.workspace_id)
        .bind(path)
        .execute(&pool)
        .await
        .map_err(|e| format!("pgvector delete_by_path: {e}"))?;
        Ok(res.rows_affected())
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn search(
        &self,
        query_embedding: &[f32],
        top_k: usize,
        tiers: Option<&[String]>,
        scopes: Option<&[String]>,
        memory_kinds: Option<&[String]>,
        path_prefixes: Option<&[String]>,
        viewer_user_id: Option<&str>,
    ) -> Result<Vec<PgVectorHit>, String> {
        if query_embedding.len() != self.config.dim {
            return Ok(Vec::new());
        }
        let query_vec = vector_literal(query_embedding)?;
        let pool = self.pool().await?;
        let table = safe_identifier(&self.config.table_name)?;
        let (where_sql, binds, limit_idx) = build_search_where(
            &self.tenant_id,
            &self.workspace_id,
            tiers,
            scopes,
            memory_kinds,
            path_prefixes,
            viewer_user_id,
        );
        let sql = format!(
            "SELECT path, line_start, entry_id, tier, scope, memory_kind, created_at, metadata_json::text AS metadata_text, content, \
             1 - (embedding <=> $1::vector) AS score \
             FROM {table} WHERE {where_sql} ORDER BY embedding <=> $1::vector LIMIT ${}",
            limit_idx
        );
        let mut q = sqlx::query(&sql).bind(&query_vec);
        for bind in &binds {
            match bind {
                PgBind::Scalar(v) => q = q.bind(v.clone()),
                PgBind::TextArray(v) => q = q.bind(v.clone()),
            }
        }
        q = q.bind(top_k as i64);
        let rows = q
            .fetch_all(&pool)
            .await
            .map_err(|e| format!("pgvector search: {e}"))?;
        Ok(rows.iter().map(row_to_hit).collect())
    }
}

#[derive(Debug, Clone)]
pub struct PgVectorHit {
    pub path: String,
    pub entry_id: Option<String>,
    pub tier: Option<String>,
    pub scope: Option<String>,
    pub memory_kind: Option<String>,
    pub created_at: Option<String>,
    pub line_start: i64,
    pub content: String,
    pub metadata_json: Map<String, Value>,
    pub score: f64,
    pub snippet: String,
}

impl PgVectorHit {
    pub fn to_local_hit(&self) -> LocalHit {
        LocalHit {
            score: self.score,
            snippet: self.snippet.clone(),
            path: self.path.clone(),
            line: self.line_start,
            entry_id: self.entry_id.clone(),
            tier: self.tier.clone(),
            scope: self.scope.clone(),
            created_at: self.created_at.clone(),
            metadata: self.metadata_json.clone(),
        }
    }
}

fn row_to_hit(row: &PgRow) -> PgVectorHit {
    let meta_s: Option<String> = row.try_get("metadata_text").ok().flatten();
    let metadata: Map<String, Value> = meta_s
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let content: String = row
        .try_get::<Option<String>, _>("content")
        .ok()
        .flatten()
        .unwrap_or_default();
    let line: i32 = row.try_get("line_start").unwrap_or(1);
    let score: f64 = row.try_get("score").unwrap_or(0.0);
    let memory_kind = metadata
        .get("memory_kind")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| row.try_get("memory_kind").ok().flatten());
    PgVectorHit {
        score,
        snippet: clean_index_snippet(&content, &metadata),
        path: row.try_get("path").unwrap_or_default(),
        line_start: i64::from(line),
        entry_id: row.try_get("entry_id").ok().flatten(),
        tier: row.try_get("tier").ok().flatten(),
        scope: row.try_get("scope").ok().flatten(),
        memory_kind,
        created_at: row.try_get("created_at").ok().flatten(),
        content,
        metadata_json: metadata,
    }
}

#[derive(Debug, Clone)]
pub struct PgVectorRow {
    pub path: String,
    pub entry_id: Option<String>,
    pub tier: Option<String>,
    pub scope: Option<String>,
    pub memory_kind: Option<String>,
    pub created_at: Option<String>,
    pub line_start: i64,
    pub content: String,
    pub metadata: Map<String, Value>,
    pub embedding: Vec<f32>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_literal_matches_python_format_and_rejects_non_finite() {
        assert_eq!(vector_literal(&[1.0, 0.25, -2.0]).unwrap(), "[1,0.25,-2]");
        assert!(vector_literal(&[f32::NAN]).is_err());
        assert!(vector_literal(&[f32::INFINITY]).is_err());
        assert!(vector_literal(&[]).is_err());
    }

    #[test]
    fn identifier_validation() {
        assert!(safe_identifier("agent_memory_vectors").is_ok());
        assert!(safe_identifier("1bad").is_err());
        assert!(safe_identifier("bad-name").is_err());
        assert!(safe_identifier("").is_err());
    }

    #[test]
    fn viewer_predicate_shapes() {
        let (sql_priv, binds_priv, lim_priv) =
            build_search_where("t", "w", None, None, None, None, None);
        assert_eq!(sql_priv, "tenant_id = $2 AND workspace_id = $3");
        assert_eq!(binds_priv.len(), 2);
        assert_eq!(lim_priv, 4);
        let (sql_anon, binds_anon, lim_anon) =
            build_search_where("t", "w", None, None, None, None, Some(""));
        assert!(sql_anon.contains("tier IS NULL OR tier <> ALL($4::text[])"));
        assert!(!sql_anon.contains("metadata_json"));
        assert_eq!(binds_anon.len(), 3);
        assert_eq!(lim_anon, 5);
        let (sql_user, binds_user, _) =
            build_search_where("t", "w", None, None, None, None, Some("alice"));
        assert!(sql_user.contains("metadata_json->>'user_id' = $5"));
        assert_eq!(binds_user.last(), Some(&PgBind::Scalar("alice".into())));
    }

    #[test]
    fn single_element_array_filters_stay_arrays() {
        let tiers = vec!["semantic".to_string()];
        let (_, binds, lim) =
            build_search_where("t", "w", Some(&tiers), None, None, None, Some("alice"));
        assert_eq!(binds[2], PgBind::TextArray(vec!["semantic".to_string()]));
        assert_eq!(lim, 7);
    }
}

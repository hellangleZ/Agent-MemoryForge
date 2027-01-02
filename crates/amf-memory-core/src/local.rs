use amf_contract::*;
use amf_index::{
    entry_is_superseded, entry_ttl_expired, format_entry, hex_sha256, iter_entries, list_md_files,
    DocInput, LocalHit, ParsedEntry, SearchFilters, WorkspaceIndex,
};
use dashmap::DashMap;
use parking_lot::Mutex;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, OnceLock, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

use crate::canonical;

#[path = "key_mapping.rs"]
pub mod key_mapping;
#[path = "pgvector.rs"]
pub mod pgvector;
#[path = "text_proc.rs"]
pub mod text_proc;

/// Canonical supported memory tiers (order matches `canonical::CANONICAL_TIERS`).
const CANONICAL_TIERS: [&str; 3] = canonical::CANONICAL_TIERS;
/// Private tiers (owner-scoped; strict cross-user isolation).
const PRIVATE_TIERS: [&str; 2] = ["stm", "preferences"];

#[derive(Clone)]
pub struct LocalConfig {
    pub file_root: PathBuf,
    pub rebuild_enabled: bool,
    pub neo4j_url: Option<String>,
}

impl LocalConfig {
    pub fn from_env() -> Self {
        let root = std::env::var("AGENT_MEMORY_FILE_ROOT")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
                PathBuf::from(home).join(".agent_memory_service/workspaces")
            });
        let rebuild = matches!(
            std::env::var("AGENT_MEMORY_INDEX_REBUILD_ENABLED")
                .unwrap_or_default()
                .trim()
                .to_lowercase()
                .as_str(),
            "1" | "true" | "yes" | "on"
        );
        Self {
            file_root: root,
            rebuild_enabled: rebuild,
            neo4j_url: std::env::var("NEO4J_HTTP_BASE_URL").ok(),
        }
    }
}

struct LineCacheEntry {
    len: u64,
    next_line: i64,
}

pub struct LocalFileBackend {
    pub config: LocalConfig,
    ws_locks: Mutex<HashMap<String, Arc<AsyncMutex<()>>>>,
    indexes: DashMap<String, Arc<WorkspaceIndex>>,
    ws_scopes: DashMap<String, (String, String)>,
    line_counts: DashMap<String, LineCacheEntry>,
    generation: DashMap<String, u64>,
    stats_cache: DashMap<String, (u64, Value)>,
    negative_cache: DashMap<String, (Instant, Value)>,
    query_vec_cache: DashMap<String, (Instant, Vec<f32>)>,
    commit_tx: OnceLock<mpsc::Sender<CommitJob>>,
    embedder: Arc<amf_clients::JinaClient>,
    vector_enabled_for_test: bool,
    offline: bool,
    rebuild_guard: Mutex<()>,
    auto_rebuild_last_attempt: DashMap<String, f64>,
    auto_stale_check_last: DashMap<String, f64>,
}

const QUERY_VECTOR_TTL: Duration = Duration::from_secs(60);
const QUERY_VECTOR_CACHE_MAX_ENTRIES: usize = 4096;
const DEFAULT_EMBEDDING_TIMEOUT_MS: u64 = 2700;

pub fn embedding_timeout_ms_from(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_EMBEDDING_TIMEOUT_MS)
        .clamp(100, 15000)
}

pub fn embedding_timeout() -> Duration {
    Duration::from_millis(embedding_timeout_ms_from(
        std::env::var("AMF_EMBEDDING_TIMEOUT_MS").ok().as_deref(),
    ))
}

pub fn normalize_vector_query(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

struct CommitJob {
    index: Arc<WorkspaceIndex>,
    deletes: Vec<String>,
    upserts: Vec<DocInput>,
    ack: tokio::sync::oneshot::Sender<Result<(), String>>,
}

async fn commit_worker(mut rx: mpsc::Receiver<CommitJob>) {
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        // Drain already-queued concurrent requests without adding fixed latency to single writes.
        while batch.len() < 256 {
            match rx.try_recv() {
                Ok(next) => batch.push(next),
                Err(_) => break,
            }
        }
        // Group by SQLite index identity
        let mut groups: HashMap<usize, Vec<CommitJob>> = HashMap::new();
        for job in batch {
            groups
                .entry(Arc::as_ptr(&job.index) as usize)
                .or_default()
                .push(job);
        }
        for (_id, jobs) in groups {
            let index = jobs[0].index.clone();
            let mut deletes = Vec::new();
            let mut upserts = Vec::new();
            for j in &jobs {
                for p in &j.deletes {
                    if !deletes.contains(p) {
                        deletes.push(p.clone());
                    }
                }
                upserts.extend(j.upserts.iter().cloned());
            }
            let idx_clone = index.clone();
            let sql_res = tokio::task::spawn_blocking(move || {
                index
                    .apply_batch(&deletes, &upserts)
                    .map(|_| (deletes, upserts))
            })
            .await
            .unwrap_or_else(|e| Err(format!("join error: {e}")));
            match sql_res {
                Ok((del, up)) => {
                    idx_clone.apply_memory_batch(&del, &up);
                }
                Err(e) => {
                    for j in jobs {
                        let _ = j.ack.send(Err(e.clone()));
                    }
                    continue;
                }
            }
            for j in jobs {
                let _ = j.ack.send(Ok(()));
            }
        }
    }
}

use std::time::Instant;

impl LocalFileBackend {
    pub fn new(config: LocalConfig) -> Result<Self, String> {
        std::fs::create_dir_all(&config.file_root)
            .map_err(|e| format!("create file root failed: {e}"))?;
        Ok(Self {
            config,
            ws_locks: Mutex::new(HashMap::new()),
            indexes: DashMap::new(),
            ws_scopes: DashMap::new(),
            line_counts: DashMap::new(),
            generation: DashMap::new(),
            stats_cache: DashMap::new(),
            negative_cache: DashMap::new(),
            query_vec_cache: DashMap::new(),
            commit_tx: OnceLock::new(),
            embedder: Arc::new(amf_clients::JinaClient::from_env(
                amf_clients::build_http_client(10, 32),
            )),
            vector_enabled_for_test: false,
            offline: false,
            rebuild_guard: Mutex::new(()),
            auto_rebuild_last_attempt: DashMap::new(),
            auto_stale_check_last: DashMap::new(),
        })
    }

    pub fn from_env() -> Result<Self, String> {
        Self::new(LocalConfig::from_env())
    }

    pub fn with_embedder_for_test(mut self, embedder: Arc<amf_clients::JinaClient>) -> Self {
        self.embedder = embedder;
        self.vector_enabled_for_test = true;
        self
    }

    /// True when the local vector embedding client is actually used on retrieval.
    pub fn vector_enabled(&self) -> bool {
        !self.offline && (self.vector_enabled_for_test || env_flag("AGENT_MEMORY_VECTOR_ENABLED"))
    }

    /// Used by the ephemeral, fixed-input console walkthrough, even on a connected server.
    pub fn offline(mut self) -> Self {
        self.offline = true;
        self
    }

    pub fn cached_query_vector_count(&self) -> usize {
        self.query_vec_cache.len()
    }

    /// Reconcile every workspace derived index under `file_root` from Markdown
    /// source-of-truth files. Returns the number of workspaces reconciled.
    /// A corrupt workspace index is logged and skipped so startup never aborts.
    pub fn reconcile_all_workspaces(&self) -> Result<usize, BackendError> {
        let mut reconciled = 0usize;
        let entries = std::fs::read_dir(&self.config.file_root)
            .map_err(|e| BackendError::internal(format!("file_root read_dir: {e}")))?;
        for entry in entries.flatten() {
            let path = entry.path();
            let is_ws_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false)
                && entry.file_name().to_string_lossy().starts_with("t_")
                && entry.file_name().to_string_lossy().contains("__ws_");
            if !is_ws_dir {
                continue;
            }
            match self.index_for(&path) {
                Ok(idx) => {
                    let needs_reconcile =
                        idx.index_is_stale(&path) || idx.is_empty_with_files(&path);
                    if needs_reconcile {
                        match self.rebuild_from_markdown_clean(&path) {
                            Ok(_) => {}
                            Err(e) => {
                                tracing::warn!(
                                    workspace = %path.display(),
                                    error = %e.detail,
                                    "startup reconcile rebuild failed; continuing"
                                );
                            }
                        }
                    }
                    self.invalidate_path(&path);
                    reconciled += 1;
                }
                Err(e) => {
                    tracing::warn!(
                        workspace = %path.display(),
                        error = %e.detail,
                        "skipping corrupt or unopenable workspace index during startup reconcile"
                    );
                }
            }
        }
        Ok(reconciled)
    }

    async fn query_embedding(&self, query: &str) -> Option<Vec<f32>> {
        self.query_embedding_with_ttl(query, QUERY_VECTOR_TTL).await
    }

    pub async fn query_embedding_with_ttl(&self, query: &str, ttl: Duration) -> Option<Vec<f32>> {
        if !self.vector_enabled() {
            return None;
        }
        let emb = self.embedder.as_ref();
        let key = normalize_vector_query(query);
        if let Some(entry) = self.query_vec_cache.get(&key) {
            if entry.value().0.elapsed() < ttl {
                amf_metrics::METRICS.inc_cache("simple_query_vec", true);
                return Some(entry.value().1.clone());
            }
            drop(entry);
            self.query_vec_cache.remove(&key);
        }
        amf_metrics::METRICS.inc_cache("simple_query_vec", false);
        let embed_fut: std::pin::Pin<
            Box<dyn std::future::Future<Output = anyhow::Result<Vec<f32>>> + Send + '_>,
        > = if azure_embedding_provider() {
            Box::pin(async move {
                let vecs = azure_embed_texts(&[query])
                    .await
                    .map_err(anyhow::Error::msg)?;
                vecs.into_iter()
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("azure returned no embedding"))
            })
        } else {
            Box::pin(emb.embed(query))
        };
        let vec = match tokio::time::timeout(embedding_timeout(), embed_fut).await {
            Ok(Ok(v)) => v,
            _ => {
                amf_metrics::METRICS.inc_counter("local_query_embedding_fail_open");
                return None;
            }
        };
        if self.query_vec_cache.len() >= QUERY_VECTOR_CACHE_MAX_ENTRIES {
            if let Some(old_key) = self
                .query_vec_cache
                .iter()
                .max_by_key(|entry| entry.value().0.elapsed())
                .map(|entry| entry.key().clone())
            {
                self.query_vec_cache.remove(&old_key);
            }
        }
        self.query_vec_cache
            .insert(key, (Instant::now(), vec.clone()));
        Some(vec)
    }

    fn ws_root(&self, tenant: &str, ws: &str) -> Result<PathBuf, BackendError> {
        let t = safe_scope_part(tenant);
        let w = safe_scope_part(ws);
        let root = self.config.file_root.join(format!("t_{t}__ws_{w}"));
        std::fs::create_dir_all(&root)
            .map_err(|e| BackendError::internal(format!("workspace dir: {e}")))?;
        self.ws_scopes.insert(
            root.to_string_lossy().to_string(),
            (tenant.to_string(), ws.to_string()),
        );
        Ok(root)
    }

    fn index_for(&self, ws_root: &Path) -> Result<Arc<WorkspaceIndex>, BackendError> {
        let key = ws_root.to_string_lossy().to_string();
        let sqlite_path = ws_root.join(".index").join("index.sqlite");
        if let Some(i) = self.indexes.get(&key) {
            let cached = i.value().clone();
            drop(i);
            if sqlite_file_is_valid(&sqlite_path) {
                return Ok(cached);
            }
            // The derived SQLite file was deleted or overwritten externally.
            // Never serve results from an in-memory handle to a corrupt DB.
            self.indexes.remove(&key);
            tracing::warn!(
                workspace = %ws_root.display(),
                "cached index handle invalidated because index.sqlite changed or is corrupt"
            );
        }

        let sqlite_existed_valid = sqlite_file_is_valid(&sqlite_path);
        match self.open_fresh_index(ws_root, !sqlite_existed_valid) {
            Ok(idx) => Ok(idx),
            Err(open_err) => {
                if auto_rebuild_enabled_on_failure() && is_corruption_message(&open_err.detail) {
                    if let Ok(idx) = self.rebuild_on_failure_sync(ws_root) {
                        return Ok(idx);
                    }
                }
                Err(open_err)
            }
        }
    }

    fn open_fresh_index(
        &self,
        ws_root: &Path,
        index_missing: bool,
    ) -> Result<Arc<WorkspaceIndex>, BackendError> {
        let sqlite_path = ws_root.join(".index").join("index.sqlite");
        if index_missing && !sqlite_path.exists() {
            remove_sqlite_sidecars(&sqlite_path);
        }
        let idx = match WorkspaceIndex::open(ws_root) {
            Ok(idx) => Arc::new(idx),
            Err(e) => {
                tracing::warn!(workspace = %ws_root.display(), error = %e, "index open failed");
                let detail = if is_corruption_message(&e) {
                    "Search index is corrupted; rebuild the index".to_string()
                } else {
                    format!("Search index error: {e}")
                };
                return Err(BackendError::unavailable(detail));
            }
        };
        if index_missing {
            if let Err(e) = idx.rebuild_from_files(ws_root) {
                tracing::warn!(workspace = %ws_root.display(), error = %e, "index initial reconcile failed");
                return Err(BackendError::unavailable(format!(
                    "Search index error: {e}"
                )));
            }
        }
        let key = ws_root.to_string_lossy().to_string();
        self.indexes.insert(key, idx.clone());
        self.invalidate_path(ws_root);
        Ok(idx)
    }

    fn rebuild_from_markdown_clean(
        &self,
        ws_root: &Path,
    ) -> Result<Arc<WorkspaceIndex>, BackendError> {
        let sqlite_path = ws_root.join(".index").join("index.sqlite");
        let key = ws_root.to_string_lossy().to_string();
        self.indexes.remove(&key);
        let _ = std::fs::remove_file(&sqlite_path);
        remove_sqlite_sidecars(&sqlite_path);
        self.line_counts
            .retain(|k, _| !k.starts_with(&format!("{}/", ws_root.to_string_lossy())));
        let idx = WorkspaceIndex::open(ws_root)
            .map_err(|e| BackendError::unavailable(format!("Search index error: {e}")))?;
        idx.rebuild_from_files(ws_root)
            .map_err(|e| BackendError::unavailable(format!("Search index error: {e}")))?;
        let idx = Arc::new(idx);
        self.indexes.insert(key, idx.clone());
        self.invalidate_path(ws_root);
        Ok(idx)
    }

    fn rebuild_on_failure_sync(&self, ws_root: &Path) -> Result<Arc<WorkspaceIndex>, BackendError> {
        let guard = self.rebuild_guard.lock();
        let key = ws_root.to_string_lossy().to_string();
        let now = now_secs_f64();
        let backoff_s = env_f64("AGENT_MEMORY_INDEX_AUTO_REBUILD_FAILURE_BACKOFF_S", 60.0);
        if let Some(last) = self.auto_rebuild_last_attempt.get(&key) {
            if *last.value() > 0.0 && now - *last.value() < backoff_s {
                return Err(BackendError::unavailable(
                    "Search index is corrupted; rebuild the index",
                ));
            }
        }
        self.auto_rebuild_last_attempt.insert(key.clone(), now);
        match self.rebuild_from_markdown_clean(ws_root) {
            Ok(idx) => {
                self.auto_rebuild_last_attempt.remove(&key);
                drop(guard);
                Ok(idx)
            }
            Err(e) => {
                tracing::warn!(workspace = %ws_root.display(), error = %e.detail, "auto index rebuild failed");
                Err(e)
            }
        }
    }

    fn maybe_rebuild_stale(&self, ws_root: &Path) {
        if !auto_rebuild_enabled_on_stale() {
            return;
        }
        let key = ws_root.to_string_lossy().to_string();
        let now = now_secs_f64();
        let interval_s = env_f64(
            "AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_CHECK_INTERVAL_S",
            30.0,
        );
        if let Some(last_check) = self.auto_stale_check_last.get(&key) {
            if *last_check.value() > 0.0 && now - *last_check.value() < interval_s {
                return;
            }
        }
        self.auto_stale_check_last.insert(key.clone(), now);
        let sqlite_path = ws_root.join(".index").join("index.sqlite");
        if !compute_index_stale_mtime(ws_root, &sqlite_path) {
            return;
        }
        let cooldown_s = env_f64("AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_COOLDOWN_S", 600.0);
        {
            let _guard = self.rebuild_guard.lock();
            if let Some(last) = self.auto_rebuild_last_attempt.get(&key) {
                if *last.value() > 0.0 && now_secs_f64() - *last.value() < cooldown_s {
                    return;
                }
            }
            self.auto_rebuild_last_attempt.insert(key.clone(), now);
            match self.rebuild_from_markdown_clean(ws_root) {
                Ok(_) => {
                    tracing::info!(workspace = %ws_root.display(), "rebuilt stale file-first index");
                }
                Err(e) => {
                    tracing::warn!(workspace = %ws_root.display(), error = %e.detail, "stale index rebuild failed");
                }
            }
        }
    }

    fn invalidate_path(&self, ws_root: &Path) {
        let key = ws_root.to_string_lossy().to_string();
        if let Some(scope) = self.ws_scopes.get(&key) {
            let (tenant, ws) = scope.value();
            let prefix = format!("{tenant}::{ws}::");
            self.stats_cache.retain(|k, _| !k.starts_with(&prefix));
            self.negative_cache.retain(|k, _| !k.starts_with(&prefix));
            let gen_key = format!("{tenant}::{ws}");
            if let Some(mut g) = self.generation.get_mut(&gen_key) {
                *g.value_mut() += 1;
            }
        }
        let file_prefix = format!("{}/", key.trim_end_matches('/'));
        self.line_counts
            .retain(|k, _| k != &key && !k.starts_with(&file_prefix));
    }

    async fn lock_ws(&self, tenant: &str, ws: &str) -> OwnedMutexGuard<()> {
        let key = format!("{tenant}::{ws}");
        let lock = {
            let mut m = self.ws_locks.lock();
            m.entry(key)
                .or_insert_with(|| Arc::new(AsyncMutex::new(())))
                .clone()
        };
        lock.lock_owned().await
    }

    async fn submit_index_commit(
        &self,
        index: &Arc<WorkspaceIndex>,
        deletes: Vec<String>,
        upserts: Vec<DocInput>,
    ) -> Result<(), BackendError> {
        let tx = if let Some(tx) = self.commit_tx.get() {
            tx.clone()
        } else {
            let (tx, rx) = mpsc::channel(4096);
            tokio::spawn(commit_worker(rx));
            let _ = self.commit_tx.set(tx.clone());
            self.commit_tx.get().cloned().unwrap_or(tx)
        };
        let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
        tx.send(CommitJob {
            index: index.clone(),
            deletes,
            upserts,
            ack: ack_tx,
        })
        .await
        .map_err(|_| BackendError::internal("index commit worker stopped"))?;
        ack_rx
            .await
            .map_err(|_| BackendError::internal("index commit cancelled"))?
            .map_err(BackendError::internal)
    }

    fn invalidate(&self, tenant: &str, ws: &str) {
        let key = format!("{tenant}::{ws}");
        let mut g = self.generation.entry(key).or_insert(0);
        *g.value_mut() += 1;
        self.stats_cache
            .retain(|k, _| !k.starts_with(&format!("{tenant}::{ws}::")));
        self.negative_cache
            .retain(|k, _| !k.starts_with(&format!("{tenant}::{ws}::")));
        let ws_root_key = self.ws_root_path(tenant, ws).to_string_lossy().to_string();
        let file_prefix = format!("{}/", ws_root_key.trim_end_matches('/'));
        self.line_counts.retain(|k, _| !k.starts_with(&file_prefix));
    }

    fn ws_root_path(&self, tenant: &str, ws: &str) -> PathBuf {
        self.config.file_root.join(format!(
            "t_{}__ws_{}",
            safe_scope_part(tenant),
            safe_scope_part(ws)
        ))
    }

    fn append_or_overwrite(
        &self,
        ws: &Path,
        rel_path: &str,
        content: &str,
        overwrite: bool,
    ) -> Result<(i64, PathBuf), BackendError> {
        let abs = safe_workspace_path(ws, rel_path)?;
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).map_err(|e| BackendError::internal(e.to_string()))?;
        }
        let key = abs.to_string_lossy().to_string();
        if overwrite {
            let tmp = abs.with_extension(format!("md.tmp.{}", Uuid::new_v4().simple()));
            std::fs::write(&tmp, content.as_bytes())
                .map_err(|e| BackendError::internal(format!("write temp: {e}")))?;
            std::fs::rename(&tmp, &abs)
                .map_err(|e| BackendError::internal(format!("rename temp: {e}")))?;
            self.line_counts.insert(
                key,
                LineCacheEntry {
                    len: content.len() as u64,
                    next_line: (content.matches('\n').count() as i64) + 1,
                },
            );
            return Ok((1, abs));
        }
        use std::io::Write;
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).read(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW);
        }
        let mut file = opts
            .open(&abs)
            .map_err(|e| BackendError::internal(format!("open append: {e}")))?;
        let len = file
            .metadata()
            .map_err(|e| BackendError::internal(e.to_string()))?
            .len();
        let start_line = if let Some(c) = self.line_counts.get(&key) {
            if c.len == len {
                c.next_line
            } else {
                count_lines(&mut file, len)
            }
        } else {
            count_lines(&mut file, len)
        };
        let payload = if content.ends_with('\n') {
            content.to_string()
        } else {
            format!("{content}\n")
        };
        file.write_all(payload.as_bytes())
            .map_err(|e| BackendError::internal(format!("append: {e}")))?;
        let new_len = len + payload.len() as u64;
        let added_newlines = payload.matches('\n').count() as i64;
        self.line_counts.insert(
            key,
            LineCacheEntry {
                len: new_len,
                next_line: start_line + added_newlines,
            },
        );
        Ok((start_line, abs))
    }

    #[allow(clippy::too_many_arguments)]
    fn make_entry(
        &self,
        rel_path: &str,
        tier: &str,
        scope: &str,
        content_md: &str,
        mut metadata: Map<String, Value>,
        tenant: &str,
        workspace: &str,
        overwrite: bool,
    ) -> Result<(Value, DocInput), BackendError> {
        let entry_id = metadata
            .get("id")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
        let created_at = metadata
            .get("created_at")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .unwrap_or_else(now_iso);
        metadata.insert("id".into(), Value::String(entry_id.clone()));
        metadata.insert("created_at".into(), Value::String(created_at.clone()));
        metadata.insert("tier".into(), Value::String(tier.to_string()));
        metadata.insert("scope".into(), Value::String(scope.to_string()));
        metadata.insert("tenant_id".into(), Value::String(tenant.to_string()));
        metadata.insert("workspace_id".into(), Value::String(workspace.to_string()));

        let text = format_entry(&metadata, content_md);
        let ws_root = self.ws_root(tenant, workspace)?;
        let (line_start, _abs) = self.append_or_overwrite(&ws_root, rel_path, &text, overwrite)?;
        let _ = rel_path;
        let input = DocInput {
            doc_key: entry_id.clone(),
            path: rel_path.to_string(),
            line: line_start,
            entry_id: Some(entry_id.clone()),
            tier: Some(tier.to_string()),
            scope: Some(scope.to_string()),
            memory_kind: metadata
                .get("memory_kind")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string()),
            created_at: Some(created_at.clone()),
            content: content_md.to_string(),
            metadata,
            vector: None,
        };
        Ok((
            json!({"entry_id": entry_id, "path": rel_path, "created_at": created_at, "line_start": line_start}),
            input,
        ))
    }
}

/// Canonical write normalization: shared `crate::canonical::normalize_write` handles
/// 422 for removed tiers, tolerant salvage, and private-owner resolution. This wrapper
/// adds the per-tier storage metadata (mirrored fields, `id`, `stm_summary`) and body text.
struct PreparedWrite {
    tier: String,
    scope: String,
    content_md: String,
    index_content: String,
    metadata: Map<String, Value>,
    data: Map<String, Value>,
    supersedes: Vec<String>,
    auto_supersede: bool,
    owner: String,
    key: Option<String>,
    relation: Option<(String, String, String)>,
}

fn prepare_write(req: &WriteRequest) -> Result<PreparedWrite, BackendError> {
    let norm = canonical::normalize_write(req)?;
    let tier = norm.tier.clone();
    let mut meta = norm.metadata;
    let mut data = norm.data;

    // Caller-supplied metadata.id must never overwrite another append-only row.
    meta.insert(
        "id".into(),
        Value::String(Uuid::new_v4().simple().to_string()),
    );
    if let Some(task) = req.task_id.as_deref().filter(|s| !s.trim().is_empty()) {
        meta.entry("task_id".to_string())
            .or_insert_with(|| Value::String(task.trim().to_string()));
    }
    if let Some(u) = &req.user_id {
        meta.entry("user_id".to_string())
            .or_insert(Value::String(u.clone()));
    }
    // Caller-supplied legacy `expires_at_s` (epoch seconds) is honored when no canonical
    // `expires_at` ISO was derived by `normalize_write`.
    let caller_expires_s: Option<i64> = req
        .metadata
        .get("expires_at_s")
        .or_else(|| req.data.as_ref().and_then(|d| d.get("expires_at_s")))
        .filter(|v| !v.is_null())
        .and_then(|v| match v {
            Value::Number(n) => n.as_f64().or_else(|| n.as_i64().map(|x| x as f64)),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            _ => None,
        })
        .filter(|f| f.is_finite())
        .map(|f| f.floor() as i64);
    // Mirror every canonical data field into metadata (except entry_id which is `id`).
    canonical::mirror_data_into_metadata(&data, &mut meta);
    let canonical_expires_iso = data
        .get("expires_at")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    match canonical_expires_iso {
        Some(iso) => {
            if let Some((_, ep)) = amf_index::parse_timestamp_value(&json!(iso)) {
                meta.insert("expires_at_s".into(), json!(ep));
            }
        }
        None => {
            if let Some(ep) = caller_expires_s {
                let iso = amf_index::epoch_to_z(ep);
                data.insert("expires_at".into(), Value::String(iso.clone()));
                meta.insert("expires_at".into(), Value::String(iso));
                meta.insert("expires_at_s".into(), json!(ep));
            } else {
                meta.remove("expires_at_s");
            }
        }
    }
    if tier == "stm" {
        meta.insert("user_id".into(), Value::String(norm.owner.clone()));
        // Preserve normalized stm_summary mirror (summary/final_answer/content/turns/...).
        if let Some(ss) = meta.get("stm_summary").cloned().filter(Value::is_object) {
            meta.insert("stm_summary".into(), ss);
        }
    }
    if tier == "preferences" {
        meta.insert("user_id".into(), Value::String(norm.owner.clone()));
    }

    let mut index_content = norm.content.clone();
    let mut relation = None;
    if tier == "semantic" || tier == "stm" {
        if let Some(rel) = data.get("relationship").and_then(Value::as_object) {
            let s = rel.get("subject").and_then(Value::as_str).unwrap_or("");
            let r = rel.get("relation").and_then(Value::as_str).unwrap_or("");
            let o = rel.get("object").and_then(Value::as_str).unwrap_or("");
            if !s.is_empty() && !r.is_empty() && !o.is_empty() {
                relation = Some((s.to_string(), r.to_string(), o.to_string()));
                if tier == "semantic" {
                    index_content = format!("{} {s} {r} {o}", norm.content);
                }
            }
        }
    }

    // Ephemeral write response `data.entry_id` is filled by the caller after `make_entry`.
    if let Some(obj) = data.get_mut("entry_id") {
        *obj = Value::Null;
    }
    // `supersedes` data field: always a string array (falls back to explicit list on non-semantic).
    if !matches!(tier.as_str(), "preferences") {
        let sup: Vec<Value> = norm
            .supersedes
            .iter()
            .map(|s| Value::String(s.clone()))
            .collect();
        data.insert("supersedes".into(), Value::Array(sup));
    }

    Ok(PreparedWrite {
        tier,
        scope: norm.scope,
        content_md: norm.content,
        index_content,
        metadata: meta,
        data,
        supersedes: norm.supersedes,
        auto_supersede: norm.auto_supersede,
        owner: norm.owner,
        key: norm.key,
        relation,
    })
}

fn merge_supersedes_from_data(data: &mut Map<String, Value>, extra_ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = data
        .get("supersedes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for id in extra_ids {
        if !out.contains(id) {
            out.push(id.clone());
        }
    }
    let val: Vec<Value> = out.iter().map(|s| Value::String(s.clone())).collect();
    data.insert("supersedes".into(), Value::Array(val));
    out
}

impl LocalFileBackend {
    fn build_doc_input(
        &self,
        rel_path: &str,
        entry: &ParsedEntry,
        content_override: Option<&str>,
    ) -> DocInput {
        let id = entry
            .metadata
            .get("id")
            .and_then(Value::as_str)
            .map(str::to_string);
        let content = content_override
            .map(str::to_string)
            .unwrap_or_else(|| entry.content.clone());
        DocInput {
            doc_key: match &id {
                Some(i) if !i.is_empty() => format!("{rel_path}:{}", entry.start_line),
                _ => format!("{rel_path}:{}", entry.start_line),
            },
            path: rel_path.to_string(),
            line: entry.start_line,
            entry_id: id,
            tier: entry
                .metadata
                .get("tier")
                .and_then(Value::as_str)
                .map(str::to_string),
            scope: entry
                .metadata
                .get("scope")
                .and_then(Value::as_str)
                .map(str::to_string),
            memory_kind: entry
                .metadata
                .get("memory_kind")
                .and_then(Value::as_str)
                .map(str::to_string),
            created_at: entry
                .metadata
                .get("created_at")
                .and_then(Value::as_str)
                .map(str::to_string),
            content,
            metadata: entry.metadata.clone(),
            vector: None,
        }
    }

    /// Canonical entries on disk (skips legacy `wm/` and `graph/` paths and non-canonical tiers).
    fn canonical_disk_entries(&self, ws_root: &Path) -> Vec<(String, ParsedEntry)> {
        let mut out = Vec::new();
        for file in list_md_files(ws_root) {
            let Ok(rel) = file
                .strip_prefix(ws_root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
            else {
                continue;
            };
            if is_removed_tier_path(&rel) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for entry in iter_entries(&text) {
                let tier = entry
                    .metadata
                    .get("tier")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if !tier.is_empty() && !CANONICAL_TIERS.contains(&tier.as_str()) {
                    continue;
                }
                out.push((rel.clone(), entry));
            }
        }
        out
    }

    /// Authorized inventory. Do not depend on search scores or on a populated vector index.
    pub fn list(&self, request: &Value) -> Result<Value, BackendError> {
        let field = |key: &str| request.get(key).and_then(Value::as_str);
        let (tenant, workspace) = (
            field("tenant_id").unwrap_or(""),
            field("workspace_id").unwrap_or(""),
        );
        require_scope(tenant, workspace)?;
        let root = self.ws_root(tenant, workspace)?;
        let actor = field("actor_user_id").map(str::to_owned);
        let role = field("actor_role");
        let query = field("query").unwrap_or_default().trim().to_lowercase();
        let current = canonical::TimeFilters {
            valid_at: Some((now_iso(), chrono::Utc::now().timestamp())),
            ..Default::default()
        };
        let mut items = Vec::new();
        for (path, entry) in self.canonical_disk_entries(&root) {
            let meta = &entry.metadata;
            let get = |k: &str| meta.get(k).and_then(Value::as_str).unwrap_or_default();
            let tier = get("tier");
            let id = get("id");
            let matches = match field("lifecycle") {
                Some("current") => canonical::metadata_passes_filters(meta, &current),
                Some("archive") => !canonical::metadata_passes_filters(meta, &current),
                _ => true,
            };
            if !matches
                || entry_expired(meta)
                || id.is_empty()
                || field("entry_id").is_some_and(|x| x != id)
                || field("tier").is_some_and(|x| x != tier)
                || ((tier != "semantic" || !path.starts_with("memory/"))
                    && !actor_can_read_private(&actor, role, get("user_id")))
                || (!query.is_empty()
                    && !entry.content.to_lowercase().contains(&query)
                    && !id.to_lowercase().contains(&query))
            {
                continue;
            }
            if let Some(hit) = canonical::normalize_search_hit(&json!({
                "tier":tier, "entry_id":id, "created_at":get("created_at"),
                "path":path, "line":entry.start_line, "metadata":meta, "content":entry.content
            })) {
                items.push(hit);
            }
        }
        items.sort_by(|a, b| {
            (b["created_at"].as_str(), b["entry_id"].as_str())
                .cmp(&(a["created_at"].as_str(), a["entry_id"].as_str()))
        });
        let total = items.len();
        let offset = request["offset"].as_u64().unwrap_or(0) as usize;
        let limit = request["limit"].as_u64().unwrap_or(50).clamp(1, 200) as usize;
        let items: Vec<_> = items.into_iter().skip(offset).take(limit).collect();
        Ok(json!({"items":items,"total":total,"offset":offset}))
    }

    /// Find canonical entries on disk whose `metadata.id` is one of `ids`.
    fn find_entries_by_ids(&self, ws_root: &Path, ids: &[String]) -> Vec<(String, ParsedEntry)> {
        if ids.is_empty() {
            return Vec::new();
        }
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        self.canonical_disk_entries(ws_root)
            .into_iter()
            .filter(|(_, e)| {
                e.metadata
                    .get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| wanted.contains(id))
            })
            .collect()
    }

    /// Rewrite a single canonical Markdown file with updated metadata for some entries.
    /// Preserves line ordering and untouched entries' bodies.
    fn rewrite_file_with_updated_meta(
        rel_path: &str,
        entries: &[(Map<String, Value>, String)],
    ) -> String {
        let mut out = String::new();
        for (meta, body) in entries {
            out.push_str(&format_entry(meta, body));
            out.push('\n');
        }
        let _ = rel_path;
        out
    }

    /// Mark `targets` (rel_path, entry metadata id) as `superseded_by = new_entry_id`.
    /// Returns the actual superseded entry ids.
    async fn mark_superseded(
        &self,
        ws_root: &Path,
        tenant: &str,
        workspace: &str,
        target_ids: &[String],
        new_entry_id: &str,
        replacement: &Map<String, Value>,
    ) -> Result<Vec<String>, BackendError> {
        let mut superseded: Vec<String> = Vec::new();
        if target_ids.is_empty() {
            return Ok(superseded);
        }
        // Find targets on disk (canonical only).
        let wanted: HashSet<&str> = target_ids.iter().map(String::as_str).collect();
        let mut by_file: HashMap<String, Vec<(String, ParsedEntry)>> = HashMap::new();
        for (rel, entry) in self.canonical_disk_entries(ws_root) {
            if let Some(id) = entry.metadata.get("id").and_then(Value::as_str) {
                if wanted.contains(id) {
                    by_file
                        .entry(rel)
                        .or_default()
                        .push((id.to_string(), entry));
                }
            }
        }
        for (rel, _target_entries) in by_file {
            let abs = safe_workspace_path(ws_root, &rel)?;
            let text = read_regular_no_symlink(&abs)?;
            let entries = iter_entries(&text);
            let mut updated_rows: Vec<(Map<String, Value>, String)> = Vec::new();
            let mut changed = false;
            for entry in entries {
                let mut meta = entry.metadata.clone();
                let id = meta.get("id").and_then(Value::as_str).map(str::to_string);
                if let Some(id) = id {
                    if wanted.contains(id.as_str()) {
                        meta.insert(
                            "superseded_by".into(),
                            Value::String(new_entry_id.to_string()),
                        );
                        meta.insert(
                            "superseded_at".into(),
                            replacement
                                .get("recorded_at")
                                .cloned()
                                .unwrap_or_else(|| json!(canonical::now_z())),
                        );
                        meta.insert(
                            "superseded_from".into(),
                            replacement
                                .get("valid_from")
                                .cloned()
                                .unwrap_or(Value::Null),
                        );
                        changed = true;
                        superseded.push(id);
                    }
                }
                updated_rows.push((meta, entry.content));
            }
            if !changed {
                continue;
            }
            let new_text = Self::rewrite_file_with_updated_meta(&rel, &updated_rows);
            replace_markdown(&abs, &new_text)?;
            let key = abs.to_string_lossy().to_string();
            self.line_counts.remove(&key);
            let reparsed = iter_entries(&new_text);
            let docs: Vec<DocInput> = reparsed
                .iter()
                .map(|e| self.build_doc_input(&rel, e, None))
                .collect();
            self.commit_rebuilt_file(tenant, workspace, ws_root, &rel, docs)
                .await;
        }
        Ok(superseded)
    }

    async fn commit_rebuilt_file(
        &self,
        tenant: &str,
        workspace: &str,
        ws_root: &Path,
        rel_path: &str,
        docs: Vec<DocInput>,
    ) {
        let Some(index) = self.index_for_write(ws_root) else {
            return;
        };
        let mut docs = docs;
        for d in docs.iter_mut() {
            d.vector = self.compute_write_embedding(&d.content).await;
        }
        if let Err(e) = self
            .submit_index_commit(&index, vec![rel_path.to_string()], docs.clone())
            .await
        {
            tracing::warn!(error = %e.detail, "supersede index commit failed; applying directly");
            let del = vec![rel_path.to_string()];
            if let Err(e2) = index.apply_batch(&del, &docs) {
                tracing::warn!(error = %e2, "supersede direct index apply failed");
                let _ = index.remove_by_path(rel_path);
                let _ = index.upsert_docs(&docs);
            } else {
                index.apply_memory_batch(&del, &docs);
            }
        }
        let _ = (tenant, workspace);
        // Update pgvector metadata rows when enabled.
        if self.vector_enabled() {
            self.upsert_pgvector_best_effort(tenant, workspace, &docs)
                .await;
        }
    }

    /// Find existing active `semantic` entries eligible for `auto_supersede`.
    fn find_auto_supersede_targets(
        &self,
        ws_root: &Path,
        subject: &str,
        relation: &str,
        object: &str,
    ) -> Vec<String> {
        let mut out = Vec::new();
        for (_, entry) in self.canonical_disk_entries(ws_root) {
            let meta = &entry.metadata;
            if meta.get("tier").and_then(Value::as_str) != Some("semantic") {
                continue;
            }
            if entry_is_superseded(meta) || entry_ttl_expired(meta) {
                continue;
            }
            let Some(rel) = meta.get("relationship").and_then(Value::as_object) else {
                continue;
            };
            let s = rel.get("subject").and_then(Value::as_str).unwrap_or("");
            let r = rel.get("relation").and_then(Value::as_str).unwrap_or("");
            let o = rel.get("object").and_then(Value::as_str).unwrap_or("");
            if s.eq_ignore_ascii_case(subject) && r == relation && !o.eq_ignore_ascii_case(object) {
                if let Some(id) = meta.get("id").and_then(Value::as_str) {
                    if !out.iter().any(|x| x == id) {
                        out.push(id.to_string());
                    }
                }
            }
        }
        out
    }

    async fn write_inner(&self, req: WriteRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        // Pure, synchronous normalization BEFORE the workspace lock: validates tier/target
        // (422 on wm/graph) and salvages fields (422 on unsalvageable / 403 cross-user).
        let mut prepared = prepare_write(&req)?;
        let _guard = self.lock_ws(&req.tenant_id, &req.workspace_id).await;

        let ws_root = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let privileged = canonical::is_privileged_role(req.actor_role.as_deref());
        let actor_user = req
            .actor_user_id
            .as_deref()
            .map(str::trim)
            .unwrap_or("")
            .to_string();

        // ---- Atomic supersedes pre-check (403 BEFORE any mutation) ----
        let explicit_targets = self.find_entries_by_ids(&ws_root, &prepared.supersedes);
        for (_rel, target) in &explicit_targets {
            let target_tier = target
                .metadata
                .get("tier")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            let private = PRIVATE_TIERS.contains(&target_tier.as_str());
            if private && !privileged {
                let owner = target
                    .metadata
                    .get("user_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if owner != actor_user {
                    return Err(BackendError::forbidden("memory user scope denied"));
                }
            }
        }

        if explicit_targets
            .iter()
            .any(|(_, row)| entry_is_superseded(&row.metadata))
        {
            return Err(BackendError::new(
                409,
                "This memory was already revised. Reload the current version.",
            ));
        }
        if let Some(expected) = prepared
            .metadata
            .get("expected_entry_id")
            .and_then(Value::as_str)
        {
            if !explicit_targets
                .iter()
                .any(|(_, row)| row.metadata.get("id").and_then(Value::as_str) == Some(expected))
            {
                return Err(BackendError::new(
                    409,
                    "The version being edited no longer exists",
                ));
            }
        }
        // ---- auto_supersede: single-valued semantic relations only ----
        let mut auto_target_ids: Vec<String> = Vec::new();
        if prepared.tier == "semantic" && prepared.auto_supersede {
            if let Some((subject, relation, object)) = &prepared.relation {
                if canonical::SINGLE_VALUED_RELATIONS.contains(&relation.as_str()) {
                    auto_target_ids =
                        self.find_auto_supersede_targets(&ws_root, subject, relation, object);
                }
            }
        }

        // Union explicit + auto target ids (dedup).
        let mut target_ids: Vec<String> = explicit_targets
            .iter()
            .filter_map(|(_, e)| {
                e.metadata
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .collect();
        for id in auto_target_ids {
            if !target_ids.contains(&id) {
                target_ids.push(id);
            }
        }
        // `supersedes` data field (semantic/stm only) = declared explicit + auto targets.
        let declared_supersedes = if prepared.tier == "preferences" {
            Vec::new()
        } else {
            merge_supersedes_from_data(&mut prepared.data, &target_ids)
        };
        if !declared_supersedes.is_empty() {
            prepared.metadata.insert(
                "supersedes".into(),
                Value::Array(
                    declared_supersedes
                        .iter()
                        .cloned()
                        .map(Value::String)
                        .collect(),
                ),
            );
        }

        let tier = prepared.tier.as_str();
        let scope = prepared.scope.clone();
        let now_iso_s = now_iso();

        let (mut out, mut input) = match tier {
            "preferences" => {
                let key = prepared
                    .key
                    .clone()
                    .ok_or_else(|| BackendError::unprocessable("preferences write requires key"))?;
                let owner = prepared.owner.clone();
                // Preserve first-created created_at / id across upserts.
                let previous = self.find_existing_pref_identity(&ws_root, &owner, &key);
                let get = |k: &str| {
                    previous
                        .as_ref()
                        .and_then(|m| m.get(k))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                };
                let prev_created_at = get("created_at");
                let prev_id = get("id");
                if let Some(expected) = prepared
                    .metadata
                    .get("expected_revision_id")
                    .and_then(Value::as_str)
                {
                    if get("revision_id").or_else(|| prev_id.clone()).as_deref() != Some(expected) {
                        return Err(BackendError::new(
                            409,
                            "Preference changed. Reload before editing.",
                        ));
                    }
                }
                canonical::carry_preference_versions(&mut prepared.metadata, previous.as_ref());
                let created_at = prev_created_at.unwrap_or_else(|| now_iso_s.clone());
                let entry_id = prev_id.unwrap_or_else(|| Uuid::new_v4().simple().to_string());
                prepared
                    .metadata
                    .insert("id".into(), Value::String(entry_id));
                prepared
                    .metadata
                    .insert("created_at".into(), Value::String(created_at.clone()));
                prepared
                    .metadata
                    .insert("recorded_at".into(), Value::String(now_iso_s.clone()));
                prepared
                    .metadata
                    .insert("updated_at".into(), Value::String(now_iso_s.clone()));
                prepared
                    .data
                    .insert("created_at".into(), Value::String(created_at));
                prepared
                    .data
                    .insert("recorded_at".into(), Value::String(now_iso_s.clone()));
                prepared
                    .data
                    .insert("updated_at".into(), Value::String(now_iso_s.clone()));
                let safe_user = safe_pref_path_part(&owner, "_global");
                let safe_key = safe_pref_path_part(&key, "preference");
                let rel_path = format!("preferences/{safe_user}/{safe_key}.md");
                let content_md = prepared.content_md.clone();
                let mut meta = prepared.metadata.clone();
                meta.insert("key".into(), Value::String(key.clone()));
                let entry = self.make_entry(
                    &rel_path,
                    tier,
                    &scope,
                    &content_md,
                    meta,
                    &req.tenant_id,
                    &req.workspace_id,
                    true,
                )?;
                let mut input = entry.1;
                let out = entry.0;
                self.mark_entry_id_in_out(&mut input, &out);
                // Index the preference key alongside the body so searching by key name or value
                // finds the entry (`normalize_search_hit` renders clean `{key}: {value}` snippets).
                input.content = format!("{content_md} {key} {}", key.replace('_', " "));
                // Cleanup matching legacy path so stale legacy values never resurface.
                let legacy_user = legacy_path_part_with_fallback(&owner, "_global");
                let legacy_key = legacy_path_part_with_fallback(&key, "preference");
                let legacy_rel = format!("preferences/{legacy_user}/{legacy_key}.md");
                if legacy_rel != rel_path {
                    self.cleanup_owned_legacy_pref(&ws_root, &legacy_rel, &owner);
                }
                // Preference upsert: replace all rows for this path.
                let Some(index) = self.index_for_write(&ws_root) else {
                    return Err(BackendError::internal("search index unavailable"));
                };
                let mut failed = false;
                if let Err(e) = index.remove_by_path(&rel_path) {
                    tracing::warn!(error = %e, "preference index delete_by_path failed");
                    failed = true;
                }
                if !failed {
                    if let Err(e) = index.upsert_docs(&[input.clone()]) {
                        tracing::warn!(error = %e, "preference index upsert failed");
                        failed = true;
                    }
                }
                if failed {
                    self.indexes.remove(&ws_root.to_string_lossy().to_string());
                } else if self.vector_enabled() {
                    self.upsert_pgvector_best_effort(
                        &req.tenant_id,
                        &req.workspace_id,
                        std::slice::from_ref(&input),
                    )
                    .await;
                }
                (out, input)
            }
            "stm" => {
                let raw_conv = prepared
                    .metadata
                    .get("conversation_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let conv_id = validate_private_id(&raw_conv, "conversation_id")?;
                let owner = prepared.owner.clone();
                let safe_user = safe_pref_path_part(&owner, "_global");
                let mut rel_path = format!(
                    "stm/{}/{}.md",
                    safe_user,
                    safe_path_part(&conv_id, "conversation_id", 48)
                );
                let legacy_rel = format!("stm/{conv_id}.md");
                if let Ok(legacy_abs) = safe_workspace_path(&ws_root, &legacy_rel) {
                    if legacy_abs.is_file() {
                        if let Ok(text) = read_regular_no_symlink(&legacy_abs) {
                            if entries_visible_to_actor_strict(
                                &text,
                                &req.actor_user_id,
                                req.actor_role.as_deref(),
                            ) {
                                rel_path = legacy_rel;
                            }
                        }
                    }
                }
                let content_md = prepared.content_md.clone();
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    tier,
                    &scope,
                    &content_md,
                    prepared.metadata.clone(),
                    &req.tenant_id,
                    &req.workspace_id,
                    false,
                )?;
                input.doc_key = format!("{}::{}", input.doc_key, Uuid::new_v4().simple());
                input.content = prepared.index_content.clone();
                input.vector = self.compute_write_embedding(&prepared.index_content).await;
                self.commit_append_entry(
                    &ws_root,
                    &req.tenant_id,
                    &req.workspace_id,
                    &rel_path,
                    &input,
                )
                .await;
                (out, input)
            }
            "semantic" => {
                let rel_path = format!("memory/{}.md", utc_date());
                let content_md = prepared.content_md.clone();
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    tier,
                    &scope,
                    &content_md,
                    prepared.metadata.clone(),
                    &req.tenant_id,
                    &req.workspace_id,
                    false,
                )?;
                input.doc_key = format!("{}::{}", input.doc_key, Uuid::new_v4().simple());
                input.content = prepared.index_content.clone();
                input.vector = self.compute_write_embedding(&prepared.index_content).await;
                self.commit_append_entry(
                    &ws_root,
                    &req.tenant_id,
                    &req.workspace_id,
                    &rel_path,
                    &input,
                )
                .await;
                (out, input)
            }
            _ => unreachable!(),
        };

        let new_entry_id = out
            .get("entry_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();

        // Mark authorized targets superseded AFTER new entry is persisted.
        let superseded = self
            .mark_superseded(
                &ws_root,
                &req.tenant_id,
                &req.workspace_id,
                &target_ids,
                &new_entry_id,
                &prepared.data,
            )
            .await?;

        // Finalize response `data` with the entry id.
        if let Some(obj) = prepared.data.get_mut("entry_id") {
            *obj = Value::String(new_entry_id.clone());
        }
        // Ensure index metadata `id` present on input (best-effort, already written).
        let _ = &mut input;
        let _ = declared_supersedes;

        if let Some(obj) = out.as_object_mut() {
            obj.insert(
                "superseded".into(),
                Value::Array(superseded.into_iter().map(Value::String).collect()),
            );
            obj.insert("data".into(), Value::Object(prepared.data.clone()));
        }

        self.invalidate(&req.tenant_id, &req.workspace_id);
        Ok(out)
    }

    fn mark_entry_id_in_out(&self, _input: &mut DocInput, _out: &Value) {}

    async fn commit_append_entry(
        &self,
        ws_root: &Path,
        tenant: &str,
        workspace: &str,
        rel_path: &str,
        input: &DocInput,
    ) {
        let _ = rel_path;
        if let Some(index) = self.index_for_write(ws_root) {
            if let Err(e) = self
                .submit_index_commit(&index, vec![], vec![input.clone()])
                .await
            {
                self.indexes.remove(&ws_root.to_string_lossy().to_string());
                tracing::warn!(error = %e.detail, "index update failed; write succeeded but was not indexed");
            } else {
                self.upsert_pgvector_best_effort(tenant, workspace, std::slice::from_ref(input))
                    .await;
            }
        }
    }

    /// Find existing preference row's `(created_at, id)` for `(owner, key)` across hashed + legacy paths.
    fn find_existing_pref_identity(
        &self,
        ws_root: &Path,
        owner: &str,
        key: &str,
    ) -> Option<Map<String, Value>> {
        let candidates = [
            format!(
                "preferences/{}/{}.md",
                safe_pref_path_part(owner, "_global"),
                safe_pref_path_part(key, "preference")
            ),
            format!(
                "preferences/{}/{}.md",
                legacy_path_part_with_fallback(owner, "_global"),
                legacy_path_part_with_fallback(key, "preference")
            ),
        ];
        for rel in candidates {
            let Ok(abs) = safe_workspace_path(ws_root, &rel) else {
                continue;
            };
            let Ok(text) = read_regular_no_symlink(&abs) else {
                continue;
            };
            for entry in iter_entries(&text) {
                let meta = &entry.metadata;
                let meta_owner = meta
                    .get("user_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if meta_owner != owner {
                    continue;
                }
                if meta.get("key").and_then(Value::as_str) != Some(key) {
                    continue;
                }
                return Some(entry.metadata);
            }
        }
        None
    }
}

impl LocalFileBackend {
    async fn search_inner(&self, req: SearchRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        if !(1..=100).contains(&req.top_k) {
            return Err(BackendError::unprocessable(
                "top_k must be between 1 and 100",
            ));
        }
        // Explicit `tiers` containing removed `wm`/`graph` -> 422 before any search.
        let tiers_validated = canonical::validate_search_tiers(&req.tiers)?;
        let time_filters = canonical::TimeFilters::from_search(&req)?;
        let (entity, relation) =
            canonical::validate_entity_relation_filters(&req.entity, &req.relation)?;
        let top_k = req.top_k as usize;
        let started = Instant::now();
        let tiers_eff: Vec<String> = tiers_validated
            .clone()
            .unwrap_or_else(|| CANONICAL_TIERS.iter().map(|t| (*t).to_string()).collect());
        let scopes_clean = clean_filter_list(&req.scopes);
        let kinds_clean = clean_filter_list(&req.memory_kinds);
        let prefixes_clean = clean_path_prefixes(&req.path_prefixes)?;
        if req.query.trim().is_empty() {
            let val = json!({"hits": []});
            self.emit_memory_search_event(
                &req,
                &tiers_validated,
                &scopes_clean,
                &kinds_clean,
                prefixes_clean.as_deref(),
                0,
                0,
                0,
                started.elapsed().as_secs_f64() * 1000.0,
            );
            return Ok(val);
        }
        let ws_root = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let viewer = viewer_for(req.actor_user_id.as_deref(), req.actor_role.as_deref());
        self.maybe_rebuild_stale(&ws_root);
        let index = self.index_for(&ws_root)?;

        let prefixes_ref = prefixes_clean.as_deref();
        let filters = SearchFilters {
            tiers: Some(tiers_eff.as_slice()),
            scopes: scopes_clean.as_deref(),
            memory_kinds: kinds_clean.as_deref(),
            path_prefixes: prefixes_ref,
            viewer_user_id: viewer,
        };

        let negative_key = format!(
            "{}::{}::{}::{}::{}",
            req.tenant_id,
            req.workspace_id,
            req.query,
            top_k,
            serde_json::to_string(&json!({
                "tiers": tiers_eff,
                "scopes": scopes_clean,
                "memory_kinds": kinds_clean,
                "path_prefixes": prefixes_clean,
                "actor_user_id": req.actor_user_id,
                "actor_role": req.actor_role,
                "as_of": req.as_of,
                "valid_at": req.valid_at,
                "include_superseded": req.include_superseded,
                "entity": entity,
                "relation": relation,
                "index_gen": index.memory_generation(),
            }))
            .unwrap_or_default()
        );
        if let Some(entry) = self.negative_cache.get(&negative_key) {
            if entry.value().0.elapsed() < Duration::from_millis(500) {
                amf_metrics::METRICS.inc_cache("negative", true);
                let cached = entry.value().1.clone();
                drop(entry);
                self.emit_memory_search_event(
                    &req,
                    &tiers_validated,
                    &scopes_clean,
                    &kinds_clean,
                    prefixes_clean.as_deref(),
                    0,
                    0,
                    0,
                    started.elapsed().as_secs_f64() * 1000.0,
                );
                return Ok(cached);
            }
        }
        amf_metrics::METRICS.inc_cache("negative", false);

        let query_vec = self.query_embedding(&req.query).await;
        let use_pgvector = vector_backend_is_pgvector() && query_vec.is_some();
        let fetch_k = canonical::overfetch_top_k(req.top_k) as usize;
        let keep_hit = |h: &LocalHit| -> bool {
            if !viewer_check_hit(&h.tier, &h.metadata, viewer) {
                return false;
            }
            if !canonical::metadata_passes_filters(&h.metadata, &time_filters) {
                return false;
            }
            let val = h.to_hit_value();
            canonical::item_matches_entity_relation(&val, &entity, &relation)
        };

        let mut fts_hits = if use_pgvector {
            index.search(&req.query, fetch_k, &filters, None)
        } else {
            index.search(&req.query, fetch_k, &filters, query_vec.as_deref())
        };
        fts_hits.retain(&keep_hit);

        // If empty, try token-level / compact CJK fallback candidates
        if fts_hits.is_empty() {
            for cand in query_fallbacks(&req.query) {
                if cand == req.query {
                    continue;
                }
                let batch = index.search(&cand, fetch_k, &filters, None);
                for h in batch {
                    if !fts_hits
                        .iter()
                        .any(|x: &LocalHit| x.path == h.path && x.entry_id == h.entry_id)
                    {
                        fts_hits.push(h);
                    }
                }
                fts_hits.retain(&keep_hit);
                if fts_hits.len() >= top_k {
                    break;
                }
            }
        }
        fts_hits.truncate(fetch_k);
        let fts_hit_count = fts_hits.len().min(top_k);

        let mut vector_hit_count = 0usize;
        let mut merged_hits = fts_hits.clone();
        if self.vector_enabled() && use_pgvector {
            if let Some(qv) = query_vec.as_deref() {
                if let Some(pg) =
                    pgvector::PgVectorIndex::from_env(&req.tenant_id, &req.workspace_id)
                {
                    let anon_viewer = viewer.map(|opt| opt.unwrap_or(""));
                    match pg
                        .search(
                            qv,
                            fetch_k,
                            Some(tiers_eff.as_slice()),
                            scopes_clean.as_deref(),
                            kinds_clean.as_deref(),
                            prefixes_clean.as_deref(),
                            anon_viewer,
                        )
                        .await
                    {
                        Ok(vhits) => {
                            let mut vhits: Vec<LocalHit> = vhits
                                .into_iter()
                                .map(|h| h.to_local_hit())
                                .filter(|h| keep_hit(h))
                                .collect();
                            vhits.truncate(fetch_k);
                            vector_hit_count = vhits.len().min(top_k);
                            merged_hits = rrf_merge_hits(&fts_hits, &vhits, fetch_k);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "vector search failed; using FTS results only");
                        }
                    }
                }
            }
        }

        // Final pass: viewer/lifecycle/entity filters, dedupe, canonical normalization, top_k.
        let mut seen = HashSet::new();
        let mut final_hits: Vec<Value> = Vec::new();
        for h in merged_hits {
            if !keep_hit(&h) {
                continue;
            }
            let k = (
                h.path.clone(),
                h.line,
                h.entry_id.clone().unwrap_or_default(),
            );
            if !seen.insert(k) {
                continue;
            }
            let raw = h.to_hit_value();
            let Some(mut normalized) = canonical::normalize_search_hit(&raw) else {
                continue;
            };
            // Guarantee outer entry_id / created_at come from the stored hit.
            if let Some(obj) = normalized.as_object_mut() {
                obj.entry("entry_id".to_string())
                    .or_insert_with(|| raw.get("entry_id").cloned().unwrap_or(Value::Null));
                obj.entry("created_at".to_string())
                    .or_insert_with(|| raw.get("created_at").cloned().unwrap_or(Value::Null));
            }
            if let Some(meta) = normalized["metadata"].as_object_mut() {
                meta.remove("_versions");
            }
            final_hits.push(normalized);
            if final_hits.len() >= top_k {
                break;
            }
        }

        let val = json!({"hits": final_hits});
        if final_hits.is_empty() {
            self.negative_cache
                .insert(negative_key, (Instant::now(), val.clone()));
        }
        self.emit_memory_search_event(
            &req,
            &tiers_validated,
            &scopes_clean,
            &kinds_clean,
            prefixes_clean.as_deref(),
            fts_hit_count,
            vector_hit_count,
            final_hits_count(&val),
            started.elapsed().as_secs_f64() * 1000.0,
        );
        Ok(val)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_memory_search_event(
        &self,
        req: &SearchRequest,
        tiers: &Option<Vec<String>>,
        scopes: &Option<Vec<String>>,
        memory_kinds: &Option<Vec<String>>,
        path_prefixes: Option<&[String]>,
        fts_hit_count: usize,
        vector_hit_count: usize,
        result_hit_count: usize,
        duration_ms: f64,
    ) {
        let line = format_memory_search_event(
            &req.tenant_id,
            &req.workspace_id,
            &req.query,
            req.top_k,
            tiers.as_deref(),
            scopes.as_deref(),
            memory_kinds.as_deref(),
            path_prefixes,
            req.actor_user_id.as_deref(),
            req.actor_role.as_deref(),
            fts_hit_count,
            vector_hit_count,
            result_hit_count,
            duration_ms,
        );
        tracing::info!(
            target: "agent_memory_service.backends.file_first",
            "{}",
            line
        );
    }

    async fn read_inner(&self, req: ReadRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let tier = canonical::assert_supported_tier(&req.tier)?;
        let time_filters = canonical::TimeFilters::from_read(&req)?;
        let ws = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let requested_user = req
            .user_id
            .as_deref()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());

        match tier.as_str() {
            "stm" => {
                let raw_conv = req.conversation_id.as_deref().unwrap_or("");
                if raw_conv.trim().is_empty() {
                    return Err(BackendError::unprocessable(
                        "stm read requires conversation_id",
                    ));
                }
                let conv_id = validate_private_id(raw_conv, "conversation_id")?;
                let owner = canonical::resolve_private_owner(
                    &req.actor_user_id,
                    req.actor_role.as_deref(),
                    requested_user.as_deref(),
                    false,
                )?;
                let last_k = req
                    .limit
                    .filter(|v| *v != 0)
                    .or_else(|| req.top_k.filter(|v| *v != 0))
                    .unwrap_or(15)
                    .max(1) as usize;
                let mut candidate_rels = Vec::new();
                if !owner.is_empty() {
                    candidate_rels.push(format!(
                        "stm/{}/{}.md",
                        safe_pref_path_part(&owner, "_global"),
                        safe_path_part(&conv_id, "conversation_id", 48)
                    ));
                }
                candidate_rels.push(format!("stm/{conv_id}.md"));
                let mut items = Vec::new();
                for rel in candidate_rels {
                    let Ok(abs) = safe_workspace_path(&ws, &rel) else {
                        continue;
                    };
                    if let Ok(text) = std::fs::read_to_string(abs) {
                        for entry in iter_entries(&text) {
                            let meta_tier = entry
                                .metadata
                                .get("tier")
                                .and_then(Value::as_str)
                                .unwrap_or("stm")
                                .to_ascii_lowercase();
                            if meta_tier != "stm" {
                                continue;
                            }
                            let meta_owner = entry
                                .metadata
                                .get("user_id")
                                .map(value_as_python_str)
                                .unwrap_or_default()
                                .trim()
                                .to_string();
                            if (!owner.is_empty() && meta_owner != owner)
                                || !actor_can_read_private(
                                    &req.actor_user_id,
                                    req.actor_role.as_deref(),
                                    &meta_owner,
                                )
                            {
                                continue;
                            }
                            if !canonical::metadata_passes_filters(&entry.metadata, &time_filters) {
                                continue;
                            }
                            let entry_id = entry.metadata.get("id").cloned().unwrap_or(Value::Null);
                            let view = json!({
                                "metadata": entry.metadata,
                                "content": entry.content,
                                "entry_id": entry_id,
                            });
                            items.push(canonical::stm_read_item_normalized(&view));
                        }
                        if !items.is_empty() {
                            break;
                        }
                    }
                }
                // Chronological order oldest -> newest.
                sort_stm_items_chronological(&mut items);
                let items = canonical::apply_exclude_recent_turns(items, req.exclude_recent_turns);
                let start = items.len().saturating_sub(last_k);
                let mut tail = items;
                Ok(Value::Array(tail.split_off(start)))
            }
            "preferences" => {
                let user_id = canonical::resolve_private_owner(
                    &req.actor_user_id,
                    req.actor_role.as_deref(),
                    requested_user.as_deref(),
                    false,
                )?;
                let key = normalize_pref_key(req.key.as_deref().unwrap_or(""));
                if !key.is_empty() {
                    if user_id.is_empty() {
                        return Ok(Value::Null);
                    }
                    let candidates = [
                        format!(
                            "preferences/{}/{}.md",
                            safe_pref_path_part(&user_id, "_global"),
                            safe_pref_path_part(&key, "preference")
                        ),
                        format!(
                            "preferences/{}/{}.md",
                            legacy_path_part_with_fallback(&user_id, "_global"),
                            legacy_path_part_with_fallback(&key, "preference")
                        ),
                    ];
                    for rel in candidates {
                        let Ok(abs) = safe_workspace_path(&ws, &rel) else {
                            continue;
                        };
                        if let Ok(text) = std::fs::read_to_string(abs) {
                            let mut best: Option<Value> = None;
                            let mut found = false;
                            for entry in iter_entries(&text) {
                                let meta = entry.metadata;
                                let owner = meta
                                    .get("user_id")
                                    .map(value_as_python_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string();
                                if owner != user_id
                                    || !actor_can_read_private(
                                        &req.actor_user_id,
                                        req.actor_role.as_deref(),
                                        &owner,
                                    )
                                {
                                    continue;
                                }
                                if meta.get("tier").and_then(|v| v.as_str()) != Some("preferences")
                                {
                                    continue;
                                }
                                if meta.get("key").and_then(|v| v.as_str()) != Some(key.as_str()) {
                                    continue;
                                }
                                let Some(meta) = canonical::preference_at(&meta, &time_filters)
                                else {
                                    continue;
                                };
                                best = Some(meta.get("value").cloned().unwrap_or(Value::Null));
                                found = true;
                            }
                            if found {
                                return Ok(best.unwrap_or(Value::Null));
                            }
                        }
                    }
                    return Ok(Value::Null);
                }
                let cap = req.limit.filter(|v| *v != 0).unwrap_or(50).max(1) as usize;
                let pref_root = ws.join("preferences");
                let roots: Vec<PathBuf> = if !user_id.is_empty() {
                    vec![
                        pref_root.join(safe_pref_path_part(&user_id, "_global")),
                        pref_root.join(legacy_path_part_with_fallback(&user_id, "_global")),
                    ]
                } else if is_privileged(&req.actor_user_id, req.actor_role.as_deref()) {
                    vec![pref_root]
                } else {
                    return Ok(json!({}));
                };
                let include_provenance =
                    req.extra.get("include_provenance").and_then(Value::as_bool) == Some(true);
                let mut latest: Vec<(String, Value)> = Vec::new();
                for root in roots {
                    if !root.exists() {
                        continue;
                    }
                    let mut files = list_md_files(&root);
                    files.sort_by(|a, b| {
                        let ra = a.strip_prefix(&root).unwrap_or(a);
                        let rb = b.strip_prefix(&root).unwrap_or(b);
                        path_components_cmp(ra, rb)
                    });
                    for p in files {
                        if let Ok(text) = std::fs::read_to_string(&p) {
                            for entry in iter_entries(&text) {
                                let meta = entry.metadata;
                                if meta.get("tier").and_then(|v| v.as_str()) != Some("preferences")
                                {
                                    continue;
                                }
                                let meta_owner = meta
                                    .get("user_id")
                                    .map(value_as_python_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string();
                                if !user_id.is_empty() {
                                    if meta_owner != user_id {
                                        continue;
                                    }
                                } else if meta_owner.is_empty()
                                    || !actor_can_read_private(
                                        &req.actor_user_id,
                                        req.actor_role.as_deref(),
                                        &meta_owner,
                                    )
                                {
                                    continue;
                                }
                                let Some(selected) = canonical::preference_at(&meta, &time_filters)
                                else {
                                    continue;
                                };
                                let k = meta
                                    .get("key")
                                    .map(value_as_python_str)
                                    .unwrap_or_default()
                                    .trim()
                                    .to_string();
                                if !k.is_empty() {
                                    let mut val =
                                        selected.get("value").cloned().unwrap_or(Value::Null);
                                    if include_provenance {
                                        val = json!({"entry_id":meta.get("id"),"key":k,"value":val,
                                            "revision_id":selected.get("revision_id"),"recorded_at":selected.get("recorded_at"),
                                            "valid_from":selected.get("valid_from"),"valid_until":selected.get("valid_until")});
                                    }
                                    if let Some(existing) =
                                        latest.iter_mut().find(|(ek, _)| *ek == k)
                                    {
                                        existing.1 = val;
                                    } else {
                                        latest.push((k, val));
                                    }
                                }
                            }
                        }
                    }
                }
                if latest.len() > cap {
                    latest = latest.split_off(latest.len() - cap);
                }
                if include_provenance {
                    return Ok(Value::Array(
                        latest.into_iter().map(|(_, row)| row).collect(),
                    ));
                }
                let mut out = Map::new();
                for (k, v) in latest {
                    out.insert(k, v);
                }
                Ok(Value::Object(out))
            }
            "semantic" => Err(BackendError::unprocessable(
                "semantic memories are read through search",
            )),
            _ => Err(BackendError::unprocessable(format!(
                "Unsupported tier: {tier}"
            ))),
        }
    }

    fn get_inner(&self, req: GetRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let ws = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let rel = req.path.trim().trim_start_matches('/').replace('\\', "/");
        if is_removed_tier_path(&rel) {
            return Err(BackendError::not_found("Not found"));
        }
        let abs = safe_workspace_path(&ws, &rel)?;
        let text = read_regular_no_symlink(&abs)?;
        let tier = rel.split('/').next().unwrap_or("").to_lowercase();
        let entries = iter_entries(&text);
        if !entries_visible_to_actor(
            &entries,
            &tier,
            &req.actor_user_id,
            req.actor_role.as_deref(),
        ) {
            return Err(BackendError::forbidden("memory user scope denied"));
        }
        // Filter out any non-canonical (legacy wm/graph) entries inside canonical files.
        let canonical_idx: Vec<usize> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| {
                let t = e
                    .metadata
                    .get("tier")
                    .and_then(Value::as_str)
                    .map(|s| s.to_ascii_lowercase());
                match t.as_deref() {
                    Some(t) if !t.is_empty() => CANONICAL_TIERS.contains(&t),
                    _ => true,
                }
            })
            .map(|(i, _)| i)
            .collect();
        if canonical_idx.is_empty() {
            return Err(BackendError::not_found("Not found"));
        }
        let filtered_text = if canonical_idx.len() == entries.len() {
            None
        } else {
            let mut rebuilt = String::new();
            for i in canonical_idx {
                rebuilt.push_str(&format_entry(&entries[i].metadata, &entries[i].content));
            }
            Some(rebuilt)
        };
        let text_for_out = filtered_text.as_deref().unwrap_or(&text);
        let out_text = if req.start_line.is_some() || req.max_lines.is_some() {
            let s = req.start_line.unwrap_or(1);
            let m = req.max_lines.unwrap_or(200);
            if s <= 0 || m <= 0 {
                return Err(BackendError::unprocessable("Invalid start_line/max_lines"));
            }
            let lines: Vec<&str> = text_for_out.lines().collect();
            let start = (s - 1).max(0) as usize;
            let end = start.saturating_add(m as usize);
            if start >= lines.len() {
                String::new()
            } else {
                lines[start..end.min(lines.len())].join("\n")
            }
        } else {
            text_for_out.to_string()
        };
        Ok(json!({"path": req.path, "content": out_text}))
    }

    fn index_for_write(&self, ws_root: &Path) -> Option<Arc<WorkspaceIndex>> {
        match self.index_for(ws_root) {
            Ok(idx) => Some(idx),
            Err(e) => {
                tracing::warn!(
                    workspace = %ws_root.display(),
                    error = %e.detail,
                    "index init failed; write succeeded but was not indexed"
                );
                None
            }
        }
    }

    fn cleanup_owned_legacy_pref(&self, ws_root: &Path, legacy_rel: &str, user_id: &str) {
        let Ok(abs) = safe_workspace_path(ws_root, legacy_rel) else {
            return;
        };
        if !abs.is_file() {
            return;
        }
        let Ok(text) = read_regular_no_symlink(&abs) else {
            return;
        };
        let entries = iter_entries(&text);
        if entries.is_empty() {
            return;
        }
        let all_owned = entries.iter().all(|e| {
            let owner = e
                .metadata
                .get("user_id")
                .map(value_as_python_str)
                .unwrap_or_default();
            owner.trim() == user_id
        });
        if all_owned {
            if let Err(e) = std::fs::remove_file(&abs) {
                tracing::debug!(error = %e, "legacy preference unlink failed");
                return;
            }
            self.line_counts.remove(&abs.to_string_lossy().to_string());
            if let Some(index) = self.index_for_write(ws_root) {
                let _ = index.remove_by_path(legacy_rel);
            }
            self.invalidate_path(ws_root);
        }
    }

    async fn compute_write_embedding(&self, content: &str) -> Option<Vec<f32>> {
        if self.vector_enabled() && azure_embedding_provider() {
            match azure_embed_texts(&[content]).await {
                Ok(mut vecs) if !vecs.is_empty() => return Some(vecs.remove(0)),
                Ok(_) => {
                    tracing::warn!(
                        "azure embedding returned no vectors; skipping vector for write"
                    );
                    return None;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "azure embedding failed; skipping vector for write");
                    return None;
                }
            }
        }
        if !self.vector_enabled() {
            return None;
        }
        let emb = &self.embedder;
        match tokio::time::timeout(Duration::from_millis(2400), emb.embed(content)).await {
            Ok(Ok(vec)) => Some(vec),
            _ => None,
        }
    }

    async fn upsert_pgvector_best_effort(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        inputs: &[DocInput],
    ) {
        let Some(pg) = pgvector::PgVectorIndex::from_env(tenant_id, workspace_id) else {
            return;
        };
        if !self.vector_enabled() {
            return;
        }
        let mut rows = Vec::new();
        for input in inputs {
            let Some(vec) = input.vector.clone() else {
                continue;
            };
            if vec.len() != pg.config.dim {
                tracing::debug!(
                    got = vec.len(),
                    expected = pg.config.dim,
                    "skipping pgvector upsert on dimension mismatch"
                );
                continue;
            }
            rows.push(pgvector::PgVectorRow {
                path: input.path.clone(),
                entry_id: input.entry_id.clone(),
                tier: input.tier.clone(),
                scope: input.scope.clone(),
                memory_kind: input.memory_kind.clone(),
                created_at: input.created_at.clone(),
                line_start: input.line,
                content: input.content.chars().take(2000).collect(),
                metadata: input.metadata.clone(),
                embedding: vec,
            });
        }
        if rows.is_empty() {
            return;
        }
        if let Err(e) = pg.upsert_chunks(&rows).await {
            tracing::warn!(error = %e, "pgvector upsert failed; continuing");
        }
    }
}

fn final_hits_count(val: &Value) -> usize {
    val.get("hits")
        .and_then(Value::as_array)
        .map(|a| a.len())
        .unwrap_or(0)
}

fn is_removed_tier_path(rel: &str) -> bool {
    let first = rel.trim_start_matches('/').split('/').next().unwrap_or("");
    let lc = first.to_ascii_lowercase();
    lc == "wm" || lc == "graph"
}

fn sort_stm_items_chronological(items: &mut [Value]) {
    items.sort_by(|a, b| {
        let af = a.get("covers_from_turn").and_then(Value::as_i64);
        let bf = b.get("covers_from_turn").and_then(Value::as_i64);
        let k = |v: &Value, f: &str| v.get(f).and_then(Value::as_str).unwrap_or("").to_string();
        (
            af.is_none(),
            af.unwrap_or(0),
            k(a, "recorded_at"),
            k(a, "created_at"),
        )
            .cmp(&(
                bf.is_none(),
                bf.unwrap_or(0),
                k(b, "recorded_at"),
                k(b, "created_at"),
            ))
    });
}

fn q_extra_str(q: &RetrieveQuery, key: &str) -> Option<String> {
    q.extra
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn q_extra_i64(q: &RetrieveQuery, key: &str) -> Option<i64> {
    q.extra.get(key).and_then(Value::as_i64)
}

fn q_extra_value(q: &RetrieveQuery, key: &str) -> Option<Value> {
    q.extra.get(key).filter(|v| !v.is_null()).cloned()
}

fn q_extra_bool(q: &RetrieveQuery, key: &str) -> Option<bool> {
    q.extra.get(key).and_then(Value::as_bool)
}

fn build_read_body_for_query(req: &RetrieveRequest, q: &RetrieveQuery) -> ReadRequest {
    let q_actor = q
        .extra
        .get("actor_user_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let q_role = q
        .extra
        .get("actor_role")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let eff_actor = req.actor_user_id.clone().or(q_actor);
    let eff_role = req
        .actor_role
        .clone()
        .or(q_role)
        .or_else(|| eff_actor.as_ref().map(|_| "user".to_string()));
    ReadRequest {
        tenant_id: req.tenant_id.clone(),
        workspace_id: req.workspace_id.clone(),
        tier: q.tier.clone().unwrap_or_else(|| "semantic".into()),
        conversation_id: q.conversation_id.clone(),
        task_id: q.task_id.clone(),
        user_id: q.user_id.clone(),
        key: q.key.clone(),
        query: q.query.clone(),
        limit: q.limit,
        top_k: q.top_k,
        scopes: q.scopes.clone(),
        exclude_recent_turns: q
            .exclude_recent_turns
            .or_else(|| q_extra_i64(q, "exclude_recent_turns")),
        as_of: q.as_of.clone().or_else(|| q_extra_value(q, "as_of")),
        valid_at: q.valid_at.clone().or_else(|| q_extra_value(q, "valid_at")),
        include_superseded: q
            .include_superseded
            .or_else(|| q_extra_bool(q, "include_superseded"))
            .unwrap_or(false),
        actor_user_id: eff_actor,
        actor_role: eff_role,
        extra: q
            .extra
            .get("include_provenance")
            .map(|v| ("include_provenance".into(), v.clone()))
            .into_iter()
            .collect(),
    }
}

fn build_search_body_for_query(req: &RetrieveRequest, q: &RetrieveQuery) -> SearchRequest {
    let q_actor = q
        .extra
        .get("actor_user_id")
        .and_then(Value::as_str)
        .map(str::to_string);
    let q_role = q
        .extra
        .get("actor_role")
        .and_then(Value::as_str)
        .map(str::to_string);
    let eff_actor = req.actor_user_id.clone().or(q_actor);
    let eff_role = req.actor_role.clone().or(q_role);
    let tiers = q.tiers.clone().or_else(|| q.tier.clone().map(|t| vec![t]));
    let mut extra = Map::new();
    if let Some(v) = q_extra_value(q, "as_of") {
        if q.as_of.is_none() {
            extra.insert("as_of".into(), v);
        }
    }
    if let Some(v) = q_extra_value(q, "valid_at") {
        if q.valid_at.is_none() {
            extra.insert("valid_at".into(), v);
        }
    }
    SearchRequest {
        tenant_id: req.tenant_id.clone(),
        workspace_id: req.workspace_id.clone(),
        query: q.query.clone().unwrap_or_default(),
        top_k: q.top_k.unwrap_or(5).max(1),
        tiers,
        scopes: q.scopes.clone(),
        memory_kinds: q.memory_kinds.clone(),
        path_prefixes: q.path_prefixes.clone(),
        as_of: q.as_of.clone().or_else(|| q_extra_value(q, "as_of")),
        valid_at: q.valid_at.clone().or_else(|| q_extra_value(q, "valid_at")),
        include_superseded: q
            .include_superseded
            .or_else(|| q_extra_bool(q, "include_superseded"))
            .unwrap_or(false),
        entity: q.entity.clone().or_else(|| q_extra_str(q, "entity")),
        relation: q.relation.clone().or_else(|| q_extra_str(q, "relation")),
        actor_user_id: eff_actor,
        actor_role: eff_role,
        extra,
    }
}

#[async_trait::async_trait]
impl MemoryBackend for LocalFileBackend {
    fn name(&self) -> &str {
        "file_first"
    }

    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        self.write_inner(req).await
    }

    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError> {
        self.search_inner(req).await
    }

    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError> {
        self.read_inner(req).await
    }

    async fn get(&self, req: GetRequest) -> Result<Value, BackendError> {
        self.get_inner(req)
    }

    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        req.validate_selector()?;
        let _guard = self.lock_ws(&req.tenant_id, &req.workspace_id).await;
        let ws = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let mut rel = req.path.trim().trim_start_matches('/').replace('\\', "/");
        let entry_id_filter = req
            .entry_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if rel.is_empty() {
            let id = entry_id_filter.unwrap();
            let from_index = self
                .index_for(&ws)
                .ok()
                .and_then(|index| index.path_for_entry_id(id));
            rel = from_index
                .filter(|p| {
                    !is_removed_tier_path(p)
                        && safe_workspace_path(&ws, p)
                            .map(|abs| {
                                if !abs.exists() {
                                    return false;
                                }
                                std::fs::read_to_string(&abs)
                                    .ok()
                                    .map(|t| {
                                        iter_entries(&t).iter().any(|e| {
                                            e.metadata.get("id").and_then(|v| v.as_str())
                                                == Some(id)
                                        })
                                    })
                                    .unwrap_or(false)
                            })
                            .unwrap_or(false)
                })
                .or_else(|| {
                    for file in list_md_files(&ws) {
                        let Ok(r) = file.strip_prefix(&ws) else {
                            continue;
                        };
                        let rel_candidate = r.to_string_lossy().replace('\\', "/");
                        if is_removed_tier_path(&rel_candidate) {
                            continue;
                        }
                        let Ok(text) = std::fs::read_to_string(&file) else {
                            continue;
                        };
                        if iter_entries(&text)
                            .iter()
                            .any(|e| e.metadata.get("id").and_then(|v| v.as_str()) == Some(id))
                        {
                            return Some(rel_candidate);
                        }
                    }
                    None
                })
                .ok_or_else(|| BackendError::not_found("Not found"))?;
        }
        let abs = safe_workspace_path(&ws, &rel)?;
        if !abs.exists() {
            return Err(BackendError::not_found("Not found"));
        }
        let text = read_regular_no_symlink(&abs)?;
        let entries = iter_entries(&text);
        let privileged = is_privileged(&req.actor_user_id, req.actor_role.as_deref());
        let tier = rel.split('/').next().unwrap_or("").to_lowercase();
        if !privileged
            && !entries_visible_to_actor(
                &entries,
                &tier,
                &req.actor_user_id,
                req.actor_role.as_deref(),
            )
        {
            return Err(BackendError::forbidden("memory user scope denied"));
        }
        if req.key.is_none() && req.entry_id.is_none() {
            std::fs::remove_file(&abs).map_err(|e| BackendError::internal(e.to_string()))?;
            if let Ok(index) = self.index_for(&ws) {
                if let Err(e) = index.remove_by_path(&rel) {
                    self.indexes.remove(&ws.to_string_lossy().to_string());
                    tracing::warn!(error = %e, "delete index remove_by_path failed");
                }
            }
            if let Some(pg) = pgvector::PgVectorIndex::from_env(&req.tenant_id, &req.workspace_id) {
                if let Err(e) = pg.delete_by_path(&rel).await {
                    tracing::warn!(error = %e, "pgvector delete_by_path failed");
                }
            }
        } else {
            let mut keep = Vec::new();
            let mut removed_any = false;
            for e in &entries {
                let key_match = match req.key.as_deref() {
                    Some(k) => e.metadata.get("key").and_then(|v| v.as_str()) == Some(k),
                    None => false,
                };
                let id_match = match req.entry_id.as_deref() {
                    Some(id) => e.metadata.get("id").and_then(|v| v.as_str()) == Some(id),
                    None => false,
                };
                let should_remove = match (req.key.is_some(), req.entry_id.is_some()) {
                    (true, true) => key_match && id_match,
                    (true, false) => key_match,
                    (false, true) => id_match,
                    (false, false) => true,
                };
                if should_remove {
                    removed_any = true;
                    continue;
                }
                keep.push(format_entry(&e.metadata, &e.content));
            }
            if !removed_any {
                return Err(BackendError::not_found("Not found"));
            }
            if keep.is_empty() {
                let _ = std::fs::remove_file(&abs);
                if let Ok(index) = self.index_for(&ws) {
                    let _ = index.remove_by_path(&rel);
                }
                if let Some(pg) =
                    pgvector::PgVectorIndex::from_env(&req.tenant_id, &req.workspace_id)
                {
                    let _ = pg.delete_by_path(&rel).await;
                }
            } else {
                let joined = keep.join("\n");
                std::fs::write(&abs, joined.as_bytes())
                    .map_err(|e| BackendError::internal(e.to_string()))?;
                self.line_counts.remove(&abs.to_string_lossy().to_string());
                let mut docs = Vec::new();
                for entry in iter_entries(&joined) {
                    let mut input = self.build_doc_input(&rel, &entry, None);
                    input.doc_key = format!("{rel}:{}", entry.start_line);
                    input.vector = self.compute_write_embedding(&input.content).await;
                    docs.push(input);
                }
                if let Ok(index) = self.index_for(&ws) {
                    if let Err(e) = self
                        .submit_index_commit(&index, vec![rel.clone()], docs.clone())
                        .await
                    {
                        tracing::warn!(error = %e.detail, "partial delete index commit failed; applying directly");
                        if let Err(e2) = index.apply_batch(&[rel.clone()], &docs) {
                            tracing::warn!(error = %e2, "partial delete direct index apply failed");
                            let _ = index.remove_by_path(&rel);
                            let _ = index.upsert_docs(&docs);
                        } else {
                            index.apply_memory_batch(&[rel.clone()], &docs);
                        }
                    }
                }
            }
        }
        self.invalidate(&req.tenant_id, &req.workspace_id);
        self.invalidate_path(&ws);
        Ok(json!({"deleted": true, "path": rel}))
    }

    async fn stats(&self, tenant_id: &str, workspace_id: &str) -> Result<Value, BackendError> {
        require_scope(tenant_id, workspace_id)?;
        let key = format!("{tenant_id}::{workspace_id}");
        let gen = self.generation.get(&key).map(|g| *g.value()).unwrap_or(0);
        if let Some(cached) = self.stats_cache.get(&format!("{key}::{gen}")) {
            let mut val = cached.value().1.clone();
            let ws = self.ws_root(tenant_id, workspace_id)?;
            let index_path = ws.join(".index/index.sqlite");
            let stale = self
                .indexes
                .get(&ws.to_string_lossy().to_string())
                .map(|idx| idx.index_is_stale(&ws))
                .unwrap_or_else(|| amf_index::index_is_stale(&ws, &index_path));
            if let Some(obj) = val.get_mut("file_first").and_then(Value::as_object_mut) {
                if let Some(idx_obj) = obj.get_mut("index").and_then(Value::as_object_mut) {
                    idx_obj.insert("stale".into(), Value::Bool(stale));
                }
            }
            return Ok(val);
        }
        let ws = self.ws_root(tenant_id, workspace_id)?;
        let all_files: Vec<PathBuf> = list_md_files(&ws)
            .into_iter()
            .filter(|p| {
                p.strip_prefix(&ws)
                    .map(|r| !is_removed_tier_path(&r.to_string_lossy().replace('\\', "/")))
                    .unwrap_or(false)
            })
            .collect();
        let size_of = |files: &[PathBuf]| -> u64 {
            files
                .iter()
                .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
                .sum()
        };
        let count_canonical_entries = |files: &[PathBuf], tier: &str| -> usize {
            files
                .iter()
                .filter_map(|p| std::fs::read_to_string(p).ok())
                .map(|t| {
                    iter_entries(&t)
                        .iter()
                        .filter(|e| e.metadata.get("tier").and_then(Value::as_str) == Some(tier))
                        .count()
                })
                .sum()
        };
        let stm: Vec<_> = all_files
            .iter()
            .filter(|p| p.starts_with(ws.join("stm")))
            .cloned()
            .collect();
        let prefs: Vec<_> = all_files
            .iter()
            .filter(|p| p.starts_with(ws.join("preferences")))
            .cloned()
            .collect();
        let daily: Vec<_> = all_files
            .iter()
            .filter(|p| p.starts_with(ws.join("memory")))
            .cloned()
            .collect();
        let pref_count = count_canonical_entries(&prefs, "preferences");
        let sem_count = count_canonical_entries(&daily, "semantic");
        let stm_count = count_canonical_entries(&stm, "stm");
        let pref_size = size_of(&prefs);
        let sem_size = size_of(&daily);
        let stm_size = size_of(&stm);
        let index_path = ws.join(".index/index.sqlite");
        let index_mtime = |p: &Path| -> Option<f64> {
            std::fs::metadata(p)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs_f64())
        };
        let mtime = index_mtime(&index_path);
        let stale = self
            .indexes
            .get(&ws.to_string_lossy().to_string())
            .map(|idx| idx.index_is_stale(&ws))
            .unwrap_or_else(|| amf_index::index_is_stale(&ws, &index_path));
        let val = json!({
            "preferences": {"count": pref_count, "size_bytes": pref_size},
            "semantic": {"count": sem_count, "size_bytes": sem_size},
            "stm": {"count": stm_count, "size_bytes": stm_size},
            "ltm": {"count": pref_count + sem_count, "size_bytes": pref_size + sem_size},
            "entries": pref_count + sem_count + stm_count,
            "file_first": {
                "files": all_files.len(), "size_bytes": size_of(&all_files), "root": ws.to_string_lossy(),
                "index": {"path": index_path.to_string_lossy(), "mtime_s": mtime, "stale": stale}
            }
        });
        self.stats_cache
            .insert(format!("{key}::{gen}"), (gen, val.clone()));
        Ok(val)
    }

    async fn rebuild_index(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Result<Value, BackendError> {
        require_scope(tenant_id, workspace_id)?;
        if !env_flag("AGENT_MEMORY_INDEX_REBUILD_ENABLED") {
            return Err(BackendError::forbidden("Index rebuild disabled"));
        }
        let _guard = self.lock_ws(tenant_id, workspace_id).await;
        let ws = self.ws_root(tenant_id, workspace_id)?;
        // A stale cached handle with a corrupt on-disk SQLite cannot rebuild
        // cleanly via `rebuild_from_files` (which preserves vectors); replace it.
        if !sqlite_file_is_valid(&ws.join(".index").join("index.sqlite")) {
            let idx = self.rebuild_from_markdown_clean(&ws).map_err(|e| {
                BackendError::unavailable(format!("Search index error: {}", e.detail))
            })?;
            self.invalidate(tenant_id, workspace_id);
            self.invalidate_path(&ws);
            let count = idx.indexed_count();
            return Ok(json!({"status": "success", "indexed_entries": count}));
        }
        let count = self
            .index_for(&ws)?
            .rebuild_from_files(&ws)
            .map_err(|e| BackendError::unavailable(format!("Search index error: {e}")))?;
        self.invalidate(tenant_id, workspace_id);
        self.invalidate_path(&ws);
        Ok(json!({"status": "success", "indexed_entries": count}))
    }

    async fn status(&self) -> Value {
        let vector_enabled = self.vector_enabled();
        json!({
            "backend": "file_first",
            "mode": "simple",
            "profile": "simple",
            "store": "local_file",
            "retrieve": "local_parallel",
            "bulk_retrieve": true,
            "vector": if vector_enabled { "enabled" } else { "disabled" },
            "vector_enabled": vector_enabled,
            "upstream": Value::Null,
            "file_root": self.config.file_root.to_string_lossy(),
            "index_rebuild_required": false,
            "storage_profile_dual_configured": dual_profile_configured(),
        })
    }

    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        use futures::StreamExt;

        let total_started = std::time::Instant::now();
        let n = req.queries.len();
        let slots: Arc<std::sync::Mutex<Vec<Option<RetrieveItemResult>>>> =
            Arc::new(std::sync::Mutex::new(vec![None; n]));
        let slots_writer = slots.clone();
        let shared_req = Arc::new(req.clone());
        let run_all = async {
            let stream = futures::stream::iter((0..n).map(|idx| {
                let slots_w = slots_writer.clone();
                let req_c = shared_req.clone();
                async move {
                    let q = &req_c.queries[idx];
                    let started = std::time::Instant::now();
                    let kind = q.kind.trim().to_lowercase();
                    let out: Result<Value, BackendError> = match kind.as_str() {
                        "read" => {
                            let body = build_read_body_for_query(&req_c, q);
                            self.read(body).await
                        }
                        "search" => {
                            let body = build_search_body_for_query(&req_c, q);
                            self.search(body).await
                        }
                        other => Err(BackendError::bad_request(format!(
                            "unsupported retrieve kind {other:?}; expected read or search"
                        ))),
                    };
                    let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let item = match out {
                        Ok(data) => RetrieveItemResult {
                            name: q.name.clone(),
                            ok: true,
                            data: Some(data),
                            error: None,
                            latency_ms: Some(latency_ms),
                        },
                        Err(e) => RetrieveItemResult {
                            name: q.name.clone(),
                            ok: false,
                            data: None,
                            error: Some(json!({"status": e.status, "detail": e.detail})),
                            latency_ms: Some(latency_ms),
                        },
                    };
                    if let Ok(mut guard) = slots_w.lock() {
                        guard[idx] = Some(item);
                    }
                }
            }));
            stream.buffer_unordered(8).collect::<Vec<()>>().await;
        };
        if let Some(ms) = req.timeout_ms.filter(|ms| *ms > 0) {
            let _ = tokio::time::timeout(Duration::from_millis(ms), run_all).await;
        } else {
            run_all.await;
        }
        let elapsed_ms = total_started.elapsed().as_secs_f64() * 1000.0;
        let budget_ms = req.timeout_ms.unwrap_or(0);
        let mut guard = slots.lock().unwrap_or_else(|e| e.into_inner());
        let mut results = Vec::with_capacity(n);
        for item in guard.iter_mut() {
            results.push(item.take().unwrap_or_else(|| RetrieveItemResult {
                name: String::new(),
                ok: false,
                data: None,
                error: Some(json!({
                    "status": 504,
                    "detail": format!("retrieve sub-query timed out after {budget_ms}ms"),
                })),
                latency_ms: Some(elapsed_ms),
            }));
        }
        for (out_item, q) in results.iter_mut().zip(req.queries.iter()) {
            if out_item.name.is_empty() && !out_item.ok && out_item.data.is_none() {
                out_item.name = q.name.clone();
            }
        }
        let backend_calls = results.iter().filter(|r| r.ok).count();
        Ok(RetrieveData {
            results,
            backend_calls,
        })
    }
}
pub fn safe_scope_part(value: &str) -> String {
    static SCOPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap());
    let text = value.trim();
    if text.is_empty() {
        return "unknown".into();
    }
    let safe_raw = SCOPE_RE
        .replace_all(text, "_")
        .trim_matches(|c| matches!(c, '.' | '_' | '-'))
        .to_string();
    let safe = if safe_raw.is_empty() {
        "unknown".into()
    } else {
        safe_raw
    };
    let prefix: String = safe.chars().take(80).collect();
    let digest = hex_sha256(text.as_bytes());
    format!("{prefix}--{}", &digest[..12])
}

pub fn safe_path_part(value: &str, fallback: &str, prefix_len: usize) -> String {
    static SCOPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap());
    let text = value.trim();
    let digest = hex_sha256(text.as_bytes());
    let raw = SCOPE_RE.replace_all(text, "_");
    let trimmed = raw.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    let prefix: String = trimmed.chars().take(prefix_len).collect();
    let prefix = if prefix.is_empty() {
        fallback.to_string()
    } else {
        prefix
    };
    format!("{prefix}--{}", &digest[..32])
}

fn legacy_path_part_with_fallback(value: &str, fallback: &str) -> String {
    static SCOPE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap());
    let s = SCOPE_RE.replace_all(value.trim(), "_");
    let t = s.trim_matches(|c| matches!(c, '.' | '_'));
    let out: String = t.chars().take(96).collect();
    if out.is_empty() {
        fallback.to_string()
    } else {
        out
    }
}

fn safe_pref_path_part(value: &str, fallback: &str) -> String {
    let text = value.trim();
    if text.is_empty() {
        fallback.to_string()
    } else {
        safe_path_part(text, fallback, 32)
    }
}

fn path_components_cmp(a: &Path, b: &Path) -> std::cmp::Ordering {
    let ca: Vec<String> = a
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    let cb: Vec<String> = b
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_string())
        .collect();
    ca.cmp(&cb)
}

fn value_as_python_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// Validate a private-tier identifier (`conversation_id`, `user_id`). Allows dotted names
/// and emails like `alice@example.com`; rejects path traversal, control characters, and
/// over-long values.
fn validate_private_id(value: &str, field: &str) -> Result<String, BackendError> {
    let text = value.trim();
    if text.is_empty()
        || text.len() > 256
        || text.starts_with('.')
        || text.contains("..")
        || text
            .chars()
            .any(|c| c.is_control() || matches!(c, '/' | '\\' | '\0'))
    {
        return Err(BackendError::unprocessable(format!("Invalid {field}")));
    }
    Ok(text.to_string())
}

fn safe_workspace_path(root: &Path, rel_path: &str) -> Result<PathBuf, BackendError> {
    let rel = rel_path.trim().trim_start_matches('/').replace('\\', "/");
    if rel.is_empty()
        || rel == ".."
        || rel.starts_with("../")
        || rel.ends_with("/..")
        || rel.contains("/../")
        || rel.contains('\0')
    {
        return Err(BackendError::unprocessable("Invalid path"));
    }
    if !rel.to_lowercase().ends_with(".md") {
        return Err(BackendError::unprocessable("Only .md files are allowed"));
    }
    let canonical_root = root
        .canonicalize()
        .map_err(|e| BackendError::internal(e.to_string()))?;
    let mut cur = root.to_path_buf();
    let segments: Vec<&str> = rel.split('/').filter(|s| !s.is_empty()).collect();
    for (idx, seg) in segments.iter().enumerate() {
        let lowered = seg.to_ascii_lowercase();
        if *seg == ".."
            || *seg == "."
            || lowered.contains("%2e")
            || lowered.contains("%2f")
            || lowered.contains("%5c")
        {
            return Err(BackendError::unprocessable("Invalid path"));
        }
        cur.push(seg);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err(BackendError::forbidden("Symlink paths are not allowed"));
                }
                if idx + 1 < segments.len() && !meta.is_dir() {
                    return Err(BackendError::unprocessable("Invalid path"));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Ancestor directory does not exist yet: continue joining remaining
                // string segments (they cannot contain symlinks until created).
                continue;
            }
            Err(e) => return Err(BackendError::internal(e.to_string())),
        }
    }
    let mut existing = cur.clone();
    while !existing.exists() {
        if !existing.pop() {
            break;
        }
    }
    if let Ok(canon) = existing.canonicalize() {
        if !canon.starts_with(&canonical_root) {
            return Err(BackendError::unprocessable("Path escapes workspace root"));
        }
    } else if cur == *root {
        return Err(BackendError::unprocessable("Path escapes workspace root"));
    }
    let _ = rel;
    Ok(cur)
}

fn replace_markdown(abs: &Path, text: &str) -> Result<(), BackendError> {
    use std::io::Write;
    let tmp = abs.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?;
        file.set_permissions(std::fs::metadata(abs)?.permissions())?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, abs)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| BackendError::internal(format!("memory revision failed: {e}")))
}

fn read_regular_no_symlink(abs: &Path) -> Result<String, BackendError> {
    let meta = std::fs::symlink_metadata(abs).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            BackendError::not_found("Not found")
        } else {
            BackendError::internal(e.to_string())
        }
    })?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(BackendError::forbidden("Symlink paths are not allowed"));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = opts
        .open(abs)
        .map_err(|e| BackendError::internal(e.to_string()))?;
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut file, &mut buf)
        .map_err(|e| BackendError::internal(e.to_string()))?;
    Ok(buf)
}

fn entries_visible_to_actor(
    entries: &[amf_index::ParsedEntry],
    path_tier: &str,
    actor_user_id: &Option<String>,
    actor_role: Option<&str>,
) -> bool {
    if is_privileged(actor_user_id, actor_role) {
        return true;
    }
    let actor = actor_user_id.as_deref().unwrap_or("");
    for e in entries {
        let entry_tier = e
            .metadata
            .get("tier")
            .and_then(|v| v.as_str())
            .unwrap_or(path_tier)
            .to_lowercase();
        if PRIVATE_TIERS.contains(&entry_tier.as_str())
            && (actor.is_empty()
                || e.metadata.get("user_id").and_then(|v| v.as_str()) != Some(actor))
        {
            return false;
        }
    }
    true
}

pub fn normalize_pref_key(key: &str) -> String {
    static SPACE_DASH_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\s\-]+").unwrap());
    static NON_WORD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}_]").unwrap());
    static UNDERSCORE_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"_+").unwrap());
    let mut s = key.trim().to_lowercase();
    s = SPACE_DASH_RE.replace_all(&s, "_").into_owned();
    // Keep Unicode letters (including CJK) and numbers instead of stripping them to empty.
    s = NON_WORD_RE.replace_all(&s, "").into_owned();
    s = UNDERSCORE_RE
        .replace_all(&s, "_")
        .trim_matches('_')
        .to_string();
    for suf in [
        "_preferences",
        "_preference",
        "_prefs",
        "_pref",
        "_settings",
        "_setting",
    ] {
        if s.ends_with(suf) && s.len() > suf.len() {
            return s[..s.len() - suf.len()].to_string();
        }
    }
    s
}

fn is_privileged(actor_user_id: &Option<String>, role: Option<&str>) -> bool {
    let _ = actor_user_id;
    canonical::is_privileged_role(role)
}

fn actor_can_read_private(actor_user_id: &Option<String>, role: Option<&str>, owner: &str) -> bool {
    if is_privileged(actor_user_id, role) {
        return true;
    }
    !actor_user_id.as_deref().unwrap_or("").is_empty() && actor_user_id.as_deref() == Some(owner)
}

fn viewer_for<'a>(actor_user_id: Option<&'a str>, role: Option<&str>) -> Option<Option<&'a str>> {
    if is_privileged(&actor_user_id.map(|s| s.to_string()), role) {
        return None;
    }
    match actor_user_id {
        Some(a) if !a.is_empty() => Some(Some(a)),
        _ => Some(None),
    }
}

fn viewer_check_hit(
    tier: &Option<String>,
    meta: &Map<String, Value>,
    viewer: Option<Option<&str>>,
) -> bool {
    amf_index::tier_visible(tier.as_deref().unwrap_or(""), meta, viewer)
}

fn count_lines(file: &mut std::fs::File, len: u64) -> i64 {
    use std::io::{Read, Seek, SeekFrom};
    if len == 0 {
        return 1;
    }
    let mut buf = Vec::new();
    if file
        .seek(SeekFrom::Start(0))
        .and_then(|_| file.read_to_end(&mut buf))
        .is_ok()
    {
        (buf.iter().filter(|&&b| b == b'\n').count() as i64) + 1
    } else {
        1
    }
}

fn query_fallbacks(query: &str) -> Vec<String> {
    let mut out = Vec::new();
    let compact: String = query.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.chars().count() >= 2 && compact.chars().count() <= 24 && !compact.is_ascii() {
        out.push(compact);
    }
    // Extract CJK bigrams of longer phrases to recall matching documents
    let cjk: String = query
        .chars()
        .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
        .collect();
    let chars: Vec<char> = cjk.chars().collect();
    for w in chars.windows(4) {
        out.push(w.iter().collect());
        if out.len() >= 6 {
            break;
        }
    }
    out
}

#[allow(dead_code)]
fn _weak<T>(w: Weak<T>) -> Weak<T> {
    w
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// True when an entry's TTL has elapsed (`expires_at_s` epoch seconds or `expires_at` ISO
/// timestamp). Applies to ALL canonical tiers (`preferences`, `semantic`, `stm`).
pub fn entry_expired(metadata: &Map<String, Value>) -> bool {
    canonical::entry_ttl_expired(metadata)
}

fn clean_filter_list(value: &Option<Vec<String>>) -> Option<Vec<String>> {
    value.as_ref().and_then(|list| {
        let out: Vec<String> = list
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    })
}

fn clean_path_prefixes(value: &Option<Vec<String>>) -> Result<Option<Vec<String>>, BackendError> {
    let Some(prefixes) = clean_filter_list(value) else {
        return Ok(None);
    };
    let mut out = Vec::new();
    for prefix in prefixes {
        let mut normalized = prefix
            .replace('\\', "/")
            .trim_start_matches('/')
            .to_string();
        if normalized.split('/').any(|seg| seg == "..") {
            return Err(BackendError::unprocessable(
                "path_prefixes must stay inside the workspace",
            ));
        }
        if !normalized.is_empty() && !normalized.ends_with('/') {
            normalized.push('/');
        }
        out.push(normalized);
    }
    Ok(if out.is_empty() { None } else { Some(out) })
}

fn entries_visible_to_actor_strict(
    text: &str,
    actor_user_id: &Option<String>,
    actor_role: Option<&str>,
) -> bool {
    if is_privileged(actor_user_id, actor_role) {
        return true;
    }
    let actor = actor_user_id.as_deref().unwrap_or("").trim();
    if actor.is_empty() {
        return false;
    }
    let mut saw_owner = false;
    for entry in iter_entries(text) {
        let owner = entry
            .metadata
            .get("user_id")
            .map(value_as_python_str)
            .unwrap_or_default();
        if owner.trim() != actor {
            return false;
        }
        saw_owner = true;
    }
    saw_owner
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|s| s.trim().parse::<f64>().ok())
        .unwrap_or(default)
}

fn auto_rebuild_enabled_on_failure() -> bool {
    env_flag("AGENT_MEMORY_INDEX_AUTO_REBUILD")
        || env_flag("AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_FAILURE")
}

fn auto_rebuild_enabled_on_stale() -> bool {
    env_flag("AGENT_MEMORY_INDEX_AUTO_REBUILD")
        || env_flag("AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_STALE")
}

fn is_corruption_message(msg: &str) -> bool {
    let lower = msg.to_lowercase();
    [
        "file is not a database",
        "not a database",
        "malformed",
        "database disk image",
        "corrupt",
        "rebuild the index",
        "not initialized",
        "no such table",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

fn remove_sqlite_sidecars(sqlite_path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = sqlite_path.as_os_str().to_owned();
        sidecar.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(sidecar));
    }
}

/// Cheap on-disk SQLite validation without opening a file handle:
/// verifies the 100-byte magic header, non-zero file size, and page size field.
fn sqlite_file_is_valid(sqlite_path: &Path) -> bool {
    use std::io::Read;
    let Ok(meta) = std::fs::metadata(sqlite_path) else {
        return false;
    };
    if meta.len() < 100 {
        return false;
    }
    let Ok(file) = std::fs::File::open(sqlite_path) else {
        return false;
    };
    let mut buf = [0u8; 100];
    let mut reader = file;
    if reader.read_exact(&mut buf).is_err() {
        return false;
    }
    if &buf[..16] != b"SQLite format 3\0" {
        return false;
    }
    let page_size = u16::from_be_bytes([buf[16], buf[17]]);
    if page_size != 1 && !(512..=32768).contains(&page_size) || !page_size.is_power_of_two() {
        return false;
    }
    let (page_size, _) = if page_size == 1 {
        (65536u64, ())
    } else {
        (u64::from(page_size), ())
    };
    page_size != 0 && meta.len() % page_size == 0
}

fn compute_index_stale_mtime(ws_root: &Path, sqlite_path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(sqlite_path) else {
        return true;
    };
    let Ok(idx_time) = meta.modified() else {
        return true;
    };
    let cutoff = idx_time + Duration::from_secs(1);
    for path in list_md_files(ws_root) {
        if let Ok(m) = std::fs::metadata(&path).and_then(|m| m.modified()) {
            if m > cutoff {
                return true;
            }
        }
    }
    false
}

fn vector_backend_is_pgvector() -> bool {
    let backend = std::env::var("AGENT_MEMORY_VECTOR_BACKEND")
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    if matches!(backend.as_str(), "pgvector" | "postgres" | "postgresql") {
        return true;
    }
    if !backend.is_empty() {
        return false;
    }
    let pg_dsn = std::env::var("AGENT_MEMORY_PGVECTOR_DSN").unwrap_or_default();
    let pg_dsn2 = std::env::var("AGENT_MEMORY_POSTGRES_DSN").unwrap_or_default();
    !pg_dsn.trim().is_empty() || !pg_dsn2.trim().is_empty()
}

fn rrf_merge_hits(fts_hits: &[LocalHit], vec_hits: &[LocalHit], top_k: usize) -> Vec<LocalHit> {
    let mut scores: HashMap<(String, i64, String), f64> = HashMap::new();
    let mut rep: HashMap<(String, i64, String), LocalHit> = HashMap::new();
    for (rank, h) in fts_hits.iter().enumerate() {
        let key = (
            h.path.clone(),
            h.line,
            h.entry_id.clone().unwrap_or_default(),
        );
        *scores.entry(key.clone()).or_insert(0.0) += 1.0 / (60.0 + rank as f64 + 1.0);
        rep.entry(key).or_insert_with(|| h.clone());
    }
    for (rank, h) in vec_hits.iter().enumerate() {
        let key = (
            h.path.clone(),
            h.line,
            h.entry_id.clone().unwrap_or_default(),
        );
        *scores.entry(key.clone()).or_insert(0.0) += 1.0 / (60.0 + rank as f64 + 1.0);
        rep.entry(key).or_insert_with(|| h.clone());
    }
    let mut ordered: Vec<_> = scores.into_iter().collect();
    ordered.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    ordered
        .into_iter()
        .take(top_k)
        .filter_map(|(k, sc)| {
            rep.get(&k).map(|h| {
                let mut cloned = h.clone();
                cloned.score = sc;
                cloned
            })
        })
        .collect()
}

fn azure_embedding_provider() -> bool {
    std::env::var("EMBEDDING_PROVIDER")
        .unwrap_or_default()
        .trim()
        .to_lowercase()
        == "azure"
}

async fn azure_embed_texts(texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
    let base = std::env::var("AZURE_EMBEDDING_BASE_URL")
        .unwrap_or_default()
        .trim()
        .to_string();
    let key = std::env::var("AZURE_EMBEDDING_API_KEY")
        .unwrap_or_default()
        .trim()
        .to_string();
    let deployment = std::env::var("AZURE_EMBEDDING_DEPLOYMENT")
        .unwrap_or_default()
        .trim()
        .to_string();
    if base.is_empty() || key.is_empty() || deployment.is_empty() {
        return Err("Azure embedding config missing".into());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(45))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| format!("azure client build: {e}"))?;
    let url = format!("{}/embeddings", base.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .bearer_auth(&key)
        .json(&json!({"model": deployment, "input": texts}))
        .send()
        .await
        .map_err(|e| format!("azure request failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("azure embeddings HTTP {}", resp.status()));
    }
    let val: Value = resp
        .json()
        .await
        .map_err(|e| format!("azure response parse: {e}"))?;
    let mut rows: Vec<(usize, Vec<f32>)> = Vec::new();
    if let Some(arr) = val.get("data").and_then(Value::as_array) {
        for item in arr {
            let index = item.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let emb: Vec<f32> = item
                .get("embedding")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_f64)
                        .map(|f| f as f32)
                        .collect()
                })
                .unwrap_or_default();
            rows.push((index, emb));
        }
    }
    rows.sort_by_key(|(i, _)| *i);
    Ok(rows.into_iter().map(|(_, v)| v).collect())
}

/// Pure-Rust SHA-1 (FIPS 180-4) returning lowercase hex.
#[allow(clippy::too_many_arguments)]
pub fn format_memory_search_event(
    tenant_id: &str,
    workspace_id: &str,
    query: &str,
    top_k: i64,
    tiers: Option<&[String]>,
    scopes: Option<&[String]>,
    memory_kinds: Option<&[String]>,
    path_prefixes: Option<&[String]>,
    actor_user_id: Option<&str>,
    actor_role: Option<&str>,
    fts_hit_count: usize,
    vector_hit_count: usize,
    result_hit_count: usize,
    duration_ms: f64,
) -> String {
    let role = actor_role
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("user")
        .to_lowercase();
    let actor_present = actor_user_id.is_some_and(|a| !a.trim().is_empty());
    let query_len = query.chars().count();
    let detail = json!({
        "event": "memory.search",
        "ts_s": now_secs_f64(),
        "tenant_id": tenant_id,
        "workspace_id": workspace_id,
        "query_len": query_len,
        "query_sha256": hex_sha256(query.as_bytes()),
        "top_k": top_k,
        "tiers": tiers.unwrap_or(&[]),
        "scopes": scopes.unwrap_or(&[]),
        "memory_kinds": memory_kinds.unwrap_or(&[]),
        "path_prefix_count": path_prefixes.map(|p| p.len()).unwrap_or(0),
        "actor_role": role,
        "actor_present": actor_present,
        "fts_hit_count": fts_hit_count,
        "vector_hit_count": vector_hit_count,
        "result_hit_count": result_hit_count,
        "duration_ms": (duration_ms * 1000.0).round() / 1000.0,
    });
    let json_str = canonical_json_string(&detail);
    format!("agent_memory.event {json_str}")
}

/// Serialize JSON with sorted top-level/object keys like Python
/// `json.dumps(..., ensure_ascii=False, sort_keys=True)`.
fn canonical_json_string(value: &Value) -> String {
    fn write_sorted(v: &Value, out: &mut String) {
        match v {
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&serde_json::to_string(k).unwrap_or_default());
                    out.push_str(": ");
                    write_sorted(&map[*k], out);
                }
                out.push('}');
            }
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    write_sorted(item, out);
                }
                out.push(']');
            }
            other => out.push_str(&serde_json::to_string(other).unwrap_or_default()),
        }
    }
    let mut out = String::new();
    write_sorted(value, &mut out);
    out
}

/// True when both local file-first and BY_RAG HTTP storage settings are present.
/// Only one backend is authoritative per deployment; simultaneous writes are prohibited.
pub fn dual_profile_configured() -> bool {
    let set = |name: &str| {
        std::env::var(name)
            .ok()
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
    };
    let local = set("AGENT_MEMORY_FILE_ROOT") || set("AMF__FILE_ROOT");
    let byrag = set("AGENT_MEMORY_BYRAG_BASE_URL")
        || set("BYRAG_BASE_URL")
        || set("BY_RAG_BASE_URL")
        || set("AGENT_MEMORY_BYRAG_URL")
        || set("AMF__BYRAG_BASE_URL")
        || set("AGENT_MEMORY_BACKEND") && {
            std::env::var("AGENT_MEMORY_BACKEND")
                .unwrap_or_default()
                .trim()
                .to_lowercase()
                .starts_with("byrag")
        }
        || set("AMF_PROFILE") && {
            std::env::var("AMF_PROFILE")
                .unwrap_or_default()
                .trim()
                .to_lowercase()
                .starts_with("byrag")
        };
    local && byrag
}

#[cfg(test)]
mod parity_unit_tests {
    use super::*;

    #[test]
    fn entry_expired_checks_all_canonical_tiers_via_expires_at_s_or_iso() {
        let past = json!(now_secs_f64() - 10.0);
        let future = json!(now_secs_f64() + 3600.0);
        for tier in ["preferences", "semantic", "stm"] {
            let mut m = Map::new();
            m.insert("tier".into(), json!(tier));
            assert!(!entry_expired(&m));
            m.insert("expires_at_s".into(), past.clone());
            assert!(
                entry_expired(&m),
                "{tier} past expires_at_s must be expired"
            );
            m.insert("expires_at_s".into(), future.clone());
            assert!(
                !entry_expired(&m),
                "{tier} future expires_at_s must not be expired"
            );
        }
        let mut iso = Map::new();
        iso.insert("tier".into(), json!("semantic"));
        iso.insert("expires_at".into(), json!("2001-01-01T00:00:00Z"));
        assert!(entry_expired(&iso));
        iso.insert("expires_at".into(), json!("2999-01-01T00:00:00Z"));
        assert!(!entry_expired(&iso));
    }

    #[test]
    fn normalize_pref_key_matches_python_rules() {
        assert_eq!(normalize_pref_key("  Favorite-Color  "), "favorite_color");
        assert_eq!(
            normalize_pref_key("output_language_pref"),
            "output_language"
        );
        assert_eq!(normalize_pref_key(""), "");
    }

    #[test]
    fn memory_search_event_is_redacted_and_sorted_json() {
        let raw_query = "项目管理 query secret";
        let tiers = vec!["semantic".to_string()];
        let line = format_memory_search_event(
            "t1",
            "w1",
            raw_query,
            5,
            Some(&tiers),
            None,
            None,
            None,
            None,
            None,
            3,
            1,
            2,
            1.23456,
        );
        assert!(line.starts_with("agent_memory.event {"));
        assert!(line.contains("\"event\": \"memory.search\""));
        assert!(line.contains(
            "\"query_sha256\": \"0a85aeb7c67d31e157cef4426566a7c549a53ea04fbb8e82dbbca7bfb6618d46\""
        ));
        assert!(
            !line.contains(raw_query),
            "raw query must never appear in log"
        );
        assert!(line.contains("\"query_len\": 17"));
        assert!(line.contains("\"actor_role\": \"user\""));
        assert!(line.contains("\"actor_present\": false"));
        assert!(line.contains("\"fts_hit_count\": 3"));
        assert!(line.contains("\"vector_hit_count\": 1"));
        assert!(line.contains("\"result_hit_count\": 2"));
        assert!(line.contains("\"duration_ms\": 1.235"));
        // Payload after prefix must be valid JSON.
        let parsed: Value = serde_json::from_str(&line["agent_memory.event ".len()..]).unwrap();
        assert_eq!(parsed["tiers"], json!(["semantic"]));
        assert_eq!(parsed["scopes"], json!([]));
    }

    struct CaptureSubscriber {
        events: Arc<std::sync::Mutex<Vec<(String, String)>>>,
    }

    struct FieldVisitor {
        fields: String,
    }

    impl tracing::field::Visit for FieldVisitor {
        fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
            self.fields
                .push_str(&format!("{}={:?};", field.name(), value));
        }
    }

    impl tracing::Subscriber for CaptureSubscriber {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            let mut v = FieldVisitor {
                fields: String::new(),
            };
            event.record(&mut v);
            self.events
                .lock()
                .unwrap()
                .push((event.metadata().target().to_string(), v.fields));
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[tokio::test(flavor = "current_thread")]
    async fn search_emits_structured_log_without_raw_query() {
        let dir = tempfile::tempdir().unwrap();
        let backend = LocalFileBackend::new(LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: false,
            neo4j_url: None,
        })
        .unwrap();
        backend
            .write(WriteRequest {
                tenant_id: "t1".into(),
                workspace_id: "ws1".into(),
                tier: "semantic".into(),
                scope: "project".into(),
                content: "finance_mrr must be refreshed daily by 09:00 Asia/Shanghai.".into(),
                metadata: {
                    let mut m = Map::new();
                    m.insert("source".into(), json!("unit_test"));
                    m
                },
                actor_user_id: Some("svc".into()),
                actor_role: Some("service".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        // Simpler request for the search itself:
        let raw_query = "raw-query-marker finance_mrr";
        let events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sub = CaptureSubscriber {
            events: events.clone(),
        };
        let dispatch = tracing::Dispatch::new(sub);
        let _enter = tracing::dispatcher::set_default(&dispatch);
        let res = backend
            .search(SearchRequest {
                tenant_id: "t1".into(),
                workspace_id: "ws1".into(),
                query: raw_query.into(),
                top_k: 5,
                tiers: Some(vec!["semantic".into()]),
                scopes: Some(vec!["project".into()]),
                memory_kinds: None,
                path_prefixes: None,
                actor_user_id: Some("svc".into()),
                actor_role: Some("service".into()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(res["hits"].as_array().unwrap().len(), 1);
        drop(_enter);
        let logged = events.lock().unwrap();
        let joined: String = logged
            .iter()
            .filter(|(target, _)| target == "agent_memory_service.backends.file_first")
            .map(|(_, msg)| msg.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(joined.contains("agent_memory.event"), "got logs: {joined}");
        assert!(
            joined.contains("\\\"event\\\": \\\"memory.search\\\"")
                || joined.contains("\"event\": \"memory.search\""),
            "got logs: {joined}"
        );
        assert!(joined.contains("query_sha256"), "got logs: {joined}");
        assert!(
            !joined.contains(raw_query),
            "raw query leaked in logs: {joined}"
        );
    }
}

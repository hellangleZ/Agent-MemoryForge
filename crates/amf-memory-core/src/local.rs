use amf_contract::*;
use amf_index::{
    first_json_code_block, format_entry, hex_sha256, iter_entries, list_md_files, DocInput,
    LocalHit, SearchFilters, WorkspaceIndex,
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

#[path = "key_mapping.rs"]
pub mod key_mapping;
#[path = "pgvector.rs"]
pub mod pgvector;
#[path = "text_proc.rs"]
pub mod text_proc;

const CANONICAL_TIERS: [&str; 5] = ["stm", "wm", "preferences", "semantic", "graph"];
const PRIVATE_TIERS: [&str; 3] = ["stm", "wm", "preferences"];
const PRIVILEGED_ROLES: [&str; 3] = ["admin", "system", "service"];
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
        self.vector_enabled_for_test || env_flag("AGENT_MEMORY_VECTOR_ENABLED")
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

    /// Normalize TTL metadata for WM only, matching Python `_positive_int_or_none`.
    /// Non-WM tiers pass `ttl_s` through unvalidated and never derive `expires_at_s`.
    fn normalize_ttl_metadata(
        &self,
        metadata: &mut Map<String, Value>,
        strict_wm: bool,
    ) -> Result<(), BackendError> {
        if !strict_wm {
            return Ok(());
        }
        if let Some(ttl) = metadata.get("ttl_s") {
            if ttl.is_null() || ttl.as_str() == Some("") {
                return Ok(());
            }
            let n = match positive_int_or_none(ttl) {
                Some(n) => n,
                None => {
                    return Err(BackendError::unprocessable(
                        "ttl_s must be a positive integer",
                    ));
                }
            };
            metadata.insert("ttl_s".into(), Value::Number(n.into()));
            metadata.insert("expires_at_s".into(), json!(now_secs_f64() + n as f64));
        }
        Ok(())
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

    async fn write_inner(&self, req: WriteRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let tier = req.tier.trim().to_lowercase();
        if !CANONICAL_TIERS.contains(&tier.as_str()) {
            return Err(BackendError::unprocessable(format!(
                "Unsupported tier: {tier}"
            )));
        }
        let scope = if req.scope.trim().is_empty() {
            "project".to_string()
        } else {
            req.scope.clone()
        };
        let target_map = [
            ("stm", "stm"),
            ("wm", "wm"),
            ("preferences", "preferences"),
            ("semantic", "daily"),
            ("graph", "graph"),
        ];
        if let Some(t) = req
            .target
            .as_deref()
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
        {
            let expected = target_map
                .iter()
                .find(|(k, _)| *k == tier)
                .map(|(_, v)| *v)
                .unwrap_or("");
            if t != expected {
                return Err(BackendError::unprocessable(format!(
                    "tier {tier:?} must use target {expected:?}"
                )));
            }
        }
        let _guard = self.lock_ws(&req.tenant_id, &req.workspace_id).await;

        let mut metadata = req.metadata.clone();
        let kind = metadata
            .get("memory_kind")
            .and_then(|v| v.as_str())
            .map(|s| s.trim().to_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                match tier.as_str() {
                    "stm" => "stm_summary",
                    "wm" => "working_state",
                    "preferences" => "preference",
                    "semantic" => "semantic_fact",
                    "graph" => "kg_relation",
                    _ => tier.as_str(),
                }
                .to_string()
            });
        metadata.insert("memory_kind".into(), Value::String(kind));
        if let Some(u) = &req.user_id {
            metadata
                .entry("user_id".to_string())
                .or_insert(Value::String(u.clone()));
        }
        if let Some(k) = &req.key {
            metadata
                .entry("key".to_string())
                .or_insert(Value::String(k.clone()));
        }
        if let Some(v) = &req.value {
            metadata.entry("value".to_string()).or_insert(v.clone());
        }
        if let Some(s) = &req.subject {
            metadata
                .entry("subject".to_string())
                .or_insert(Value::String(s.clone()));
        }
        if let Some(r) = &req.relation {
            metadata
                .entry("relation".to_string())
                .or_insert(Value::String(r.clone()));
        }
        if let Some(o) = &req.obj {
            metadata
                .entry("obj".to_string())
                .or_insert(Value::String(o.clone()));
        }
        if let Some(st) = &req.state {
            metadata.entry("state".to_string()).or_insert(st.clone());
        }
        if let Some(ttl) = req.ttl_s {
            metadata
                .entry("ttl_s".to_string())
                .or_insert(Value::Number(ttl.into()));
        }
        if let Some(c) = &req.conversation_id {
            metadata
                .entry("conversation_id".to_string())
                .or_insert(Value::String(c.clone()));
        }
        if let Some(t) = &req.task_id {
            metadata
                .entry("task_id".to_string())
                .or_insert(Value::String(t.clone()));
        }
        self.normalize_ttl_metadata(&mut metadata, tier == "wm")?;

        let mut content = req.content.trim().to_string();
        let ws_root = self.ws_root(&req.tenant_id, &req.workspace_id)?;

        match tier.as_str() {
            "preferences" => {
                let raw_key = metadata
                    .get("key")
                    .and_then(|v| v.as_str())
                    .or(req.key.as_deref())
                    .unwrap_or("");
                let key = normalize_pref_key(raw_key);
                if key.is_empty() {
                    return Err(BackendError::unprocessable(
                        "preferences write requires key",
                    ));
                }
                let user_id = resolve_private_owner(
                    &req.actor_user_id,
                    req.actor_role.as_deref(),
                    req.user_id
                        .as_deref()
                        .or_else(|| metadata.get("user_id").and_then(|v| v.as_str())),
                    true,
                )?;
                metadata.insert("user_id".into(), Value::String(user_id.clone()));
                let value = metadata
                    .get("value")
                    .cloned()
                    .or_else(|| req.value.clone())
                    .unwrap_or_else(|| Value::String(content.clone()));
                // Python `_upsert_ltm_preference` builds exactly 6 metadata keys
                // (`_write_entry` then adds tier/scope/tenant_id/workspace_id).
                let mut pref_meta = Map::new();
                pref_meta.insert(
                    "id".into(),
                    Value::String(Uuid::new_v4().simple().to_string()),
                );
                pref_meta.insert("created_at".into(), Value::String(now_iso()));
                pref_meta.insert("key".into(), Value::String(key.clone()));
                pref_meta.insert("value".into(), value.clone());
                pref_meta.insert("user_id".into(), Value::String(user_id.clone()));
                pref_meta.insert("memory_kind".into(), Value::String("preference".into()));
                let safe_user = safe_pref_path_part(&user_id, "_global");
                let safe_key = safe_pref_path_part(&key, "preference");
                let rel_path = format!("preferences/{safe_user}/{safe_key}.md");
                let content_md = format!("- {key}: {}", display_value(&value));
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content_md,
                    pref_meta,
                    &req.tenant_id,
                    &req.workspace_id,
                    true,
                )?;
                input.content = content_md;
                // Remove matching legacy file for this exact owner/key so stale
                // legacy values never resurface in listing fallback.
                let legacy_user = legacy_path_part_with_fallback(&user_id, "_global");
                let legacy_key = legacy_path_part_with_fallback(&key, "preference");
                let legacy_rel = format!("preferences/{legacy_user}/{legacy_key}.md");
                if legacy_rel != rel_path {
                    self.cleanup_owned_legacy_pref(&ws_root, &legacy_rel, &user_id);
                }
                if let Some(index) = self.index_for_write(&ws_root) {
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
                }
                self.invalidate(&req.tenant_id, &req.workspace_id);
                Ok(out)
            }
            "stm" => {
                let raw_conv = metadata
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .or(req.conversation_id.as_deref())
                    .unwrap_or("");
                if raw_conv.trim().is_empty() {
                    return Err(BackendError::unprocessable(
                        "stm write requires conversation_id",
                    ));
                }
                let conv_id = validate_private_id(raw_conv, "conversation_id")?;
                let user_id = resolve_private_owner(
                    &req.actor_user_id,
                    req.actor_role.as_deref(),
                    req.user_id
                        .as_deref()
                        .or_else(|| metadata.get("user_id").and_then(|v| v.as_str())),
                    true,
                )?;
                metadata.insert("user_id".into(), Value::String(user_id.clone()));
                if content.is_empty() {
                    content = metadata
                        .get("stm_summary")
                        .and_then(|v| v.get("final_answer"))
                        .and_then(|v| v.as_str())
                        .or_else(|| metadata.get("summary").and_then(|v| v.as_str()))
                        .unwrap_or("")
                        .trim()
                        .to_string();
                }
                if content.is_empty() {
                    return Err(BackendError::unprocessable("stm write requires content"));
                }
                metadata.insert("conversation_id".into(), Value::String(conv_id.clone()));
                let mut rel_path = format!(
                    "stm/{}/{}.md",
                    safe_pref_path_part(&user_id, "_global"),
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
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content,
                    metadata,
                    &req.tenant_id,
                    &req.workspace_id,
                    false,
                )?;
                input.doc_key = format!("{}::{}", input.doc_key, Uuid::new_v4().simple());
                input.vector = self.compute_write_embedding(&content).await;
                if let Some(index) = self.index_for_write(&ws_root) {
                    if let Err(e) = self
                        .submit_index_commit(&index, vec![], vec![input.clone()])
                        .await
                    {
                        self.indexes.remove(&ws_root.to_string_lossy().to_string());
                        tracing::warn!(error = %e.detail, "index update failed; write succeeded but was not indexed");
                    } else {
                        self.upsert_pgvector_best_effort(
                            &req.tenant_id,
                            &req.workspace_id,
                            std::slice::from_ref(&input),
                        )
                        .await;
                    }
                }
                self.invalidate(&req.tenant_id, &req.workspace_id);
                Ok(out)
            }
            "wm" => {
                let raw_task = metadata
                    .get("task_id")
                    .and_then(|v| v.as_str())
                    .or(req.task_id.as_deref())
                    .unwrap_or("");
                if raw_task.trim().is_empty() {
                    return Err(BackendError::unprocessable("wm write requires task_id"));
                }
                let task_id = validate_private_id(raw_task, "task_id")?;
                let user_id = resolve_private_owner(
                    &req.actor_user_id,
                    req.actor_role.as_deref(),
                    req.user_id
                        .as_deref()
                        .or_else(|| metadata.get("user_id").and_then(|v| v.as_str())),
                    true,
                )?;
                metadata.insert("user_id".into(), Value::String(user_id.clone()));
                if content.is_empty() {
                    let state_obj = coerce_wm_state(metadata.get("state"));
                    content = format!("```json\n{}\n```", Value::Object(state_obj));
                }
                metadata.insert("task_id".into(), Value::String(task_id.clone()));
                let rel_path = format!(
                    "wm/{}/{}.md",
                    safe_pref_path_part(&user_id, "_global"),
                    safe_path_part(&task_id, "task_id", 48)
                );
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content,
                    metadata,
                    &req.tenant_id,
                    &req.workspace_id,
                    true,
                )?;
                input.vector = self.compute_write_embedding(&content).await;
                if let Some(index) = self.index_for_write(&ws_root) {
                    if let Err(e) = self
                        .submit_index_commit(&index, vec![rel_path.clone()], vec![input.clone()])
                        .await
                    {
                        self.indexes.remove(&ws_root.to_string_lossy().to_string());
                        tracing::warn!(error = %e.detail, "index update failed; write succeeded but was not indexed");
                    } else {
                        self.upsert_pgvector_best_effort(
                            &req.tenant_id,
                            &req.workspace_id,
                            std::slice::from_ref(&input),
                        )
                        .await;
                    }
                }
                self.invalidate(&req.tenant_id, &req.workspace_id);
                Ok(out)
            }
            "semantic" => {
                if content.is_empty() {
                    return Err(BackendError::unprocessable(
                        "semantic write requires content",
                    ));
                }
                let rel_path = format!("memory/{}.md", utc_date());
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content,
                    metadata,
                    &req.tenant_id,
                    &req.workspace_id,
                    false,
                )?;
                // Append-only tiers must never overwrite another entry's SQLite row
                // just because callers supplied a colliding metadata.id.
                input.doc_key = format!("{}::{}", input.doc_key, Uuid::new_v4().simple());
                input.vector = self.compute_write_embedding(&content).await;
                if let Some(index) = self.index_for_write(&ws_root) {
                    if let Err(e) = self
                        .submit_index_commit(&index, vec![], vec![input.clone()])
                        .await
                    {
                        self.indexes.remove(&ws_root.to_string_lossy().to_string());
                        tracing::warn!(error = %e.detail, "index update failed; write succeeded but was not indexed");
                    } else {
                        self.upsert_pgvector_best_effort(
                            &req.tenant_id,
                            &req.workspace_id,
                            std::slice::from_ref(&input),
                        )
                        .await;
                    }
                }
                self.invalidate(&req.tenant_id, &req.workspace_id);
                Ok(out)
            }
            "graph" => {
                let subject = metadata
                    .get("subject")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let relation = metadata
                    .get("relation")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let obj = metadata
                    .get("obj")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if subject.is_empty() || relation.is_empty() || obj.is_empty() {
                    return Err(BackendError::unprocessable(
                        "graph write requires subject/relation/obj",
                    ));
                }
                if content.is_empty() {
                    content = format!("- ({subject}) -[{relation}]-> ({obj})");
                }
                metadata.insert("subject".into(), Value::String(subject.clone()));
                metadata.insert("relation".into(), Value::String(relation.clone()));
                metadata.insert("obj".into(), Value::String(obj.clone()));
                let rel_path = format!("graph/relations/{}.md", utc_date());
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content,
                    metadata,
                    &req.tenant_id,
                    &req.workspace_id,
                    false,
                )?;
                input.doc_key = format!("{}::{}", input.doc_key, Uuid::new_v4().simple());
                input.vector = self.compute_write_embedding(&content).await;
                if let Some(index) = self.index_for_write(&ws_root) {
                    if let Err(e) = self
                        .submit_index_commit(&index, vec![], vec![input.clone()])
                        .await
                    {
                        self.indexes.remove(&ws_root.to_string_lossy().to_string());
                        tracing::warn!(error = %e.detail, "index update failed; write succeeded but was not indexed");
                    } else {
                        self.upsert_pgvector_best_effort(
                            &req.tenant_id,
                            &req.workspace_id,
                            std::slice::from_ref(&input),
                        )
                        .await;
                    }
                }
                self.best_effort_neo4j_upsert(
                    &req.tenant_id,
                    &req.workspace_id,
                    &scope,
                    &subject,
                    &relation,
                    &obj,
                    out.get("entry_id").and_then(Value::as_str).unwrap_or(""),
                    &rel_path,
                    out.get("line_start").and_then(Value::as_i64).unwrap_or(1),
                )
                .await;
                self.invalidate(&req.tenant_id, &req.workspace_id);
                Ok(out)
            }
            _ => unreachable!(),
        }
    }

    async fn search_inner(&self, req: SearchRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        if !(1..=100).contains(&req.top_k) {
            return Err(BackendError::unprocessable(
                "top_k must be between 1 and 100",
            ));
        }
        let top_k = req.top_k as usize;
        let started = Instant::now();
        let tiers_clean = clean_filter_list(&req.tiers);
        let scopes_clean = clean_filter_list(&req.scopes);
        let kinds_clean = clean_filter_list(&req.memory_kinds);
        let prefixes_clean = clean_path_prefixes(&req.path_prefixes)?;
        if req.query.trim().is_empty() {
            let val = json!({"hits": []});
            self.emit_memory_search_event(
                &req,
                &tiers_clean,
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

        let prefixes_ref = prefixes_clean.as_deref();
        let filters = SearchFilters {
            tiers: tiers_clean.as_deref(),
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
                "tiers": tiers_clean,
                "scopes": scopes_clean,
                "memory_kinds": kinds_clean,
                "path_prefixes": prefixes_clean,
                "actor_user_id": req.actor_user_id,
                "actor_role": req.actor_role,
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
                    &tiers_clean,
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

        let index = self.index_for(&ws_root)?;

        let query_vec = self.query_embedding(&req.query).await;
        let use_pgvector = vector_backend_is_pgvector() && query_vec.is_some();
        let mut fts_hits = if use_pgvector {
            index.search(&req.query, top_k, &filters, None)
        } else {
            index.search(&req.query, top_k * 3, &filters, query_vec.as_deref())
        };

        // If empty, try token-level / compact CJK fallback candidates
        if fts_hits.is_empty() {
            for cand in query_fallbacks(&req.query) {
                if cand == req.query {
                    continue;
                }
                let batch = index.search(&cand, top_k * 2, &filters, None);
                for h in batch {
                    if !fts_hits
                        .iter()
                        .any(|x: &LocalHit| x.path == h.path && x.entry_id == h.entry_id)
                    {
                        fts_hits.push(h);
                    }
                }
                if fts_hits.len() >= top_k {
                    break;
                }
            }
        }
        fts_hits.retain(|h| viewer_check_hit(&h.tier, &h.metadata, viewer));
        fts_hits.truncate(top_k);
        let fts_hit_count = fts_hits.len();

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
                            top_k,
                            tiers_clean.as_deref(),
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
                                .filter(|h| viewer_check_hit(&h.tier, &h.metadata, viewer))
                                .collect();
                            vhits.truncate(top_k);
                            vector_hit_count = vhits.len();
                            merged_hits = rrf_merge_hits(&fts_hits, &vhits, top_k);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "vector search failed; using FTS results only");
                        }
                    }
                }
            }
        }

        // Filter private tier owners explicitly (belt and suspenders)
        let mut seen = HashSet::new();
        let mut final_hits = Vec::new();
        for h in merged_hits {
            if !viewer_check_hit(&h.tier, &h.metadata, viewer) {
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
            final_hits.push(h);
            if final_hits.len() >= top_k {
                break;
            }
        }

        let val = json!({"hits": final_hits.iter().map(|h| h.to_hit_value()).collect::<Vec<_>>()});
        if final_hits.is_empty() {
            self.negative_cache
                .insert(negative_key, (Instant::now(), val.clone()));
        }
        self.emit_memory_search_event(
            &req,
            &tiers_clean,
            &scopes_clean,
            &kinds_clean,
            prefixes_clean.as_deref(),
            fts_hit_count,
            vector_hit_count,
            final_hits.len(),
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
        let tier = req.tier.trim().to_lowercase();
        if !CANONICAL_TIERS.contains(&tier.as_str()) {
            return Err(BackendError::unprocessable(format!(
                "Unsupported tier: {tier}"
            )));
        }
        let ws = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let requested_user = req
            .user_id
            .as_deref()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty());

        if tier == "stm" {
            let raw_conv = req.conversation_id.as_deref().unwrap_or("");
            if raw_conv.trim().is_empty() {
                return Err(BackendError::unprocessable(
                    "stm read requires conversation_id",
                ));
            }
            let conv_id = validate_private_id(raw_conv, "conversation_id")?;
            let owner = resolve_private_owner(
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
                if let Ok(text) = std::fs::read_to_string(safe_workspace_path(&ws, &rel)?) {
                    for entry in iter_entries(&text) {
                        let meta_owner = entry
                            .metadata
                            .get("user_id")
                            .map(value_as_python_str)
                            .unwrap_or_default();
                        if (!owner.is_empty() && meta_owner != owner)
                            || !actor_can_read_private(
                                &req.actor_user_id,
                                req.actor_role.as_deref(),
                                meta_owner.trim(),
                            )
                        {
                            continue;
                        }
                        let raw_summary = entry
                            .metadata
                            .get("stm_summary")
                            .cloned()
                            .unwrap_or(Value::Null);
                        if let Some(summary) = raw_summary.as_object() {
                            if python_truthy(&raw_summary) {
                                let mut merged = summary.clone();
                                // Preserve legacy structured summary fields verbatim, but guarantee a
                                // text field so format_stm_section / SDK _format_stm_context can render
                                // summaries that only carry e.g. round_id/user_request metadata.
                                let has_text = [
                                    "final_answer",
                                    "summary",
                                    "conversation_summary",
                                    "content",
                                    "snippet",
                                ]
                                .iter()
                                .any(|k| merged.get(*k).is_some_and(python_truthy));
                                let body = entry.content.trim();
                                if !has_text && !body.is_empty() {
                                    merged.insert("content".into(), json!(body));
                                }
                                items.push(Value::Object(merged));
                                continue;
                            }
                        }
                        // Fallback for plain-content STM writes (no `stm_summary` or empty `{}`):
                        // surface the entry body text instead of an empty `{}` that vanishes from context.
                        let body = entry.content.trim();
                        if !body.is_empty() {
                            items.push(json!({
                                "content": body,
                                "conversation_id": entry.metadata.get("conversation_id").cloned().unwrap_or(Value::Null),
                            }));
                        }
                    }
                    if !items.is_empty() {
                        break;
                    }
                }
            }
            let start = items.len().saturating_sub(last_k);
            return Ok(Value::Array(items.split_off(start)));
        }

        if tier == "wm" {
            let raw_task = req.task_id.as_deref().unwrap_or("");
            if raw_task.trim().is_empty() {
                return Err(BackendError::unprocessable("wm read requires task_id"));
            }
            let task_id = validate_private_id(raw_task, "task_id")?;
            let owner = resolve_private_owner(
                &req.actor_user_id,
                req.actor_role.as_deref(),
                requested_user.as_deref(),
                false,
            )?;
            let mut candidate_rels = Vec::new();
            if !owner.is_empty() {
                candidate_rels.push(format!(
                    "wm/{}/{}.md",
                    safe_pref_path_part(&owner, "_global"),
                    safe_path_part(&task_id, "task_id", 48)
                ));
            }
            candidate_rels.push(format!("wm/{task_id}.md"));
            let mut found: Option<(PathBuf, String, String)> = None;
            for rel in candidate_rels {
                let abs = safe_workspace_path(&ws, &rel)?;
                if let Ok(text) = std::fs::read_to_string(&abs) {
                    found = Some((abs, rel, text));
                    break;
                }
            }
            let Some((abs, rel, text)) = found else {
                return Ok(Value::Null);
            };
            let entries = iter_entries(&text);
            if let Some(latest) = entries.last() {
                let meta_owner = latest
                    .metadata
                    .get("user_id")
                    .map(value_as_python_str)
                    .unwrap_or_default();
                if (!owner.is_empty() && meta_owner.trim() != owner)
                    || !actor_can_read_private(
                        &req.actor_user_id,
                        req.actor_role.as_deref(),
                        meta_owner.trim(),
                    )
                {
                    return Err(BackendError::forbidden("memory user scope denied"));
                }
                if wm_expires_at_s_elapsed(&latest.metadata) {
                    let _ = std::fs::remove_file(&abs);
                    if let Ok(index) = self.index_for(&ws) {
                        let _ = index.remove_by_path(&rel);
                    } else {
                        self.invalidate(&req.tenant_id, &req.workspace_id);
                    }
                    self.invalidate(&req.tenant_id, &req.workspace_id);
                    return Ok(Value::Null);
                }
                if let Some(state) = latest.metadata.get("state") {
                    if state.is_object() {
                        return Ok(state.clone());
                    }
                }
            }
            for entry in entries.iter().rev() {
                if let Some(block) = first_json_code_block(&entry.content) {
                    return Ok(Value::Object(block));
                }
            }
            return Ok(Value::Null);
        }

        if tier == "preferences" {
            let user_id = resolve_private_owner(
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
                    if let Ok(text) = std::fs::read_to_string(safe_workspace_path(&ws, &rel)?) {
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
                            if meta.get("tier").and_then(|v| v.as_str()) != Some("preferences") {
                                continue;
                            }
                            if meta.get("key").and_then(|v| v.as_str()) != Some(key.as_str()) {
                                continue;
                            }
                            best = meta.get("value").cloned();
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
            // Python `latest: dict[str, Any] = {}` preserves insertion position on
            // key overwrite; Rust's Map is preserve_order but `insert` also preserves
            // existing key position, so we track keys in a Vec and rebuild explicitly.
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
                            if meta.get("tier").and_then(|v| v.as_str()) != Some("preferences") {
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
                            let k = meta
                                .get("key")
                                .map(value_as_python_str)
                                .unwrap_or_default()
                                .trim()
                                .to_string();
                            if !k.is_empty() {
                                let val = meta.get("value").cloned().unwrap_or(Value::Null);
                                if let Some(existing) = latest.iter_mut().find(|(ek, _)| *ek == k) {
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
            let mut out = Map::new();
            for (k, v) in latest {
                out.insert(k, v);
            }
            return Ok(Value::Object(out));
        }

        if tier == "graph" {
            let query = req.query.as_deref().unwrap_or("").trim();
            if query.is_empty() {
                return Err(BackendError::unprocessable("graph read requires query"));
            }
            return self
                .search_inner(SearchRequest {
                    tenant_id: req.tenant_id,
                    workspace_id: req.workspace_id,
                    query: query.to_string(),
                    top_k: req.top_k.or(req.limit).unwrap_or(5),
                    tiers: Some(vec!["graph".into()]),
                    scopes: req.scopes,
                    memory_kinds: Some(vec!["kg_relation".into()]),
                    path_prefixes: Some(vec!["graph/relations/".into()]),
                    actor_user_id: None,
                    actor_role: None,
            ..Default::default()})
                .await;
        }
        Err(BackendError::unprocessable(
            "semantic memories are read through search",
        ))
    }

    fn get_inner(&self, req: GetRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let ws = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let rel = req.path.trim().trim_start_matches('/').replace('\\', "/");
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
        let out_text = if req.start_line.is_some() || req.max_lines.is_some() {
            let s = req.start_line.unwrap_or(1);
            let m = req.max_lines.unwrap_or(200);
            if s <= 0 || m <= 0 {
                return Err(BackendError::unprocessable("Invalid start_line/max_lines"));
            }
            let lines: Vec<&str> = text.lines().collect();
            let start = (s - 1).max(0) as usize;
            let end = start.saturating_add(m as usize);
            if start >= lines.len() {
                String::new()
            } else {
                lines[start..end.min(lines.len())].join("\n")
            }
        } else {
            text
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

    #[allow(clippy::too_many_arguments)]
    async fn best_effort_neo4j_upsert(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        scope: &str,
        subject: &str,
        relation: &str,
        obj: &str,
        entry_id: &str,
        source_path: &str,
        source_line: i64,
    ) {
        if !graph_flag_enabled() {
            return;
        }
        let Some(stmt) = build_neo4j_graph_statement(
            tenant_id,
            workspace_id,
            scope,
            subject,
            relation,
            obj,
            entry_id,
            source_path,
            source_line,
        ) else {
            return;
        };
        let uri = std::env::var("NEO4J_URI")
            .or_else(|_| std::env::var("NEO4J_HTTP_BASE_URL"))
            .unwrap_or_default()
            .trim()
            .to_string();
        let user = std::env::var("NEO4J_USER")
            .unwrap_or_else(|_| "neo4j".to_string())
            .trim()
            .to_string();
        let password = std::env::var("NEO4J_PASSWORD")
            .unwrap_or_else(|_| "password".to_string())
            .trim()
            .to_string();
        if uri.is_empty() || user.is_empty() || password.is_empty() {
            tracing::warn!("graph enabled but neo4j config missing; skipping");
            return;
        }
        let http_base = match neo4j_http_base_url() {
            Some(b) => b,
            None => {
                tracing::warn!("graph enabled but neo4j HTTP base could not be derived; skipping");
                return;
            }
        };
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(6))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "neo4j client build failed");
                return;
            }
        };
        let body = json!({"statements": [stmt]});
        match client
            .post(&http_base)
            .basic_auth(&user, Some(&password))
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(val) = resp.json::<Value>().await {
                    if val
                        .get("errors")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        tracing::warn!(errors = %val["errors"], "neo4j cypher error; continuing");
                    }
                }
            }
            Ok(resp) => {
                tracing::warn!(status = %resp.status(), "neo4j upsert HTTP error; continuing (derived index)");
            }
            Err(e) => {
                tracing::warn!(error = %e, "neo4j upsert failed; continuing (derived index)");
            }
        }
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
                    safe_workspace_path(&ws, p)
                        .map(|abs| {
                            if !abs.exists() {
                                return false;
                            }
                            std::fs::read_to_string(&abs)
                                .ok()
                                .map(|t| {
                                    iter_entries(&t).iter().any(|e| {
                                        e.metadata.get("id").and_then(|v| v.as_str()) == Some(id)
                                    })
                                })
                                .unwrap_or(false)
                        })
                        .unwrap_or(false)
                })
                .or_else(|| {
                    for file in list_md_files(&ws) {
                        let Ok(text) = std::fs::read_to_string(&file) else {
                            continue;
                        };
                        if iter_entries(&text)
                            .iter()
                            .any(|e| e.metadata.get("id").and_then(|v| v.as_str()) == Some(id))
                        {
                            if let Ok(r) = file.strip_prefix(&ws) {
                                return Some(r.to_string_lossy().replace('\\', "/"));
                            }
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
                let meta_s = serde_json::to_string(&e.metadata).unwrap_or_default();
                keep.push(format!("<!-- am:entry {meta_s} -->\n{}\n", e.content));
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
                    let id = entry
                        .metadata
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let mut input = DocInput {
                        doc_key: if id.is_empty() {
                            format!("{rel}:{}", entry.start_line)
                        } else {
                            format!("{id}::{}", Uuid::new_v4().simple())
                        },
                        path: rel.clone(),
                        line: entry.start_line,
                        entry_id: if id.is_empty() { None } else { Some(id) },
                        tier: entry
                            .metadata
                            .get("tier")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        scope: entry
                            .metadata
                            .get("scope")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        memory_kind: entry
                            .metadata
                            .get("memory_kind")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        created_at: entry
                            .metadata
                            .get("created_at")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        content: entry.content,
                        metadata: entry.metadata,
                        vector: None,
                    };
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
        let all_files = list_md_files(&ws);
        let size_of = |files: &[PathBuf]| -> u64 {
            files
                .iter()
                .filter_map(|p| std::fs::metadata(p).ok().map(|m| m.len()))
                .sum()
        };
        let count_entries = |files: &[PathBuf]| -> usize {
            files
                .iter()
                .filter_map(|p| std::fs::read_to_string(p).ok())
                .map(|t| iter_entries(&t).len())
                .sum()
        };
        let stm: Vec<_> = all_files
            .iter()
            .filter(|p| p.starts_with(ws.join("stm")))
            .cloned()
            .collect();
        let wm: Vec<_> = all_files
            .iter()
            .filter(|p| p.starts_with(ws.join("wm")))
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
        let graph: Vec<_> = all_files
            .iter()
            .filter(|p| p.starts_with(ws.join("graph/relations")))
            .cloned()
            .collect();
        let mut nodes = HashSet::new();
        let mut edges = 0usize;
        for p in &graph {
            if let Ok(text) = std::fs::read_to_string(p) {
                for e in iter_entries(&text) {
                    let s = e
                        .metadata
                        .get("subject")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let r = e
                        .metadata
                        .get("relation")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let o = e.metadata.get("obj").and_then(|v| v.as_str()).unwrap_or("");
                    if !s.is_empty() && !r.is_empty() && !o.is_empty() {
                        edges += 1;
                        nodes.insert(s.to_string());
                        nodes.insert(o.to_string());
                    }
                }
            }
        }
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
            "stm": {"count": count_entries(&stm), "size_bytes": size_of(&stm)},
            "wm": {"count": wm.len(), "size_bytes": size_of(&wm)},
            "ltm": {"count": count_entries(&prefs) + count_entries(&daily), "size_bytes": size_of(&prefs) + size_of(&daily)},
            "knowledge_graph": {"nodes": nodes.len(), "edges": edges, "size_bytes": size_of(&graph)},
            "graph_enabled": std::env::var("AGENT_MEMORY_GRAPH_ENABLED")
                .unwrap_or_default()
                .trim()
                .to_string(),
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
            "graph_enabled": std::env::var("AGENT_MEMORY_GRAPH_ENABLED")
                .unwrap_or_default()
                .trim()
                .to_string(),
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
                    let tenant_id = req_c.tenant_id.clone();
                    let workspace_id = req_c.workspace_id.clone();
                    let actor_user_id = req_c.actor_user_id.clone();
                    let actor_role = req_c.actor_role.clone();
                    let started = std::time::Instant::now();
                    let kind = q.kind.trim().to_lowercase();
                    let out: Result<Value, BackendError> = match kind.as_str() {
                        "read" => {
                            self.read(ReadRequest {
                                tenant_id,
                                workspace_id,
                                tier: q.tier.clone().unwrap_or_else(|| "semantic".into()),
                                conversation_id: q.conversation_id.clone(),
                                task_id: q.task_id.clone(),
                                user_id: q.user_id.clone(),
                                key: q.key.clone(),
                                query: q.query.clone(),
                                limit: q.limit,
                                top_k: q.top_k,
                                scopes: q.scopes.clone(),
                                actor_user_id,
                                actor_role,
            ..Default::default()})
                            .await
                        }
                        "search" => {
                            let tiers = q.tiers.clone().or_else(|| q.tier.clone().map(|t| vec![t]));
                            self.search(SearchRequest {
                                tenant_id,
                                workspace_id,
                                query: q.query.clone().unwrap_or_default(),
                                top_k: q.top_k.unwrap_or(5).max(1),
                                tiers,
                                scopes: q.scopes.clone(),
                                memory_kinds: q.memory_kinds.clone(),
                                path_prefixes: q.path_prefixes.clone(),
                                actor_user_id,
                                actor_role,
            ..Default::default()})
                            .await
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

fn python_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn positive_int_or_none(v: &Value) -> Option<i64> {
    let out = match v {
        Value::Null => return None,
        Value::Bool(b) => {
            if *b {
                1
            } else {
                0
            }
        }
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else {
                let f = n.as_f64()?;
                if !f.is_finite() || f.trunc() > i64::MAX as f64 || f.trunc() < i64::MIN as f64 {
                    return None;
                }
                f.trunc() as i64
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                return None;
            }
            t.parse::<i64>().ok()?
        }
        _ => return None,
    };
    if out <= 0 {
        None
    } else {
        Some(out)
    }
}

fn validate_private_id(value: &str, field: &str) -> Result<String, BackendError> {
    let text = value.trim();
    if text.is_empty()
        || text.len() > 200
        || text == "."
        || text == ".."
        || text
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '\0' | '\r' | '\n'))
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
    let r = role.unwrap_or("user").trim().to_lowercase();
    PRIVILEGED_ROLES.contains(&r.as_str())
}

fn actor_can_read_private(actor_user_id: &Option<String>, role: Option<&str>, owner: &str) -> bool {
    if is_privileged(actor_user_id, role) {
        return true;
    }
    !actor_user_id.as_deref().unwrap_or("").is_empty() && actor_user_id.as_deref() == Some(owner)
}

fn resolve_private_owner(
    actor_user_id: &Option<String>,
    role: Option<&str>,
    requested: Option<&str>,
    for_write: bool,
) -> Result<String, BackendError> {
    let requested = requested.unwrap_or("").trim();
    let actor = actor_user_id.as_deref().unwrap_or("").trim();
    if !is_privileged(actor_user_id, role) {
        if actor.is_empty() || (!requested.is_empty() && requested != actor) {
            return Err(BackendError::forbidden("memory user scope denied"));
        }
        return Ok(actor.to_string());
    }
    let owner = if !requested.is_empty() {
        requested
    } else {
        actor
    };
    if owner.is_empty() && for_write {
        return Err(BackendError::unprocessable(
            "user_id required for private memory",
        ));
    }
    Ok(owner.to_string())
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

fn coerce_wm_state(state: Option<&Value>) -> Map<String, Value> {
    match state {
        Some(Value::Object(m)) => m.clone(),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                return Map::new();
            }
            match serde_json::from_str::<Value>(t) {
                Ok(Value::Object(m)) => m,
                Ok(other) => {
                    let mut m = Map::new();
                    m.insert("value".into(), other);
                    m
                }
                Err(_) => {
                    let mut m = Map::new();
                    m.insert("raw".into(), Value::String(s.clone()));
                    m
                }
            }
        }
        Some(other) => {
            let mut m = Map::new();
            m.insert("value".into(), other.clone());
            m
        }
        None => Map::new(),
    }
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

fn display_value(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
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

/// True when a WM entry's `expires_at_s` has elapsed.
/// Python `file_first.py` only inspects `expires_at_s` for `tier == "wm"` reads
/// (never on `ttl_s` directly, never for non-WM tiers).
pub fn entry_expired(metadata: &Map<String, Value>) -> bool {
    if metadata.get("tier").and_then(Value::as_str) != Some("wm") {
        return false;
    }
    wm_expires_at_s_elapsed(metadata)
}

fn wm_expires_at_s_elapsed(metadata: &Map<String, Value>) -> bool {
    if let Some(raw_exp) = metadata.get("expires_at_s").filter(|v| !v.is_null()) {
        let exp = match raw_exp {
            Value::Number(n) => n.as_f64(),
            Value::String(s) => s.trim().parse::<f64>().ok(),
            Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
            _ => None,
        };
        if let Some(exp) = exp {
            return now_secs_f64() >= exp;
        }
        // Python `except Exception: expired = False` for non-numeric expires_at_s.
        return false;
    }
    false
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

fn graph_flag_enabled() -> bool {
    std::env::var("AGENT_MEMORY_GRAPH_ENABLED")
        .ok()
        .map(|s| {
            matches!(
                s.trim().to_lowercase().as_str(),
                "1" | "true" | "yes" | "y" | "on"
            )
        })
        .unwrap_or(false)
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
fn sha1_hex(data: &[u8]) -> String {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = data.to_vec();
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());
    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (i, bytes) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }
    let mut out = String::with_capacity(40);
    for v in h {
        out.push_str(&format!("{v:08x}"));
    }
    out
}

#[allow(clippy::too_many_arguments)]
pub fn build_neo4j_graph_statement(
    tenant_id: &str,
    workspace_id: &str,
    scope: &str,
    subject: &str,
    relation: &str,
    obj: &str,
    entry_id: &str,
    source_path: &str,
    source_line: i64,
) -> Option<Value> {
    let norm = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    let subject = norm(subject);
    let relation = norm(relation);
    let obj = norm(obj);
    let source_path = norm(source_path).replace('\\', "/");
    if subject.is_empty() || relation.is_empty() || obj.is_empty() {
        return None;
    }
    for value in [&subject, &relation, &obj] {
        if value.contains('\n') || value.contains('\r') || value.chars().count() > 512 {
            return None;
        }
    }
    if source_path.is_empty() {
        return None;
    }
    let raw = format!(
        "{tenant_id}|{workspace_id}|{scope}|{subject}|{relation}|{obj}|{source_path}|{source_line}|{entry_id}"
    );
    let rel_id = sha1_hex(raw.as_bytes());
    let cypher = "\n        MERGE (s:Entity {tenant_id:$tenant_id, workspace_id:$workspace_id, scope:$scope, name:$subject})\n        MERGE (o:Entity {tenant_id:$tenant_id, workspace_id:$workspace_id, scope:$scope, name:$obj})\n        MERGE (s)-[r:REL {tenant_id:$tenant_id, workspace_id:$workspace_id, scope:$scope, rel_id:$rel_id}]->(o)\n        SET r.predicate=$relation, r.entry_id=$entry_id, r.source_path=$source_path, r.source_line=$source_line\n        ";
    Some(json!({
        "statement": cypher,
        "parameters": {
            "tenant_id": tenant_id,
            "workspace_id": workspace_id,
            "scope": scope,
            "subject": subject,
            "relation": relation,
            "obj": obj,
            "entry_id": entry_id,
            "source_path": source_path,
            "source_line": source_line,
            "rel_id": rel_id,
        }
    }))
}

/// Resolve Neo4j HTTP transactional commit URL.
/// - `NEO4J_HTTP_BASE_URL` is used verbatim (minus trailing `/`) as base; if it
///   already ends in `/tx/commit` it is used directly, otherwise `/db/neo4j/tx/commit`
///   is appended (or `/neo4j/db/neo4j/tx/commit` when base has no `/db/neo4j` and came
///   from a bare host root? No: explicit `/db/neo4j/tx/commit` is standard Neo4j HTTP API).
fn neo4j_http_base_url() -> Option<String> {
    if let Ok(raw) = std::env::var("NEO4J_HTTP_BASE_URL") {
        let trimmed = raw.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            if trimmed.ends_with("/tx/commit") {
                return Some(trimmed.to_string());
            }
            if trimmed.ends_with("/db/neo4j") {
                return Some(format!("{trimmed}/tx/commit"));
            }
            if trimmed.ends_with("/neo4j") {
                return Some(format!("{trimmed}/db/neo4j/tx/commit"));
            }
            return Some(format!("{trimmed}/db/neo4j/tx/commit"));
        }
    }
    let uri = std::env::var("NEO4J_URI").ok()?;
    let t = uri.trim().trim_end_matches('/');
    if t.is_empty() {
        return None;
    }
    if let Some(rest) = t.strip_prefix("http://") {
        let host_port = rest.split('/').next().unwrap_or(rest);
        let host_only = host_port.split(':').next().unwrap_or(host_port);
        return Some(format!("http://{host_only}:7474/db/neo4j/tx/commit"));
    }
    if let Some(rest) = t.strip_prefix("https://") {
        let host_port = rest.split('/').next().unwrap_or(rest);
        let host_only = host_port.split(':').next().unwrap_or(host_port);
        return Some(format!("https://{host_only}:7473/db/neo4j/tx/commit"));
    }
    let without_scheme = t
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(t.as_ref());
    let host_only = without_scheme
        .split('/')
        .next()
        .unwrap_or(without_scheme)
        .split(':')
        .next()
        .unwrap_or("127.0.0.1");
    Some(format!("http://{host_only}:7474/db/neo4j/tx/commit"))
}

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
    fn sha1_known_vector() {
        assert_eq!(sha1_hex(b"abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(sha1_hex(b""), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
    }

    #[test]
    fn neo4j_statement_and_rel_id_match_python_reference() {
        let stmt = build_neo4j_graph_statement(
            "t",
            "w",
            "project",
            "  Alice  ",
            "works at",
            "Acme Corp",
            "e123",
            "memory\\2027-01-01.md",
            5,
        )
        .unwrap();
        assert_eq!(
            stmt["parameters"]["rel_id"],
            json!("14d5134745496865157d6134ecf18dec7e9648a0")
        );
        assert_eq!(
            stmt["parameters"]["source_path"],
            json!("memory/2027-01-01.md")
        );
        assert_eq!(stmt["parameters"]["subject"], json!("Alice"));
        assert_eq!(stmt["parameters"]["source_line"], json!(5));
        assert!(stmt["statement"]
            .as_str()
            .unwrap()
            .contains("MERGE (s:Entity {tenant_id:$tenant_id, workspace_id:$workspace_id, scope:$scope, name:$subject})"));
        assert!(build_neo4j_graph_statement("t", "w", "s", "", "r", "o", "e", "p.md", 1).is_none());
        assert!(
            build_neo4j_graph_statement("t", "w", "s", "a", "r", "b", "e", "p.md", 1)
                .map(|v| v["parameters"]["rel_id"].as_str().unwrap().len())
                .unwrap_or(0)
                == 40
        );
        let long_s = "a".repeat(513);
        assert!(
            build_neo4j_graph_statement("t", "w", "s", &long_s, "r", "b", "e", "p.md", 1).is_none()
        );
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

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
    sync::{Arc, OnceLock, Weak},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::sync::mpsc;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};
use uuid::Uuid;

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
    line_counts: DashMap<String, LineCacheEntry>,
    generation: DashMap<String, u64>,
    stats_cache: DashMap<String, (u64, Value)>,
    negative_cache: DashMap<String, (Instant, Value)>,
    query_vec_cache: DashMap<String, (Instant, Vec<f32>)>,
    commit_tx: OnceLock<mpsc::Sender<CommitJob>>,
    embedder: Arc<amf_clients::JinaClient>,
    vector_enabled_for_test: bool,
}

const QUERY_VECTOR_TTL: Duration = Duration::from_secs(60);
const QUERY_VECTOR_CACHE_MAX_ENTRIES: usize = 4096;
const DEFAULT_EMBEDDING_TIMEOUT_MS: u64 = 900;

pub fn embedding_timeout_ms_from(raw: Option<&str>) -> u64 {
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .unwrap_or(DEFAULT_EMBEDDING_TIMEOUT_MS)
        .clamp(100, 5000)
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
            let key = path.to_string_lossy().to_string();
            let idx = if let Some(i) = self.indexes.get(&key) {
                i.value().clone()
            } else {
                let opened = Arc::new(
                    WorkspaceIndex::open(&path)
                        .map_err(|e| BackendError::internal(format!("index open: {e}")))?,
                );
                self.indexes.insert(key.clone(), opened.clone());
                opened
            };
            self.reconcile_index(&path, &idx)?;
            self.invalidate_path(&path);
            reconciled += 1;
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
        let vec = match tokio::time::timeout(embedding_timeout(), emb.embed(query)).await {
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
        Ok(root)
    }

    fn index_for(&self, ws_root: &Path) -> Result<Arc<WorkspaceIndex>, BackendError> {
        let key = ws_root.to_string_lossy().to_string();
        if let Some(i) = self.indexes.get(&key) {
            return Ok(i.value().clone());
        }
        let sqlite_path = ws_root.join(".index").join("index.sqlite");
        if !sqlite_path.exists() {
            // Remove orphaned WAL/SHM sidecars so a recreated SQLite file never
            // attaches a WAL from a deleted database generation.
            for suffix in ["-wal", "-shm"] {
                let mut sidecar = sqlite_path.as_os_str().to_owned();
                sidecar.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(sidecar));
            }
        }
        let idx = Arc::new(
            WorkspaceIndex::open(ws_root)
                .map_err(|e| BackendError::internal(format!("index open: {e}")))?,
        );
        self.reconcile_index(ws_root, &idx)?;
        self.indexes.insert(key, idx.clone());
        Ok(idx)
    }

    /// Rebuild the derived index from Markdown files whenever it is missing,
    /// stale on disk, or has no indexed docs despite Markdown files on disk.
    fn reconcile_index(
        &self,
        ws_root: &Path,
        idx: &Arc<WorkspaceIndex>,
    ) -> Result<(), BackendError> {
        let index_missing = !idx.sqlite_path().exists();
        let stale = idx.index_is_stale(ws_root);
        let empty_with_files = idx.is_empty_with_files(ws_root);
        if !index_missing && !stale && !empty_with_files {
            return Ok(());
        }
        tracing::warn!(
            workspace = %ws_root.display(),
            index_missing,
            stale,
            empty_with_files,
            "reconciling file-first index from Markdown files"
        );
        self.invalidate_path(ws_root);
        idx.rebuild_from_files(ws_root)
            .map_err(|e| BackendError::unavailable(format!("Search index error: {e}")))?;
        Ok(())
    }

    fn invalidate_path(&self, ws_root: &Path) {
        let key = ws_root.to_string_lossy().to_string();
        self.stats_cache.retain(|k, _| !k.starts_with(&key));
        self.negative_cache.retain(|k, _| !k.starts_with(&key));
        self.line_counts.retain(|k, _| !k.starts_with(&key));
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
    }

    /// Normalize TTL metadata for any tier and derive `expires_at_s`.
    fn normalize_ttl_metadata(
        &self,
        metadata: &mut Map<String, Value>,
        strict_wm: bool,
    ) -> Result<(), BackendError> {
        if let Some(ttl) = metadata.get("ttl_s") {
            let ttl_s = ttl
                .as_i64()
                .or_else(|| {
                    if strict_wm {
                        ttl.as_bool().map(|b| if b { 1 } else { 0 })
                    } else {
                        None
                    }
                })
                .or_else(|| {
                    if strict_wm {
                        ttl.as_str().and_then(|s| s.trim().parse().ok())
                    } else {
                        None
                    }
                });
            let n = match ttl_s {
                Some(n) if n > 0 => n,
                _ => {
                    metadata.remove("ttl_s");
                    return if strict_wm {
                        Err(BackendError::unprocessable(
                            "ttl_s must be a positive integer",
                        ))
                    } else {
                        Ok(())
                    };
                }
            };
            metadata.insert("ttl_s".into(), Value::Number(n.into()));
            if metadata
                .get("expires_at_s")
                .and_then(Value::as_f64)
                .is_none()
            {
                metadata.insert("expires_at_s".into(), json!(now_secs_f64() + n as f64));
            }
        }
        Ok(())
    }

    /// Delete expired Markdown files and their derived index entries across all tiers.
    fn purge_expired_files(&self, ws_root: &Path, tenant: &str, workspace: &str) {
        let expired: Vec<(PathBuf, String)> = list_md_files(ws_root)
            .into_iter()
            .filter_map(|path| {
                let Ok(text) = std::fs::read_to_string(&path) else {
                    return None;
                };
                let entries = iter_entries(&text);
                if entries.is_empty() || !entries.iter().all(|e| entry_expired(&e.metadata)) {
                    return None;
                }
                let rel = path
                    .strip_prefix(ws_root)
                    .ok()?
                    .to_string_lossy()
                    .replace('\\', "/");
                Some((path, rel))
            })
            .collect();
        if expired.is_empty() {
            return;
        }
        let Ok(idx) = self.index_for(ws_root) else {
            return;
        };
        for (path, rel) in expired {
            let _ = std::fs::remove_file(&path);
            let _ = idx.remove_by_path(&rel);
        }
        self.invalidate(tenant, workspace);
        self.invalidate_path(ws_root);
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
        opts
            .create(true)
            .read(true)
            .append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            #[cfg(target_os = "macos")]
            opts.custom_flags(0x100);
            #[cfg(target_os = "linux")]
            opts.custom_flags(0o200000);
        }
        let mut file = opts.open(&abs)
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
                    .unwrap_or_else(|| Value::String(content.clone()));
                metadata.insert("key".into(), Value::String(key.clone()));
                metadata.insert("value".into(), value.clone());
                let safe_user = safe_path_part(&user_id, "_global", 32);
                let safe_key = safe_path_part(&key, "preference", 32);
                let rel_path = format!("preferences/{safe_user}/{safe_key}.md");
                let content_md = format!("- {key}: {}", display_value(&value));
                let (out, mut input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content_md,
                    metadata,
                    &req.tenant_id,
                    &req.workspace_id,
                    true,
                )?;
                // Replace path in index so preference overwrite leaves zero stale FTS hits
                let index = self.index_for(&ws_root)?;
                index
                    .remove_by_path(&rel_path)
                    .map_err(BackendError::internal)?;
                input.content = content_md;
                index
                    .upsert_docs(&[input])
                    .map_err(BackendError::internal)?;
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
                let rel_path = format!(
                    "stm/{}/{}.md",
                    safe_path_part(&user_id, "_global", 32),
                    safe_path_part(&conv_id, "conversation_id", 48)
                );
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
                if self.vector_enabled() {
                    let emb = &self.embedder;
                    if let Ok(Ok(vec)) =
                        tokio::time::timeout(Duration::from_millis(800), emb.embed(&content)).await
                    {
                        input.vector = Some(vec);
                    }
                }
                let index = self.index_for(&ws_root)?;
                self.submit_index_commit(&index, vec![], vec![input])
                    .await?;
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
                    safe_path_part(&user_id, "_global", 32),
                    safe_path_part(&task_id, "task_id", 48)
                );
                let (out, input) = self.make_entry(
                    &rel_path,
                    &tier,
                    &scope,
                    &content,
                    metadata,
                    &req.tenant_id,
                    &req.workspace_id,
                    true,
                )?;
                let index = self.index_for(&ws_root)?;
                self.submit_index_commit(&index, vec![rel_path], vec![input])
                    .await?;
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
                if self.vector_enabled() {
                    let emb = &self.embedder;
                    if let Ok(Ok(vec)) =
                        tokio::time::timeout(Duration::from_millis(800), emb.embed(&content)).await
                    {
                        input.vector = Some(vec);
                    }
                }
                let index = self.index_for(&ws_root)?;
                self.submit_index_commit(&index, vec![], vec![input])
                    .await?;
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
                if self.vector_enabled() {
                    let emb = &self.embedder;
                    if let Ok(Ok(vec)) =
                        tokio::time::timeout(Duration::from_millis(800), emb.embed(&content)).await
                    {
                        input.vector = Some(vec);
                    }
                }
                let index = self.index_for(&ws_root)?;
                self.submit_index_commit(&index, vec![], vec![input])
                    .await?;
                self.invalidate(&req.tenant_id, &req.workspace_id);
                Ok(out)
            }
            _ => unreachable!(),
        }
    }

    async fn search_inner(&self, req: SearchRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        if !(1..=100).contains(&req.top_k) {
            return Err(BackendError::unprocessable("top_k must be between 1 and 100"));
        }
        let top_k = req.top_k as usize;
        if req.query.trim().is_empty() {
            return Ok(json!({"hits": []}));
        }
        for p in req.path_prefixes.as_deref().unwrap_or(&[]) {
            if p.split('/').any(|seg| seg == "..") {
                return Err(BackendError::unprocessable(
                    "path_prefixes must stay inside the workspace",
                ));
            }
        }
        let ws_root = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        let viewer = viewer_for(req.actor_user_id.as_deref(), req.actor_role.as_deref());
        self.purge_expired_files(&ws_root, &req.tenant_id, &req.workspace_id);
        let norm_prefixes: Option<Vec<String>> = req.path_prefixes.as_ref().map(|list| {
            list.iter()
                .map(|p| p.trim_start_matches('/').to_string())
                .collect()
        });
        let prefixes_ref = norm_prefixes.as_deref();
        let filters = SearchFilters {
            tiers: req.tiers.as_deref(),
            scopes: req.scopes.as_deref(),
            memory_kinds: req.memory_kinds.as_deref(),
            path_prefixes: prefixes_ref,
            viewer_user_id: viewer,
        };

        let negative_key = format!(
            "{}::{}::{}::{}::{}",
            req.tenant_id,
            req.workspace_id,
            req.query,
            top_k,
            serde_json::to_string(&filters.tiers).unwrap_or_default()
                + &req.actor_user_id.clone().unwrap_or_default()
                + &req.actor_role.clone().unwrap_or_default()
        );
        if let Some(entry) = self.negative_cache.get(&negative_key) {
            if entry.value().0.elapsed() < Duration::from_millis(500) {
                amf_metrics::METRICS.inc_cache("negative", true);
                return Ok(entry.value().1.clone());
            }
        }
        amf_metrics::METRICS.inc_cache("negative", false);

        let index = self.index_for(&ws_root)?;
        let query_vec = self.query_embedding(&req.query).await;
        let mut hits = index.search(&req.query, top_k * 3, &filters, query_vec.as_deref());

        // If empty, try token-level / compact CJK fallback candidates
        if hits.is_empty() {
            for cand in query_fallbacks(&req.query) {
                if cand == req.query {
                    continue;
                }
                let batch = index.search(&cand, top_k * 2, &filters, None);
                for h in batch {
                    if !hits
                        .iter()
                        .any(|x: &LocalHit| x.path == h.path && x.entry_id == h.entry_id)
                    {
                        hits.push(h);
                    }
                }
                if hits.len() >= top_k {
                    break;
                }
            }
        }

        // Filter private tier owners explicitly (belt and suspenders) and re-score graph snippet
        let mut seen = HashSet::new();
        let mut final_hits = Vec::new();
        for h in hits {
            if !viewer_check_hit(&h.tier, &h.metadata, viewer) {
                continue;
            }
            if entry_expired(&h.metadata) {
                continue;
            }
            let k = (
                h.path.clone(),
                h.entry_id.clone().unwrap_or_default(),
                h.snippet.clone(),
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
        Ok(val)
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
        self.purge_expired_files(&ws, &req.tenant_id, &req.workspace_id);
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
            let last_k = req.limit.or(req.top_k).unwrap_or(15).max(1) as usize;
            let mut candidate_rels = Vec::new();
            if !owner.is_empty() {
                candidate_rels.push(format!(
                    "stm/{}/{}.md",
                    safe_path_part(&owner, "_global", 32),
                    safe_path_part(&conv_id, "conversation_id", 48)
                ));
            }
            candidate_rels.push(format!("stm/{conv_id}.md"));
            let mut items = Vec::new();
            for rel in candidate_rels {
                if let Ok(text) = std::fs::read_to_string(safe_workspace_path(&ws, &rel)?) {
                    for entry in iter_entries(&text) {
                        if entry_expired(&entry.metadata) {
                            continue;
                        }
                        let meta_owner = entry
                            .metadata
                            .get("user_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if meta_owner.is_empty()
                            || (!owner.is_empty() && meta_owner != owner)
                            || !actor_can_read_private(
                                &req.actor_user_id,
                                req.actor_role.as_deref(),
                                meta_owner,
                            )
                        {
                            continue;
                        }
                        if let Some(summary) = entry
                            .metadata
                            .get("stm_summary")
                            .and_then(|v| v.as_object())
                        {
                            items.push(Value::Object(summary.clone()));
                        } else {
                            // Python `summary = meta.get("stm_summary") or {}` -> {} when missing.
                            items.push(json!({}));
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
                    safe_path_part(&owner, "_global", 32),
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
                if entry_expired(&latest.metadata) {
                    let _ = std::fs::remove_file(&abs);
                    if let Ok(index) = self.index_for(&ws) {
                        let _ = index.remove_by_path(&rel);
                    }
                    self.invalidate(&req.tenant_id, &req.workspace_id);
                    return Ok(Value::Null);
                }
                let meta_owner = latest
                    .metadata
                    .get("user_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if meta_owner != owner
                    || !actor_can_read_private(
                        &req.actor_user_id,
                        req.actor_role.as_deref(),
                        meta_owner,
                    )
                {
                    return Err(BackendError::forbidden("memory user scope denied"));
                }
                if let Some(state) = latest.metadata.get("state") {
                    if state.is_object() {
                        return Ok(state.clone());
                    }
                }
            }
            for entry in entries.iter().rev().filter(|e| !entry_expired(&e.metadata)) {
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
                        safe_path_part(&user_id, "_global", 32),
                        safe_path_part(&key, "preference", 32)
                    ),
                    format!(
                        "preferences/{}/{}.md",
                        legacy_path_part(&user_id),
                        legacy_path_part(&key)
                    ),
                ];
                for rel in candidates {
                    if let Ok(text) = std::fs::read_to_string(safe_workspace_path(&ws, &rel)?) {
                        let mut best = None;
                        for entry in iter_entries(&text) {
                            if entry_expired(&entry.metadata) {
                                continue;
                            }
                            let meta = entry.metadata;
                            if meta.get("user_id").and_then(|v| v.as_str())
                                != Some(user_id.as_str())
                            {
                                continue;
                            }
                            if meta.get("tier").and_then(|v| v.as_str()) != Some("preferences") {
                                continue;
                            }
                            if meta.get("key").and_then(|v| v.as_str()) != Some(key.as_str()) {
                                continue;
                            }
                            if !actor_can_read_private(
                                &req.actor_user_id,
                                req.actor_role.as_deref(),
                                user_id.as_str(),
                            ) {
                                continue;
                            }
                            best = meta.get("value").cloned();
                        }
                        if best.is_some() {
                            return Ok(best.unwrap_or(Value::Null));
                        }
                    }
                }
                return Ok(Value::Null);
            }
            if user_id.is_empty() {
                if is_privileged(&req.actor_user_id, req.actor_role.as_deref()) {
                    return Ok(Value::Object(Map::new()));
                }
                return Ok(json!({}));
            }
            let cap = req.limit.unwrap_or(50).max(1) as usize;
            let pref_dir = ws
                .join("preferences")
                .join(safe_path_part(&user_id, "_global", 32));
            let mut files = list_md_files(&pref_dir);
            files.sort_by_key(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok());
            let mut sorted_prefs: std::collections::BTreeMap<String, Value> =
                std::collections::BTreeMap::new();
            for p in files {
                if let Ok(text) = std::fs::read_to_string(&p) {
                    for entry in iter_entries(&text) {
                        if entry_expired(&entry.metadata) {
                            continue;
                        }
                        let meta = entry.metadata;
                        if meta.get("tier").and_then(|v| v.as_str()) != Some("preferences") {
                            continue;
                        }
                        if meta.get("user_id").and_then(|v| v.as_str()) != Some(user_id.as_str()) {
                            continue;
                        }
                        if !actor_can_read_private(
                            &req.actor_user_id,
                            req.actor_role.as_deref(),
                            user_id.as_str(),
                        ) {
                            continue;
                        }
                        if let Some(k) = meta.get("key").and_then(|v| v.as_str()) {
                            sorted_prefs.insert(
                                k.to_string(),
                                meta.get("value").cloned().unwrap_or(Value::Null),
                            );
                        }
                    }
                }
            }
            let mut out = Map::new();
            for (k, v) in sorted_prefs.into_iter().take(cap) {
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
                    actor_user_id: req.actor_user_id,
                    actor_role: req.actor_role,
                })
                .await;
        }
        Err(BackendError::unprocessable(
            "semantic memories are read through search",
        ))
    }

    fn get_inner(&self, req: GetRequest) -> Result<Value, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        let ws = self.ws_root(&req.tenant_id, &req.workspace_id)?;
        self.purge_expired_files(&ws, &req.tenant_id, &req.workspace_id);
        let rel = req.path.trim().trim_start_matches('/').replace('\\', "/");
        let abs = safe_workspace_path(&ws, &rel)?;
        let text = read_regular_no_symlink(&abs)?;
        let tier = rel.split('/').next().unwrap_or("").to_lowercase();
        if iter_entries(&text)
            .iter()
            .all(|e| entry_expired(&e.metadata))
        {
            return Err(BackendError::not_found("Not found"));
        }
        let entries = iter_entries(&text);
        if !entries_visible_to_actor(&entries, &tier, &req.actor_user_id, req.actor_role.as_deref()) {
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
            let index = self.index_for(&ws)?;
            rel = index
                .path_for_entry_id(id)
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
        let actor = req.actor_user_id.as_deref().unwrap_or("");
        let tier = rel.split('/').next().unwrap_or("").to_lowercase();
        if !privileged && !entries_visible_to_actor(&entries, &tier, &req.actor_user_id, req.actor_role.as_deref()) {
            return Err(BackendError::forbidden("memory user scope denied"));
        }
        if req.key.is_none() && req.entry_id.is_none() {
            std::fs::remove_file(&abs).map_err(|e| BackendError::internal(e.to_string()))?;
            self.index_for(&ws)?
                .remove_by_path(&rel)
                .map_err(BackendError::internal)?;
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
                    let _ = self.index_for(&ws)?.delete_doc_key(
                        e.metadata.get("id").and_then(|v| v.as_str()).unwrap_or(""),
                    );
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
                self.index_for(&ws)?
                    .remove_by_path(&rel)
                    .map_err(BackendError::internal)?;
            } else {
                let joined = keep.join("\n");
                std::fs::write(&abs, joined.as_bytes())
                    .map_err(|e| BackendError::internal(e.to_string()))?;
                self.line_counts.remove(&abs.to_string_lossy().to_string());
                let index = self.index_for(&ws)?;
                index.remove_by_path(&rel).map_err(BackendError::internal)?;
                let mut docs = Vec::new();
                for entry in iter_entries(&joined) {
                    let id = entry
                        .metadata
                        .get("id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if id.is_empty() {
                        continue;
                    }
                    docs.push(DocInput {
                        doc_key: id.clone(),
                        path: rel.clone(),
                        line: entry.start_line,
                        entry_id: Some(id),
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
                    });
                }
                index.upsert_docs(&docs).map_err(BackendError::internal)?;
            }
        }
        self.invalidate(&req.tenant_id, &req.workspace_id);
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
        if !self.config.rebuild_enabled {
            return Err(BackendError::forbidden("Index rebuild disabled"));
        }
        let _guard = self.lock_ws(tenant_id, workspace_id).await;
        let ws = self.ws_root(tenant_id, workspace_id)?;
        let count = self
            .index_for(&ws)?
            .rebuild_from_files(&ws)
            .map_err(|e| BackendError::unavailable(format!("Search index error: {e}")))?;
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
        let mut results = Vec::with_capacity(req.queries.len());
        for q in &req.queries {
            let started = std::time::Instant::now();
            let kind = q.kind.trim().to_lowercase();
            let out: Result<Value, BackendError> = match kind.as_str() {
                "read" => {
                    self.read(ReadRequest {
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
                        actor_user_id: req.actor_user_id.clone(),
                        actor_role: req.actor_role.clone(),
                    })
                    .await
                }
                "search" => {
                    let tiers = q.tiers.clone().or_else(|| q.tier.clone().map(|t| vec![t]));
                    self.search(SearchRequest {
                        tenant_id: req.tenant_id.clone(),
                        workspace_id: req.workspace_id.clone(),
                        query: q.query.clone().unwrap_or_default(),
                        top_k: q.top_k.unwrap_or(5).max(1),
                        tiers,
                        scopes: q.scopes.clone(),
                        memory_kinds: q.memory_kinds.clone(),
                        path_prefixes: q.path_prefixes.clone(),
                        actor_user_id: req.actor_user_id.clone(),
                        actor_role: req.actor_role.clone(),
                    })
                    .await
                }
                other => Err(BackendError::bad_request(format!(
                    "unsupported retrieve kind {other:?}; expected read or search"
                ))),
            };
            let latency_ms = started.elapsed().as_secs_f64() * 1000.0;
            match out {
                Ok(data) => results.push(RetrieveItemResult {
                    name: q.name.clone(),
                    ok: true,
                    data: Some(data),
                    error: None,
                    latency_ms: Some(latency_ms),
                }),
                Err(e) => results.push(RetrieveItemResult {
                    name: q.name.clone(),
                    ok: false,
                    data: None,
                    error: Some(json!({"status": e.status, "detail": e.detail})),
                    latency_ms: Some(latency_ms),
                }),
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
    let text = value.trim();
    if text.is_empty() {
        return "unknown".into();
    }
    let re = Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap();
    let safe_raw = re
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
    let text = value.trim();
    let digest = hex_sha256(text.as_bytes());
    let re = Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap();
    let raw = re.replace_all(text, "_");
    let trimmed = raw.trim_matches(|c| matches!(c, '.' | '_' | '-'));
    let prefix: String = trimmed.chars().take(prefix_len).collect();
    let prefix = if prefix.is_empty() {
        fallback.to_string()
    } else {
        prefix
    };
    format!("{prefix}--{}", &digest[..32])
}

fn legacy_path_part(value: &str) -> String {
    let re = Regex::new(r"[^a-zA-Z0-9_.-]+").unwrap();
    let s = re.replace_all(value.trim(), "_");
    let t = s.trim_matches(|c| matches!(c, '.' | '_'));
    let out: String = t.chars().take(96).collect();
    if out.is_empty() {
        "_global".into()
    } else {
        out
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
        #[cfg(target_os = "macos")]
        opts.custom_flags(0x100);
        #[cfg(target_os = "linux")]
        opts.custom_flags(0o200000);
    }
    let mut file = opts
        .open(abs)
        .map_err(|e| BackendError::internal(e.to_string()))?;
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut file, &mut buf)
        .map_err(|e| BackendError::internal(e.to_string()))?;
    Ok(buf)
}

fn entries_visible_to_actor(entries: &[amf_index::ParsedEntry], path_tier: &str, actor_user_id: &Option<String>, actor_role: Option<&str>) -> bool {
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
        if PRIVATE_TIERS.contains(&entry_tier.as_str()) {
            if actor.is_empty()
                || e.metadata.get("user_id").and_then(|v| v.as_str()) != Some(actor)
            {
                return false;
            }
        }
    }
    true
}

pub fn normalize_pref_key(key: &str) -> String {
    let mut s = key.trim().to_lowercase();
    s = Regex::new(r"[\s\-]+")
        .unwrap()
        .replace_all(&s, "_")
        .into_owned();
    // Keep Unicode letters (including CJK) and numbers instead of stripping them to empty.
    s = Regex::new(r"[^\p{L}\p{N}_]")
        .unwrap()
        .replace_all(&s, "")
        .into_owned();
    s = Regex::new(r"_+")
        .unwrap()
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

/// True when an entry's TTL has elapsed.
/// `expires_at_s` is authoritative; otherwise `created_at + ttl_s` is used when
/// `created_at` is present, and a bare `ttl_s` with neither timestamp fails closed
/// (local writes always derive `expires_at_s` at write time).
pub fn entry_expired(metadata: &Map<String, Value>) -> bool {
    if let Some(exp) = metadata.get("expires_at_s").and_then(|v| {
        v.as_f64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    }) {
        return now_secs_f64() >= exp;
    }
    if let Some(ttl) = metadata.get("ttl_s").and_then(|v| {
        v.as_i64()
            .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
    }) {
        if ttl <= 0 {
            return true;
        }
        if let Some(created) = metadata.get("created_at") {
            let created_s = created.as_f64().or_else(|| {
                created
                    .as_str()
                    .and_then(|s| chrono::DateTime::parse_from_rfc3339(s.trim()).ok())
                    .map(|dt| dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9)
            });
            if let Some(ts) = created_s {
                return now_secs_f64() >= ts + ttl as f64;
            }
        }
        return true;
    }
    false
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

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

use crate::job::DistillJob;
use crate::queue::{process_worker_id_pub, DistillQueue, EnqueueResult};
use crate::settings::DistillSettings;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedEntry {
    job: DistillJob,
    lease_owner: String,
    lease_until_s: f64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct LocalSnapshot {
    #[serde(default)]
    queue: VecDeque<DistillJob>,
    #[serde(default)]
    dedupe: HashMap<String, f64>,
    #[serde(default)]
    processing: HashMap<String, VecDeque<PersistedEntry>>,
    #[serde(default)]
    results: HashMap<String, Value>,
    #[serde(default)]
    results_expiry: HashMap<String, f64>,
    #[serde(default)]
    dlq: Vec<DistillJob>,
}

/// File-backed (`LocalDistillQueue::open`) or purely in-memory (`LocalDistillQueue::new`)
/// distill queue. Works with zero external Redis and persists across process restarts.
pub struct LocalDistillQueue {
    settings: DistillSettings,
    path: Option<PathBuf>,
    inner: Mutex<LocalSnapshot>,
}

fn now_s() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn lease_ttl_s(settings: &DistillSettings) -> f64 {
    settings.worker_lease_ttl_s.max(30) as f64
}

impl LocalDistillQueue {
    pub fn new(settings: DistillSettings) -> Self {
        Self {
            settings,
            path: None,
            inner: Mutex::new(LocalSnapshot::default()),
        }
    }

    pub fn open(path: impl AsRef<Path>, settings: DistillSettings) -> anyhow::Result<Arc<Self>> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut snap = if path.is_file() {
            let raw = std::fs::read(&path)?;
            serde_json::from_slice::<LocalSnapshot>(&raw).unwrap_or_default()
        } else {
            LocalSnapshot::default()
        };
        prune_expired(&mut snap, settings.job_result_ttl_s);
        let q = Arc::new(Self {
            settings,
            path: Some(path),
            inner: Mutex::new(snap),
        });
        Ok(q)
    }

    pub fn from_env(settings: DistillSettings) -> Arc<Self> {
        let path = std::env::var("MEMORY_DISTILL_LOCAL_QUEUE_PATH")
            .ok()
            .or_else(|| std::env::var("DISTILL_LOCAL_QUEUE_PATH").ok())
            .or_else(|| std::env::var("DISTILL_LOCAL_QUEUE_PATH").ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(p) = path {
            if let Ok(q) = Self::open(p, settings.clone()) {
                return q;
            }
        }
        Arc::new(Self::new(settings))
    }

    pub async fn result(&self, job_id: &str) -> Option<Value> {
        let g = self.inner.lock().await;
        g.results.get(job_id).cloned()
    }

    pub async fn dlq_jobs(&self) -> Vec<DistillJob> {
        self.inner.lock().await.dlq.clone()
    }

    fn save_locked(&self, snap: &LocalSnapshot) -> anyhow::Result<()> {
        if let Some(path) = &self.path {
            let tmp = path.with_extension(format!("json.tmp.{}", std::process::id()));
            let data = serde_json::to_vec_pretty(snap)?;
            std::fs::write(&tmp, data)?;
            std::fs::rename(&tmp, path)?;
        }
        Ok(())
    }
}

fn prune_expired(snap: &mut LocalSnapshot, result_ttl_s: i64) {
    let now = now_s();
    snap.dedupe.retain(|_, exp| *exp > now);
    let expired_keys: Vec<String> = snap
        .results_expiry
        .iter()
        .filter(|(_, exp)| **exp > 0.0 && **exp <= now)
        .map(|(k, _)| k.clone())
        .collect();
    for k in expired_keys {
        snap.results.remove(&k);
        snap.results_expiry.remove(&k);
    }
    let _ = result_ttl_s;
}

impl LocalSnapshot {
    fn dedupe_insert(&mut self, job_id: &str, ttl_s: i64) {
        self.dedupe
            .insert(job_id.to_string(), now_s() + ttl_s.max(1) as f64);
    }

    fn store_result(&mut self, job_id: &str, doc: Value, ttl_s: i64) {
        self.results.insert(job_id.to_string(), doc);
        self.results_expiry
            .insert(job_id.to_string(), now_s() + ttl_s.max(1) as f64);
    }
}

#[async_trait]
impl DistillQueue for LocalDistillQueue {
    async fn enqueue_distill_job(&self, job: &DistillJob) -> anyhow::Result<EnqueueResult> {
        if !self.settings.enabled {
            return Ok(EnqueueResult {
                status: "skipped".into(),
                reason: Some("disabled".into()),
                job_id: None,
            });
        }
        let mut g = self.inner.lock().await;
        prune_expired(&mut g, self.settings.job_result_ttl_s);
        if g.dedupe.contains_key(&job.job_id) {
            return Ok(EnqueueResult {
                status: "skipped".into(),
                reason: Some("duplicate".into()),
                job_id: Some(job.job_id.clone()),
            });
        }
        g.dedupe_insert(&job.job_id, self.settings.dedupe_ttl_s);
        g.queue.push_back(job.clone());
        self.save_locked(&g)?;
        Ok(EnqueueResult {
            status: "queued".into(),
            reason: None,
            job_id: Some(job.job_id.clone()),
        })
    }

    async fn pop_distill_job(
        &self,
        timeout_s: u64,
        worker_id: Option<&str>,
    ) -> anyhow::Result<Option<DistillJob>> {
        let wid = process_worker_id_pub(worker_id);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_s);
        loop {
            {
                let mut g = self.inner.lock().await;
                let now = now_s();
                let ttl = lease_ttl_s(&self.settings);
                if let Some(job) = g.queue.pop_front() {
                    g.processing
                        .entry(wid.clone())
                        .or_default()
                        .push_back(PersistedEntry {
                            job: job.clone(),
                            lease_owner: wid.clone(),
                            lease_until_s: now + ttl,
                        });
                    self.save_locked(&g)?;
                    return Ok(Some(job));
                }
            }
            if timeout_s == 0 {
                return Ok(None);
            }
            let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
            if rem.is_zero() {
                return Ok(None);
            }
            tokio::time::sleep(rem.min(Duration::from_millis(50))).await;
        }
    }

    async fn heartbeat_distill_job(
        &self,
        job_id: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let wid = process_worker_id_pub(worker_id);
        let new_exp = now_s() + lease_ttl_s(&self.settings);
        let mut g = self.inner.lock().await;
        if let Some(q) = g.processing.get_mut(&wid) {
            for item in q.iter_mut() {
                if item.job.job_id == job_id {
                    item.lease_until_s = new_exp;
                    self.save_locked(&g)?;
                    return Ok(true);
                }
            }
        }
        for q in g.processing.values_mut() {
            for item in q.iter_mut() {
                if item.job.job_id == job_id && item.lease_owner == wid {
                    item.lease_until_s = new_exp;
                    self.save_locked(&g)?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    async fn ack_distill_job(
        &self,
        job: &DistillJob,
        worker_id: Option<&str>,
    ) -> anyhow::Result<i64> {
        let wid = process_worker_id_pub(worker_id);
        let mut g = self.inner.lock().await;
        let mut removed = 0i64;
        if let Some(q) = g.processing.get_mut(&wid) {
            let before = q.len();
            q.retain(|item| item.job.job_id != job.job_id);
            removed += (before - q.len()) as i64;
        }
        if removed == 0 {
            let keys: Vec<String> = g.processing.keys().cloned().collect();
            for k in keys {
                if let Some(q) = g.processing.get_mut(&k) {
                    let before = q.len();
                    q.retain(|item| !(item.job.job_id == job.job_id && item.lease_owner == wid));
                    let n = (before - q.len()) as i64;
                    if n > 0 {
                        removed += n;
                        break;
                    }
                }
            }
        }
        if removed > 0 {
            self.save_locked(&g)?;
        }
        Ok(removed)
    }

    async fn recover_processing_jobs(
        &self,
        max_jobs: usize,
        worker_id: Option<&str>,
    ) -> anyhow::Result<usize> {
        if max_jobs == 0 {
            return Ok(0);
        }
        let wid = process_worker_id_pub(worker_id);
        let mut g = self.inner.lock().await;
        let now = now_s();
        let keys: Vec<String> = g.processing.keys().cloned().collect();
        let mut to_requeue: Vec<DistillJob> = Vec::new();
        let mut recovered = 0usize;
        for k in keys {
            if recovered >= max_jobs {
                break;
            }
            if let Some(q) = g.processing.get_mut(&k) {
                q.retain(|item| {
                    // Mirror Python's read-only live-lease check: never steal a lease that
                    // has not expired. (Own expired/unleased items are recoverable.)
                    let expired = item.lease_until_s <= now || item.lease_owner.is_empty();
                    if expired && recovered < max_jobs {
                        to_requeue.push(item.job.clone());
                        recovered += 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        // Preserve FIFO order of recovered items ahead of already queued items.
        for job in to_requeue.into_iter().rev() {
            g.queue.push_front(job);
        }
        let _ = wid;
        self.save_locked(&g)?;
        Ok(recovered)
    }

    async fn record_job_result(&self, job_id: &str, result: Value, ok: bool) -> anyhow::Result<()> {
        let doc = json!({
            "ok": ok,
            "result": result,
            "ts_s": now_s(),
        });
        let mut g = self.inner.lock().await;
        g.store_result(job_id, doc, self.settings.job_result_ttl_s);
        self.save_locked(&g)
    }

    async fn dead_letter_job(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let wid = process_worker_id_pub(worker_id);
        {
            let mut g = self.inner.lock().await;
            let mut moved = false;
            if let Some(q) = g.processing.get_mut(&wid) {
                let before = q.len();
                q.retain(|item| item.job.job_id != job.job_id);
                if q.len() != before {
                    moved = true;
                }
            }
            if !moved {
                for q in g.processing.values_mut() {
                    let before = q.len();
                    q.retain(|item| item.job.job_id != job.job_id || item.lease_owner != wid);
                    if q.len() != before {
                        moved = true;
                        break;
                    }
                }
            }
            let mut entry = job.clone();
            entry.attempt = entry.attempt.max(job.attempt);
            if moved || !g.dlq.iter().any(|d| d.job_id == job.job_id) {
                g.dlq.push(entry);
            }
            // Wrap result inside the canonical Python result envelope.
            let doc = json!({"ok": false, "result": {"status": "failed", "error": error, "attempt": job.attempt, "non_retryable": true}, "ts_s": now_s()});
            g.store_result(&job.job_id, doc, self.settings.job_result_ttl_s);
            self.save_locked(&g)?;
        }
        Ok(())
    }

    async fn requeue_with_backoff(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let attempt = job.attempt + 1;
        let wid = process_worker_id_pub(worker_id);
        if attempt >= self.settings.max_attempts {
            let mut updated = job.clone();
            updated.attempt = attempt;
            {
                let mut g = self.inner.lock().await;
                let mut removed = false;
                for q in g.processing.values_mut() {
                    let before = q.len();
                    q.retain(|item| !(item.job.job_id == job.job_id && item.lease_owner == wid));
                    if q.len() != before {
                        removed = true;
                        break;
                    }
                }
                if removed || !g.dlq.iter().any(|d| d.job_id == job.job_id) {
                    g.dlq.push(updated);
                }
                g.store_result(
                    &job.job_id,
                    json!({"ok": false, "result": {"status": "failed", "error": error, "attempt": attempt}, "ts_s": now_s()}),
                    self.settings.job_result_ttl_s,
                );
                self.save_locked(&g)?;
            }
            return Ok(());
        }

        let mut next = job.clone();
        next.attempt = attempt;
        let mut g = self.inner.lock().await;
        let mut removed = false;
        for q in g.processing.values_mut() {
            let before = q.len();
            q.retain(|item| !(item.job.job_id == job.job_id && item.lease_owner == wid));
            if q.len() != before {
                removed = true;
                break;
            }
        }
        if removed {
            g.queue.push_back(next);
            self.save_locked(&g)?;
        } else {
            drop(g);
            self.ack_distill_job(job, Some(&wid)).await?;
        }
        Ok(())
    }
}

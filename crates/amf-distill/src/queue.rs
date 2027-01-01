use async_trait::async_trait;
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

use crate::{job::DistillJob, settings::DistillSettings};

pub const ENQUEUE_ONCE_SCRIPT: &str = r#"
local added = redis.call('SADD', KEYS[2], ARGV[1])
redis.call('EXPIRE', KEYS[2], tonumber(ARGV[3]))
if added == 1 then
  redis.call('RPUSH', KEYS[1], ARGV[2])
end
return added
"#;

pub const MOVE_OWNED_JOB_SCRIPT: &str = r#"
local removed = redis.call('LREM', KEYS[1], 1, ARGV[1])
if removed > 0 then
  redis.call('RPUSH', KEYS[2], ARGV[2])
  if redis.call('GET', KEYS[3]) == ARGV[4] then
    redis.call('DEL', KEYS[3])
  end
end
return removed
"#;

pub const ACK_SCRIPT: &str = r#"
local removed = redis.call('LREM', KEYS[1], 1, ARGV[1])
if redis.call('GET', KEYS[2]) == ARGV[2] then
  redis.call('DEL', KEYS[2])
end
return removed
"#;

pub fn processing_key(settings: &DistillSettings) -> String {
    format!("{}:processing", settings.queue_key)
}

pub fn worker_processing_key(settings: &DistillSettings, worker_id: &str) -> String {
    format!("{}:{}", processing_key(settings), worker_id)
}

pub fn job_lease_key(settings: &DistillSettings, job_id: &str) -> String {
    format!("{}:lease:{}", processing_key(settings), job_id)
}

pub fn dlq_key(settings: &DistillSettings) -> String {
    format!("{}:dlq", settings.queue_key)
}

pub fn lease_ttl(settings: &DistillSettings) -> i64 {
    settings.worker_lease_ttl_s.max(30)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EnqueueResult {
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}

impl EnqueueResult {
    pub fn to_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({"status": "error"}))
    }
}

#[async_trait]
pub trait DistillQueue: Send + Sync {
    async fn enqueue_distill_job(&self, job: &DistillJob) -> anyhow::Result<EnqueueResult>;
    async fn pop_distill_job(
        &self,
        timeout_s: u64,
        worker_id: Option<&str>,
    ) -> anyhow::Result<Option<DistillJob>>;
    async fn heartbeat_distill_job(
        &self,
        job_id: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<bool>;
    async fn ack_distill_job(
        &self,
        job: &DistillJob,
        worker_id: Option<&str>,
    ) -> anyhow::Result<i64>;
    async fn recover_processing_jobs(
        &self,
        max_jobs: usize,
        worker_id: Option<&str>,
    ) -> anyhow::Result<usize>;
    async fn record_job_result(&self, job_id: &str, result: Value, ok: bool) -> anyhow::Result<()>;
    async fn dead_letter_job(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()>;
    async fn requeue_with_backoff(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()>;
}

fn process_worker_id(worker_id: Option<&str>) -> String {
    static PROCESS_ID: once_cell::sync::Lazy<String> =
        once_cell::sync::Lazy::new(|| uuid::Uuid::new_v4().simple().to_string());
    worker_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&PROCESS_ID)
        .to_string()
}

pub struct RedisDistillQueue {
    pub settings: DistillSettings,
    client: redis::Client,
}

impl RedisDistillQueue {
    pub fn new(settings: DistillSettings) -> anyhow::Result<Self> {
        let client = redis::Client::open(settings.redis_url())?;
        Ok(Self { settings, client })
    }

    async fn conn(&self) -> anyhow::Result<redis::aio::ConnectionManager> {
        let cfg = redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(Duration::from_millis(800))
            .set_response_timeout(Duration::from_millis(3000))
            .set_number_of_retries(1);
        Ok(redis::aio::ConnectionManager::new_with_config(self.client.clone(), cfg).await?)
    }

    async fn acquire_lease(&self, job_id: &str, worker_id: &str) -> anyhow::Result<bool> {
        let mut conn = self.conn().await?;
        let key = job_lease_key(&self.settings, job_id);
        let ttl = lease_ttl(&self.settings);
        let res: Option<String> = redis::cmd("SET")
            .arg(&key)
            .arg(worker_id)
            .arg("NX")
            .arg("EX")
            .arg(ttl)
            .query_async(&mut conn)
            .await?;
        Ok(res.is_some())
    }

    async fn renew_lease(&self, job_id: &str, worker_id: &str) -> bool {
        let Ok(mut conn) = self.conn().await else {
            return false;
        };
        let key = job_lease_key(&self.settings, job_id);
        let current: Option<String> = conn.get(&key).await.unwrap_or(None);
        match current {
            Some(cur) if cur == worker_id => conn
                .expire::<_, bool>(&key, lease_ttl(&self.settings))
                .await
                .unwrap_or(false),
            None => self.acquire_lease(job_id, worker_id).await.unwrap_or(false),
            _ => false,
        }
    }

    async fn move_owned_raw(
        &self,
        src_key: &str,
        dest_key: &str,
        raw_old: &str,
        raw_new: &str,
        lease_key: &str,
        worker_id: &str,
    ) -> i64 {
        let mut conn = match self.conn().await {
            Ok(c) => c,
            Err(_) => return 0,
        };
        redis::Script::new(MOVE_OWNED_JOB_SCRIPT)
            .key(src_key)
            .key(dest_key)
            .key(if lease_key.is_empty() {
                "_unused_lease"
            } else {
                lease_key
            })
            .arg(raw_old)
            .arg(raw_new)
            .arg(worker_id)
            .arg(worker_id)
            .invoke_async(&mut conn)
            .await
            .unwrap_or(0)
    }

    async fn move_matching_job_id(
        &self,
        src_key: &str,
        dest_key: &str,
        job_id: &str,
        new_payload: &str,
        wid: &str,
    ) -> i64 {
        let Ok(mut conn) = self.conn().await else {
            return 0;
        };
        let items: Vec<Vec<u8>> = conn.lrange(src_key, 0, -1).await.unwrap_or_default();
        for item in items {
            let matches = DistillJob::from_json(&item)
                .map(|c| c.job_id == job_id)
                .unwrap_or(false);
            if matches {
                let stored_text = String::from_utf8_lossy(&item).to_string();
                let lease_key = job_lease_key(&self.settings, job_id);
                return self
                    .move_owned_raw(
                        src_key,
                        dest_key,
                        &stored_text,
                        new_payload,
                        &lease_key,
                        wid,
                    )
                    .await;
            }
        }
        0
    }
}

#[async_trait]
impl DistillQueue for RedisDistillQueue {
    async fn enqueue_distill_job(&self, job: &DistillJob) -> anyhow::Result<EnqueueResult> {
        if !self.settings.enabled {
            return Ok(EnqueueResult {
                status: "skipped".into(),
                reason: Some("disabled".into()),
                job_id: None,
            });
        }
        let mut conn = self.conn().await?;
        let added: i64 = redis::Script::new(ENQUEUE_ONCE_SCRIPT)
            .key(&self.settings.queue_key)
            .key(&self.settings.dedupe_set_key)
            .arg(&job.job_id)
            .arg(job.to_json()?)
            .arg(self.settings.dedupe_ttl_s)
            .invoke_async(&mut conn)
            .await?;
        if added <= 0 {
            Ok(EnqueueResult {
                status: "skipped".into(),
                reason: Some("duplicate".into()),
                job_id: Some(job.job_id.clone()),
            })
        } else {
            Ok(EnqueueResult {
                status: "queued".into(),
                reason: None,
                job_id: Some(job.job_id.clone()),
            })
        }
    }

    async fn pop_distill_job(
        &self,
        timeout_s: u64,
        worker_id: Option<&str>,
    ) -> anyhow::Result<Option<DistillJob>> {
        let wid = process_worker_id(worker_id);
        let processing = worker_processing_key(&self.settings, &wid);
        let mut conn = self.conn().await?;
        let raw: Option<Vec<u8>> = redis::cmd("BRPOPLPUSH")
            .arg(&self.settings.queue_key)
            .arg(&processing)
            .arg(timeout_s)
            .query_async(&mut conn)
            .await?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let job = DistillJob::from_json(&raw)?;
        if !self.acquire_lease(&job.job_id, &wid).await.unwrap_or(true) {
            let _: i64 = conn.lrem(&processing, 1, &raw).await.unwrap_or(0);
            let _: () = conn.rpush(&self.settings.queue_key, &raw).await?;
            return Ok(None);
        }
        let _: Result<(), _> = conn
            .sadd(format!("{}:workers", processing_key(&self.settings)), &wid)
            .await;
        Ok(Some(job))
    }

    async fn heartbeat_distill_job(
        &self,
        job_id: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let wid = process_worker_id(worker_id);
        Ok(self.renew_lease(job_id, &wid).await)
    }

    async fn ack_distill_job(
        &self,
        job: &DistillJob,
        worker_id: Option<&str>,
    ) -> anyhow::Result<i64> {
        let wid = process_worker_id(worker_id);
        let processing = worker_processing_key(&self.settings, &wid);
        let raw = job.to_json()?;
        let mut conn = self.conn().await?;
        let removed: i64 = redis::Script::new(ACK_SCRIPT)
            .key(&processing)
            .key(job_lease_key(&self.settings, &job.job_id))
            .arg(&raw)
            .arg(&wid)
            .invoke_async(&mut conn)
            .await
            .unwrap_or(0);
        if removed > 0 {
            return Ok(removed);
        }
        let items: Vec<Vec<u8>> = conn.lrange(&processing, 0, -1).await.unwrap_or_default();
        for item in items {
            if let Ok(candidate) = DistillJob::from_json(&item) {
                if candidate.job_id == job.job_id {
                    let n: i64 = conn.lrem(&processing, 1, &item).await.unwrap_or(0);
                    let _: Result<(), _> = redis::cmd("DEL")
                        .arg(job_lease_key(&self.settings, &job.job_id))
                        .query_async(&mut conn)
                        .await;
                    return Ok(n);
                }
            }
        }
        Ok(0)
    }

    async fn recover_processing_jobs(
        &self,
        max_jobs: usize,
        worker_id: Option<&str>,
    ) -> anyhow::Result<usize> {
        if max_jobs == 0 {
            return Ok(0);
        }
        let wid = process_worker_id(worker_id);
        let mut conn = self.conn().await?;
        let mut recovered = 0usize;
        let own_key = worker_processing_key(&self.settings, &wid);
        let mut candidate_keys = vec![own_key];
        let workers: HashSet<String> = conn
            .smembers(format!("{}:workers", processing_key(&self.settings)))
            .await
            .unwrap_or_default();
        let mut sorted_workers: Vec<String> = workers.into_iter().collect();
        sorted_workers.sort();
        for w in sorted_workers {
            if w != wid {
                candidate_keys.push(worker_processing_key(&self.settings, &w));
            }
        }
        for pkey in candidate_keys {
            if recovered >= max_jobs {
                break;
            }
            let items: Vec<Vec<u8>> = conn
                .lrange(&pkey, 0, (max_jobs - 1) as isize)
                .await
                .unwrap_or_default();
            for item in items {
                if recovered >= max_jobs {
                    break;
                }
                let Ok(job) = DistillJob::from_json(&item) else {
                    continue;
                };
                let lease = job_lease_key(&self.settings, &job.job_id);
                let live: Option<String> = conn.get(&lease).await.unwrap_or(Some(String::new()));
                if live.is_some() {
                    continue;
                }
                let raw_text = String::from_utf8_lossy(&item).to_string();
                recovered += self
                    .move_owned_raw(
                        &pkey,
                        &self.settings.queue_key,
                        &raw_text,
                        &raw_text,
                        &lease,
                        &wid,
                    )
                    .await as usize;
            }
        }
        if recovered < max_jobs {
            let legacy = processing_key(&self.settings);
            let items: Vec<Vec<u8>> = conn.lrange(&legacy, 0, -1).await.unwrap_or_default();
            for item in items {
                if recovered >= max_jobs {
                    break;
                }
                let removed: i64 = conn.lrem(&legacy, 1, &item).await.unwrap_or(0);
                if removed > 0 {
                    let _: () = conn.rpush(&self.settings.queue_key, &item).await?;
                    recovered += 1;
                }
            }
        }
        Ok(recovered)
    }

    async fn record_job_result(&self, job_id: &str, result: Value, ok: bool) -> anyhow::Result<()> {
        let key = format!("{}{}", self.settings.job_result_prefix, job_id);
        let payload = json!({
            "ok": ok,
            "result": result,
            "ts_s": chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0,
        });
        let mut conn = self.conn().await?;
        conn.set_ex::<_, _, ()>(
            &key,
            serde_json::to_string(&payload)?,
            self.settings.job_result_ttl_s.max(1) as u64,
        )
        .await?;
        Ok(())
    }

    async fn dead_letter_job(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let wid = process_worker_id(worker_id);
        let src = worker_processing_key(&self.settings, &wid);
        let raw = job.to_json()?;
        let lease = job_lease_key(&self.settings, &job.job_id);
        let mut moved = self
            .move_owned_raw(&src, &dlq_key(&self.settings), &raw, &raw, &lease, &wid)
            .await;
        if moved <= 0 {
            moved = self
                .move_matching_job_id(&src, &dlq_key(&self.settings), &job.job_id, &raw, &wid)
                .await;
        }
        if moved <= 0 {
            self.move_owned_raw(
                &processing_key(&self.settings),
                &dlq_key(&self.settings),
                &raw,
                &raw,
                &lease,
                &wid,
            )
            .await;
        }
        self.record_job_result(
            &job.job_id,
            json!({"status": "failed", "error": error, "attempt": job.attempt, "non_retryable": true}),
            false,
        )
        .await
    }

    async fn requeue_with_backoff(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let wid = process_worker_id(worker_id);
        let src = worker_processing_key(&self.settings, &wid);
        let attempt = job.attempt + 1;
        let mut updated = job.clone();
        updated.attempt = attempt;
        let raw_old = job.to_json()?;
        let raw_new = updated.to_json()?;
        let lease = job_lease_key(&self.settings, &job.job_id);
        if attempt >= self.settings.max_attempts {
            let mut moved = self
                .move_owned_raw(
                    &src,
                    &dlq_key(&self.settings),
                    &raw_old,
                    &raw_new,
                    &lease,
                    &wid,
                )
                .await;
            if moved <= 0 {
                moved = self
                    .move_matching_job_id(
                        &src,
                        &dlq_key(&self.settings),
                        &job.job_id,
                        &raw_new,
                        &wid,
                    )
                    .await;
            }
            if moved <= 0 {
                self.move_matching_job_id(
                    &processing_key(&self.settings),
                    &dlq_key(&self.settings),
                    &job.job_id,
                    &raw_new,
                    &wid,
                )
                .await;
            }
            self.record_job_result(
                &job.job_id,
                json!({"status": "failed", "error": error, "attempt": attempt}),
                false,
            )
            .await?;
            return Ok(());
        }
        let mut moved = self
            .move_owned_raw(
                &src,
                &self.settings.queue_key,
                &raw_old,
                &raw_new,
                &lease,
                &wid,
            )
            .await;
        if moved <= 0 {
            moved = self
                .move_matching_job_id(&src, &self.settings.queue_key, &job.job_id, &raw_new, &wid)
                .await;
        }
        if moved <= 0 {
            self.move_matching_job_id(
                &processing_key(&self.settings),
                &self.settings.queue_key,
                &job.job_id,
                &raw_new,
                &wid,
            )
            .await;
        }
        if moved <= 0 {
            self.ack_distill_job(job, Some(&wid)).await?;
        }
        Ok(())
    }
}

struct LocalInner {
    queue: VecDeque<DistillJob>,
    dedupe: HashSet<String>,
    processing: HashMap<String, VecDeque<(DistillJob, String, Instant)>>,
    results: HashMap<String, Value>,
    dlq: Vec<DistillJob>,
}

pub struct LocalDistillQueue {
    settings: DistillSettings,
    inner: Mutex<LocalInner>,
}

impl LocalDistillQueue {
    pub fn new(settings: DistillSettings) -> Self {
        Self {
            settings,
            inner: Mutex::new(LocalInner {
                queue: VecDeque::new(),
                dedupe: HashSet::new(),
                processing: HashMap::new(),
                results: HashMap::new(),
                dlq: Vec::new(),
            }),
        }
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
        if !g.dedupe.insert(job.job_id.clone()) {
            return Ok(EnqueueResult {
                status: "skipped".into(),
                reason: Some("duplicate".into()),
                job_id: Some(job.job_id.clone()),
            });
        }
        g.queue.push_back(job.clone());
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
        let wid = process_worker_id(worker_id);
        let deadline = Instant::now() + Duration::from_secs(timeout_s);
        loop {
            {
                let mut g = self.inner.lock().await;
                if let Some(job) = g.queue.pop_front() {
                    let lease_until =
                        Instant::now() + Duration::from_secs(lease_ttl(&self.settings) as u64);
                    let raw = job.to_json()?;
                    g.processing.entry(wid.clone()).or_default().push_back((
                        job.clone(),
                        raw,
                        lease_until,
                    ));
                    return Ok(Some(job));
                }
            }
            if Instant::now() >= deadline || timeout_s == 0 {
                return Ok(None);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn heartbeat_distill_job(
        &self,
        job_id: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<bool> {
        let wid = process_worker_id(worker_id);
        let mut g = self.inner.lock().await;
        let Some(q) = g.processing.get_mut(&wid) else {
            return Ok(false);
        };
        for item in q.iter_mut() {
            if item.0.job_id == job_id {
                item.2 = Instant::now() + Duration::from_secs(lease_ttl(&self.settings) as u64);
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn ack_distill_job(
        &self,
        job: &DistillJob,
        worker_id: Option<&str>,
    ) -> anyhow::Result<i64> {
        let wid = process_worker_id(worker_id);
        let mut g = self.inner.lock().await;
        if let Some(q) = g.processing.get_mut(&wid) {
            let before = q.len();
            q.retain(|item| item.0.job_id != job.job_id);
            return Ok((before - q.len()) as i64);
        }
        Ok(0)
    }

    async fn recover_processing_jobs(
        &self,
        max_jobs: usize,
        worker_id: Option<&str>,
    ) -> anyhow::Result<usize> {
        let wid = process_worker_id(worker_id);
        let mut g = self.inner.lock().await;
        let now = Instant::now();
        let keys: Vec<String> = g.processing.keys().cloned().collect();
        let mut recovered = 0;
        for k in keys {
            if recovered >= max_jobs {
                break;
            }
            let mut to_requeue = Vec::new();
            if let Some(q) = g.processing.get_mut(&k) {
                q.retain(|item| {
                    let own = k == wid;
                    let expired = item.2 <= now;
                    if (own || expired) && recovered < max_jobs {
                        to_requeue.push(item.0.clone());
                        recovered += 1;
                        false
                    } else {
                        true
                    }
                });
            }
            for j in to_requeue.into_iter().rev() {
                g.queue.push_front(j);
            }
        }
        Ok(recovered)
    }

    async fn record_job_result(&self, job_id: &str, result: Value, ok: bool) -> anyhow::Result<()> {
        self.inner.lock().await.results.insert(
            job_id.to_string(),
            json!({"ok": ok, "result": result, "ts_s": chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0}),
        );
        Ok(())
    }

    async fn dead_letter_job(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let wid = process_worker_id(worker_id);
        let mut g = self.inner.lock().await;
        if let Some(q) = g.processing.get_mut(&wid) {
            q.retain(|item| item.0.job_id != job.job_id);
        }
        g.dlq.push(job.clone());
        g.results.insert(
            job.job_id.clone(),
            json!({"ok": false, "result": {"status": "failed", "error": error, "attempt": job.attempt, "non_retryable": true}, "ts_s": chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0}),
        );
        Ok(())
    }

    async fn requeue_with_backoff(
        &self,
        job: &DistillJob,
        error: &str,
        worker_id: Option<&str>,
    ) -> anyhow::Result<()> {
        let attempt = job.attempt + 1;
        if attempt >= self.settings.max_attempts {
            self.dead_letter_job(job, error, worker_id).await?;
            return Ok(());
        }
        let wid = process_worker_id(worker_id);
        let mut g = self.inner.lock().await;
        if let Some(q) = g.processing.get_mut(&wid) {
            q.retain(|item| item.0.job_id != job.job_id);
        }
        let mut next = job.clone();
        next.attempt = attempt;
        g.queue.push_back(next);
        Ok(())
    }
}

/// Free-function mirror of Python's `enqueue_distill_job(*, settings, job)`.
pub async fn enqueue_distill_job(
    settings: &DistillSettings,
    job: &DistillJob,
) -> anyhow::Result<EnqueueResult> {
    if !settings.enabled {
        return Ok(EnqueueResult {
            status: "skipped".into(),
            reason: Some("disabled".into()),
            job_id: None,
        });
    }
    if std::env::var("DISTILL_QUEUE_BACKEND").ok().as_deref() == Some("local") {
        static FALLBACK: once_cell::sync::Lazy<Arc<LocalDistillQueue>> =
            once_cell::sync::Lazy::new(|| {
                let mut s = DistillSettings::from_env();
                s.enabled = true;
                Arc::new(LocalDistillQueue::new(s))
            });
        return FALLBACK.enqueue_distill_job(job).await;
    }
    let q = RedisDistillQueue::new(settings.clone())?;
    q.enqueue_distill_job(job).await
}

pub async fn pop_distill_job(
    settings: &DistillSettings,
    timeout_s: u64,
    worker_id: Option<&str>,
) -> anyhow::Result<Option<DistillJob>> {
    RedisDistillQueue::new(settings.clone())?
        .pop_distill_job(timeout_s, worker_id)
        .await
}

pub async fn heartbeat_distill_job(
    settings: &DistillSettings,
    job_id: &str,
    worker_id: Option<&str>,
) -> anyhow::Result<bool> {
    RedisDistillQueue::new(settings.clone())?
        .heartbeat_distill_job(job_id, worker_id)
        .await
}

pub async fn ack_distill_job(
    settings: &DistillSettings,
    job: &DistillJob,
    worker_id: Option<&str>,
) -> anyhow::Result<i64> {
    RedisDistillQueue::new(settings.clone())?
        .ack_distill_job(job, worker_id)
        .await
}

pub async fn recover_processing_jobs(
    settings: &DistillSettings,
    max_jobs: usize,
    worker_id: Option<&str>,
) -> anyhow::Result<usize> {
    RedisDistillQueue::new(settings.clone())?
        .recover_processing_jobs(max_jobs, worker_id)
        .await
}

pub async fn record_job_result(
    settings: &DistillSettings,
    job_id: &str,
    result: Value,
    ok: bool,
) -> anyhow::Result<()> {
    RedisDistillQueue::new(settings.clone())?
        .record_job_result(job_id, result, ok)
        .await
}

pub async fn dead_letter_job(
    settings: &DistillSettings,
    job: &DistillJob,
    error: &str,
    worker_id: Option<&str>,
) -> anyhow::Result<()> {
    RedisDistillQueue::new(settings.clone())?
        .dead_letter_job(job, error, worker_id)
        .await
}

pub async fn requeue_with_backoff(
    settings: &DistillSettings,
    job: &DistillJob,
    error: &str,
    worker_id: Option<&str>,
) -> anyhow::Result<()> {
    RedisDistillQueue::new(settings.clone())?
        .requeue_with_backoff(job, error, worker_id)
        .await
}

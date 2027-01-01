use amf_contract::{
    BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, RebuildRequest,
    SearchRequest, StatsRequest, WriteRequest,
};
use amf_distill::{
    content_fingerprint, new_job, run_worker_with_shutdown, stable_job_id, DistillJob,
    DistillProvider, DistillQueue, LocalDistillQueue,
};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

fn umap(role: &str, content: &str) -> Map<String, Value> {
    json!({"role": role, "content": content})
        .as_object()
        .unwrap()
        .clone()
}

#[test]
fn job_schema_matches_python_fields_and_ids() {
    let base_messages = vec![umap("user", "remember answer in short form")];
    let ch = content_fingerprint(
        &base_messages,
        "remember answer in short form",
        "ok",
        Some(2),
    );
    let sid = stable_job_id("t1", "w1", "c1", 3, Some(&ch));
    let a = new_job(
        "t1",
        "w1",
        "u1",
        "c1",
        3,
        base_messages.clone(),
        "remember answer in short form",
        "ok",
        None,
        Some(2),
        Some("tr".into()),
        true,
    );
    assert_eq!(a.content_hash.as_deref(), Some(ch.as_str()));
    assert_eq!(a.job_id, sid);
    assert_eq!(a.job_id.len(), 32);

    let encoded = a.to_json().unwrap();
    let back = DistillJob::from_json(encoded.as_bytes()).unwrap();
    assert_eq!(a, back);
    // Byte format check: Python json.dumps uses ', ' and ': ' separators, not ASCII escaping.
    assert!(encoded.contains(", ") && encoded.contains(": "));
    assert!(!encoded.contains("enqueued_at") && !encoded.contains("metadata"));

    // Extra envelope fields from chat or external producer are tolerated on read.
    let mut ext: Value = serde_json::from_str(&encoded).unwrap();
    ext["enqueued_at"] = json!(12345.5);
    ext["metadata"] = json!({"source": "gateway"});
    let back2 = DistillJob::from_json(serde_json::to_string(&ext).unwrap().as_bytes()).unwrap();
    assert_eq!(back2.job_id, a.job_id);
}

#[tokio::test]
#[allow(clippy::field_reassign_with_default)]
async fn local_sqlite_queue_dedupe_lease_requeue_dlq_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("distill.db");
    let mut settings = amf_distill::DistillSettings::default();
    settings.enabled = true;
    settings.max_attempts = 2;

    let q = LocalDistillQueue::open(&db, settings.clone()).unwrap();
    let job = new_job(
        "t",
        "w",
        "u",
        "c",
        1,
        vec![],
        "hi",
        "ok",
        None,
        None,
        None,
        true,
    );
    let r1 = q.enqueue_distill_job(&job).await.unwrap();
    assert_eq!(r1.status, "queued");
    let r2 = q.enqueue_distill_job(&job).await.unwrap();
    assert_eq!(r2.status, "skipped");

    // Pop as worker-A and verify worker-B cannot steal its unexpired lease.
    let popped = q
        .pop_distill_job(0, Some("worker-A"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(popped.job_id, job.job_id);
    assert!(q
        .heartbeat_distill_job(&job.job_id, Some("worker-A"))
        .await
        .unwrap());
    assert!(q
        .pop_distill_job(0, Some("worker-B"))
        .await
        .unwrap()
        .is_none());

    // Requeue with backoff releases worker-A lease and requeues attempt=1 immediately.
    q.requeue_with_backoff(&job, "transient 500", Some("worker-A"))
        .await
        .unwrap();
    // Reopen a fresh handle on the same SQLite file to verify durable state across restart.
    drop(q);
    let q2 = LocalDistillQueue::open(&db, settings.clone()).unwrap();
    let popped2 = q2
        .pop_distill_job(0, Some("worker-B"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(popped2.attempt, 1);
    q2.requeue_with_backoff(&popped2, "500 again", Some("worker-B"))
        .await
        .unwrap();
    assert_eq!(q2.dlq_jobs().await.len(), 1);
    let res = q2.result(&job.job_id).await.unwrap();
    assert_eq!(res.get("ok").and_then(|v| v.as_bool()), Some(false));
}

struct MockProv {
    calls: Arc<std::sync::atomic::AtomicUsize>,
    fail: bool,
}
#[async_trait::async_trait]
impl DistillProvider for MockProv {
    async fn complete(&self, _msgs: Vec<Map<String, Value>>) -> anyhow::Result<String> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if self.fail {
            anyhow::bail!("401 unauthorized");
        }
        Ok("{\"stm_summary\":{\"final_answer\":\"local checkpoint\"}}".into())
    }
}

struct MemStore {
    writes: Mutex<Vec<WriteRequest>>,
}
#[async_trait::async_trait]
impl MemoryBackend for MemStore {
    fn name(&self) -> &str {
        "mem"
    }
    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
        self.writes.lock().unwrap().push(req);
        Ok(json!({"entry_id": "e1"}))
    }
    async fn search(&self, _: SearchRequest) -> Result<Value, BackendError> {
        Ok(json!({"hits": []}))
    }
    async fn read(&self, _: ReadRequest) -> Result<Value, BackendError> {
        Ok(json!([]))
    }
    async fn get(&self, _: GetRequest) -> Result<Value, BackendError> {
        Ok(Value::Null)
    }
    async fn delete(&self, _: DeleteRequest) -> Result<Value, BackendError> {
        Ok(Value::Null)
    }
    async fn stats(&self, _: &str, _: &str) -> Result<Value, BackendError> {
        Ok(json!({}))
    }
    async fn rebuild_index(&self, _: &str, _: &str) -> Result<Value, BackendError> {
        Ok(json!({}))
    }
    async fn status(&self) -> Value {
        json!({"status": "healthy"})
    }
}

#[tokio::test]
#[allow(clippy::field_reassign_with_default)]
async fn local_worker_once_acks_and_is_idempotent_on_retry() {
    let mut settings = amf_distill::DistillSettings::default();
    settings.enabled = true;
    let q = LocalDistillQueue::new(settings.clone());
    let job = new_job(
        "t",
        "w",
        "u",
        "c_once",
        1,
        vec![umap("user", "Please remember project_alpha contract")],
        "Please remember project_alpha contract",
        "ok",
        None,
        None,
        None,
        true,
    );
    q.enqueue_distill_job(&job).await.unwrap();
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let store = Arc::new(MemStore {
        writes: Mutex::new(Vec::new()),
    });
    let cfg = amf_distill::WorkerConfig {
        once: true,
        worker_id: "w_once".into(),
        ..Default::default()
    };
    run_worker_with_shutdown(
        settings.clone(),
        cfg,
        Arc::new(q),
        Arc::new(MockProv {
            calls: calls.clone(),
            fail: false,
        }),
        store.clone(),
        tokio::sync::watch::channel(false).1,
    )
    .await
    .unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    let writes = store.writes.lock().unwrap();
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].tier, "stm");
    assert_eq!(writes[0].conversation_id.as_deref(), Some("c_once"));
}

#[tokio::test]
#[allow(clippy::field_reassign_with_default)]
async fn non_retryable_401_goes_to_dlq_on_local_queue() {
    let mut settings = amf_distill::DistillSettings::default();
    settings.enabled = true;
    settings.max_attempts = 5;
    let q = Arc::new(LocalDistillQueue::new(settings.clone()));
    let job = new_job(
        "t",
        "w",
        "u",
        "c_dlq",
        1,
        vec![],
        "hi",
        "ok",
        None,
        None,
        None,
        true,
    );
    q.enqueue_distill_job(&job).await.unwrap();
    let cfg = amf_distill::WorkerConfig {
        once: true,
        worker_id: "w_dlq".into(),
        ..Default::default()
    };
    run_worker_with_shutdown(
        settings,
        cfg,
        q.clone(),
        Arc::new(MockProv {
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            fail: true,
        }),
        Arc::new(MemStore {
            writes: Mutex::new(Vec::new()),
        }),
        tokio::sync::watch::channel(false).1,
    )
    .await
    .unwrap();
    assert_eq!(q.dlq_jobs().await.len(), 1);
    let res = q.result(&job.job_id).await.unwrap();
    assert_eq!(res.get("ok").and_then(|v| v.as_bool()), Some(false));
}

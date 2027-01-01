use amf_contract::MemoryBackend;
use serde_json::json;
use std::{sync::Arc, time::Duration};

use crate::{
    job::DistillJob,
    parser::{messages_for_job, parse_distill_output},
    provider::{DistillProvider, HttpDistillProvider},
    queue::DistillQueue,
    settings::DistillSettings,
    writer::{store_distilled_memories, HttpMemoryBackend},
};

pub const DEFAULT_WORKER_EXIT_DISABLED: i32 = 2;

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub memory_service_url: String,
    pub once: bool,
    pub worker_id: String,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            memory_service_url: std::env::var("MEMORY_SERVICE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8001".into()),
            once: false,
            worker_id: default_worker_id(),
        }
    }
}

fn default_worker_id() -> String {
    std::env::var("MEMORY_DISTILL_WORKER_ID")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            format!(
                "{}-{}",
                std::process::id(),
                &uuid::Uuid::new_v4().simple().to_string()[..12]
            )
        })
}

pub fn is_non_retryable_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    [
        "401",
        "403",
        "unauthorized",
        "invalid api key",
        "invalid_api_key",
        "permission",
        "access denied",
        "404",
        "not found",
        "does not exist",
        "model_not_found",
        "deploymentnotfound",
        "no such model",
    ]
    .iter()
    .any(|n| lower.contains(n))
}

fn backoff_sleep_s(attempt: i64) -> f64 {
    (0.5 * 2f64.powi((attempt - 1).max(0) as i32)).min(8.0)
}

pub async fn run_worker(
    settings: DistillSettings,
    cfg: WorkerConfig,
    queue: Arc<dyn DistillQueue>,
    provider: Arc<dyn DistillProvider>,
    backend: Arc<dyn MemoryBackend>,
) -> anyhow::Result<()> {
    if !settings.enabled {
        return Err(anyhow::anyhow!("MEMORY_DISTILL_ENABLED is false"));
    }
    let wid = cfg.worker_id.clone();
    let _ = queue.recover_processing_jobs(1000, Some(&wid)).await;
    let mut last_recovery = std::time::Instant::now();

    loop {
        let popped = queue.pop_distill_job(5, Some(&wid)).await;
        let Some(job) = (match popped {
            Ok(j) => j,
            Err(e) => {
                tracing::warn!(error = %e, "distill queue poll failed");
                tokio::time::sleep(Duration::from_secs(1)).await;
                if cfg.once {
                    return Ok(());
                }
                continue;
            }
        }) else {
            if last_recovery.elapsed() >= Duration::from_secs(30) {
                let _ = queue.recover_processing_jobs(1000, Some(&wid)).await;
                last_recovery = std::time::Instant::now();
            }
            if cfg.once {
                return Ok(());
            }
            continue;
        };

        process_one_job(
            &job,
            &settings,
            queue.as_ref(),
            provider.as_ref(),
            backend.clone(),
            &wid,
        )
        .await;
        if cfg.once {
            return Ok(());
        }
    }
}

pub async fn process_one_job(
    job: &DistillJob,
    settings: &DistillSettings,
    queue: &dyn DistillQueue,
    provider: &dyn DistillProvider,
    backend: Arc<dyn MemoryBackend>,
    worker_id: &str,
) {
    let call_result = run_distill_for_job(job, settings, provider, backend).await;
    match call_result {
        Ok(store_summary) => {
            let _ = queue
                .record_job_result(
                    &job.job_id,
                    json!({"status": "success", "attempt": job.attempt, "store_summary": store_summary}),
                    true,
                )
                .await;
            let _ = queue.ack_distill_job(job, Some(worker_id)).await;
        }
        Err(err) => {
            let err_str = err.to_string();
            let _ = queue
                .record_job_result(
                    &job.job_id,
                    json!({"status": "error", "error": err_str, "attempt": job.attempt}),
                    false,
                )
                .await;
            if is_non_retryable_error(&err_str) {
                let _ = queue.dead_letter_job(job, &err_str, Some(worker_id)).await;
            } else {
                tokio::time::sleep(Duration::from_secs_f64(backoff_sleep_s(job.attempt))).await;
                let _ = queue
                    .requeue_with_backoff(job, &err_str, Some(worker_id))
                    .await;
            }
        }
    }
}

async fn run_distill_for_job(
    job: &DistillJob,
    _settings: &DistillSettings,
    provider: &dyn DistillProvider,
    backend: Arc<dyn MemoryBackend>,
) -> anyhow::Result<serde_json::Value> {
    let messages = messages_for_job(job);
    let raw = provider.complete(messages).await?;
    let mut parsed = parse_distill_output(&raw);
    let has_final = parsed
        .stm_summary
        .get("final_answer")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if !has_final {
        // Fallback checkpoint call with STM-only prompt, else deterministic fallback text.
        let fallback_msgs = vec![serde_json::Map::from_iter([
            ("role".to_string(), json!("user")),
            (
                "content".to_string(),
                json!(format!(
                    "Write a concise STM checkpoint summary (plain text only) for round {}. last_user={} assistant={}",
                    job.round_id, job.last_user, job.assistant_answer
                )),
            ),
        ])];
        let text = match provider.complete(fallback_msgs).await {
            Ok(t) if !t.trim().is_empty() => t,
            _ => format!(
                "Checkpoint (round {}): last_user={:?}; assistant={:?}; chunk_messages={}",
                job.round_id,
                &job.last_user.chars().take(240).collect::<String>(),
                &job.assistant_answer.chars().take(240).collect::<String>(),
                job.messages.len()
            ),
        };
        parsed
            .stm_summary
            .insert("final_answer".into(), json!(text.trim()));
    }
    store_distilled_memories(backend, job, &parsed).await
}

pub async fn run_worker_from_env() -> anyhow::Result<i32> {
    let settings = DistillSettings::from_env();
    if !settings.enabled {
        tracing::warn!("MEMORY_DISTILL_ENABLED is false; worker exiting");
        return Ok(DEFAULT_WORKER_EXIT_DISABLED);
    }
    let mut once = false;
    let mut memory_url =
        std::env::var("MEMORY_SERVICE_URL").unwrap_or_else(|_| "http://127.0.0.1:8001".into());
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--once" => once = true,
            "--memory-service-url" if i + 1 < args.len() => {
                i += 1;
                memory_url = args[i].clone();
            }
            _ => {}
        }
        i += 1;
    }
    let queue: Arc<dyn DistillQueue> =
        if std::env::var("DISTILL_QUEUE_BACKEND").ok().as_deref() == Some("local") {
            Arc::new(crate::queue::LocalDistillQueue::new(settings.clone()))
        } else {
            Arc::new(crate::queue::RedisDistillQueue::new(settings.clone())?)
        };
    let provider: Arc<dyn DistillProvider> =
        Arc::new(HttpDistillProvider::new(settings.llm_config()));
    let backend: Arc<dyn MemoryBackend> = Arc::new(HttpMemoryBackend::new(&memory_url)?);
    run_worker(
        settings,
        WorkerConfig {
            memory_service_url: memory_url,
            once,
            worker_id: default_worker_id(),
        },
        queue,
        provider,
        backend,
    )
    .await?;
    Ok(0)
}

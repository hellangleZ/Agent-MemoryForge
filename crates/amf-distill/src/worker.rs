use amf_contract::MemoryBackend;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{interval, MissedTickBehavior};

use crate::job::{DistillJob, DistillResult};
use crate::parser::{build_stm_checkpoint_messages, messages_for_job, parse_distill_output};
use crate::provider::{DistillProvider, HttpDistillProvider};
use crate::queue::{DistillQueue, LocalDistillQueue, RedisDistillQueue};
use crate::settings::DistillSettings;
use crate::writer::HttpMemoryBackend;

pub const DEFAULT_WORKER_EXIT_DISABLED: i32 = 2;

#[derive(Debug, Clone)]
pub struct WorkerConfig {
    pub memory_service_url: String,
    pub once: bool,
    pub worker_id: String,
    pub concurrency: usize,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            memory_service_url: std::env::var("MEMORY_SERVICE_URL")
                .unwrap_or_else(|_| "http://127.0.0.1:8001".into()),
            once: false,
            worker_id: default_worker_id(),
            concurrency: distill_concurrency(),
        }
    }
}

fn distill_concurrency() -> usize {
    std::env::var("MEMORY_DISTILL_CONCURRENCY")
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok())
        .unwrap_or(4)
        .clamp(1, 256)
}

pub fn default_worker_id() -> String {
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
        || has_http_status_token(&lower, 400)
        || has_http_status_token(&lower, 422)
        || lower.contains("unprocessable entity")
}

fn has_http_status_token(lower: &str, code: u16) -> bool {
    let needle = code.to_string();
    lower
        .split(|c: char| !c.is_ascii_digit())
        .any(|tok| tok == needle)
}

fn worker_backoff_sleep_s(attempt: i64) -> f64 {
    (0.5 * 2f64.powi((attempt - 1).clamp(0, 8) as i32)).min(8.0)
}

pub async fn run_worker(
    settings: DistillSettings,
    cfg: WorkerConfig,
    queue: Arc<dyn DistillQueue>,
    provider: Arc<dyn DistillProvider>,
    backend: Arc<dyn MemoryBackend>,
) -> anyhow::Result<()> {
    run_worker_with_shutdown(
        settings,
        cfg,
        queue,
        provider,
        backend,
        watch::channel(false).1,
    )
    .await
}

/// Runs the worker until `shutdown` is cancelled. Idle loops exit promptly; in-flight jobs run
/// to completion with ongoing lease heartbeat renewal, then ack/nack and release leases cleanly.
pub async fn run_worker_with_shutdown(
    settings: DistillSettings,
    cfg: WorkerConfig,
    queue: Arc<dyn DistillQueue>,
    provider: Arc<dyn DistillProvider>,
    backend: Arc<dyn MemoryBackend>,
    shutdown: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    if !settings.enabled {
        anyhow::bail!("MEMORY_DISTILL_ENABLED is false");
    }
    let wid = cfg.worker_id.clone();
    let concurrency = cfg.concurrency.max(1);

    match queue.recover_processing_jobs(1000, Some(&wid)).await {
        Ok(n) if n > 0 => tracing::info!(recovered = n, "recovered orphaned distill jobs"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "initial queue recovery failed"),
    }

    let mut last_recovery = std::time::Instant::now();
    let mut tasks: JoinSet<()> = JoinSet::new();

    loop {
        if cfg.once {
            let mut s_once = shutdown.clone();
            tokio::select! {
                _ = s_once.changed() => break,
                res = run_once_job(&settings, &cfg, queue.clone(), provider.clone(), backend.clone(), &wid) => {
                    if let Err(e) = res {
                        tracing::warn!(error = %e, "distill --once poll error");
                    }
                }
            }
            return Ok(());
        }

        while let Some(joined) = tasks.try_join_next() {
            if let Err(e) = joined {
                tracing::warn!(error = %e, "distill job task join error");
            }
        }

        if tasks.len() >= concurrency {
            let mut s_full = shutdown.clone();
            tokio::select! {
                _ = s_full.changed() => break,
                joined = tasks.join_next() => {
                    if let Some(Err(e)) = joined {
                        tracing::warn!(error = %e, "distill job task error");
                    }
                }
            }
            continue;
        }

        if last_recovery.elapsed() >= Duration::from_secs(30) {
            let _ = queue.recover_processing_jobs(1000, Some(&wid)).await;
            last_recovery = std::time::Instant::now();
        }

        let mut s_pop = shutdown.clone();
        let pop_future = queue.pop_distill_job(1, Some(&wid));
        tokio::pin!(pop_future);
        tokio::select! {
            _ = s_pop.changed() => break,
            popped = &mut pop_future => {
                match popped {
                    Ok(Some(job)) => {
                        tasks.spawn(process_in_flight_job(
                            job,
                            settings.clone(),
                            queue.clone(),
                            provider.clone(),
                            backend.clone(),
                            wid.clone(),
                            settings.worker_lease_ttl_s.max(30) as u64,
                        ));
                    }
                    Ok(None) => {
                        let mut s_idle = shutdown.clone();
                        tokio::select! {
                            _ = s_idle.changed() => break,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                        }
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "distill queue poll failed");
                        let mut s_err = shutdown.clone();
                        tokio::select! {
                            _ = s_err.changed() => break,
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        }
                    }
                }
            }
        }
    }

    if !tasks.is_empty() {
        tracing::info!(
            in_flight = tasks.len(),
            "graceful shutdown: draining in-flight jobs"
        );
    }
    while let Some(joined) = tasks.join_next().await {
        if let Err(e) = joined {
            tracing::warn!(error = %e, "in-flight job join error");
        }
    }
    Ok(())
}

async fn run_once_job(
    settings: &DistillSettings,
    cfg: &WorkerConfig,
    queue: Arc<dyn DistillQueue>,
    provider: Arc<dyn DistillProvider>,
    backend: Arc<dyn MemoryBackend>,
    wid: &str,
) -> anyhow::Result<()> {
    let _ = cfg;
    match queue.pop_distill_job(1, Some(wid)).await {
        Ok(Some(job)) => {
            process_in_flight_job(
                job,
                settings.clone(),
                queue,
                provider,
                backend,
                wid.to_string(),
                settings.worker_lease_ttl_s.max(30) as u64,
            )
            .await;
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(e) => Err(e),
    }
}

async fn process_in_flight_job(
    job: DistillJob,
    settings: DistillSettings,
    queue: Arc<dyn DistillQueue>,
    provider: Arc<dyn DistillProvider>,
    backend: Arc<dyn MemoryBackend>,
    worker_id: String,
    lease_ttl_s: u64,
) {
    let (hb_tx, mut hb_rx) = watch::channel(false);
    let hb_queue = queue.clone();
    let hb_job_id = job.job_id.clone();
    let hb_wid = worker_id.clone();
    let hb_interval_s = (lease_ttl_s.max(30) / 3).clamp(5, 60);
    let hb_task = tokio::spawn(async move {
        let mut ticker = interval(Duration::from_secs(hb_interval_s));
        ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                _ = hb_rx.changed() => break,
                _ = ticker.tick() => {
                    if let Err(e) = hb_queue.heartbeat_distill_job(&hb_job_id, Some(&hb_wid)).await {
                        tracing::debug!(error = %e, job_id = %hb_job_id, "distill lease heartbeat failed");
                    }
                }
            }
        }
    });

    tracing::info!(job_id = %job.job_id, round_id = job.round_id_for_log(), attempt = job.attempt, "distill job started");
    process_one_job(
        &job,
        &settings,
        queue.as_ref(),
        provider.as_ref(),
        backend,
        &worker_id,
    )
    .await;
    let _ = hb_tx.send(true);
    let _ = tokio::time::timeout(Duration::from_millis(500), hb_task).await;
}

trait RoundLog {
    fn round_id_for_log(&self) -> i64;
}
impl RoundLog for DistillJob {
    fn round_id_for_log(&self) -> i64 {
        self.round_id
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
    match run_distill_for_job(job, settings, provider, backend).await {
        Ok(store_summary) => {
            let _ = queue
                .record_job_result(
                    &job.job_id,
                    json!({"status": "success", "attempt": job.attempt, "store_summary": store_summary}),
                    true,
                )
                .await;
            if let Err(e) = queue.ack_distill_job(job, Some(worker_id)).await {
                tracing::warn!(error = %e, job_id = %job.job_id, "ack failed");
            }
            tracing::info!(job_id = %job.job_id, round_id = job.round_id, "distilled job ok");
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
                tracing::warn!(job_id = %job.job_id, "non-retryable distill error; dead-lettering");
                let _ = queue.dead_letter_job(job, &err_str, Some(worker_id)).await;
            } else {
                let base = std::env::var("MEMORY_DISTILL_RETRY_BASE_SLEEP_S")
                    .ok()
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .filter(|v| *v >= 0.0 && v.is_finite())
                    .map(|b| (b * 2f64.powi(job.attempt.clamp(0, 10) as i32)).min(8.0))
                    .unwrap_or_else(|| worker_backoff_sleep_s(job.attempt));
                if base > 0.0 {
                    tokio::time::sleep(Duration::from_secs_f64(base)).await;
                }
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
    ensure_non_empty_stm_summary(job, provider, &mut parsed).await;
    crate::writer::store_distilled_memories(backend, job, &parsed).await
}

async fn ensure_non_empty_stm_summary(
    job: &DistillJob,
    provider: &dyn DistillProvider,
    parsed: &mut DistillResult,
) {
    let non_blank = |key: &str| {
        parsed
            .stm_summary
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    };
    if non_blank("summary") || non_blank("final_answer") || non_blank("user_request") {
        // Normalize: ensure `summary` and the legacy-equal `final_answer` mirror each other.
        let existing = parsed
            .stm_summary
            .get("summary")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                parsed
                    .stm_summary
                    .get("final_answer")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                parsed
                    .stm_summary
                    .get("user_request")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        if let Some(s) = existing {
            parsed.stm_summary.insert("summary".into(), json!(s));
            parsed.stm_summary.insert("final_answer".into(), json!(s));
        }
        return;
    }
    let fallback_msgs = build_stm_checkpoint_messages(
        &job.user_id,
        &job.conversation_id,
        job.round_id,
        &job.last_user,
        &job.assistant_answer,
        &job.messages,
        &job.prior_stm_summaries,
    );
    let text = match provider.complete(fallback_msgs).await {
        Ok(t) if !t.trim().is_empty() => t.trim().to_string(),
        _ => {
            let lu = format!("{:?}", job.last_user.chars().take(240).collect::<String>());
            let aa = format!(
                "{:?}",
                job.assistant_answer.chars().take(240).collect::<String>()
            );
            format!(
                "Checkpoint (round {}): last_user={} assistant={} chunk_messages={} prior_stm={}",
                job.round_id,
                lu,
                aa,
                job.messages.len(),
                job.prior_stm_summaries.len()
            )
        }
    };
    parsed
        .stm_summary
        .insert("summary".into(), json!(text.trim()));
    parsed
        .stm_summary
        .insert("final_answer".into(), json!(text.trim()));
}

fn local_queue_backend_enabled() -> bool {
    std::env::var("DISTILL_QUEUE_BACKEND")
        .or_else(|_| std::env::var("MEMORY_DISTILL_QUEUE_BACKEND"))
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "local" | "sqlite" | "memory"
            )
        })
        .unwrap_or(false)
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
            s if s.starts_with("--memory-service-url=") => {
                memory_url = s.trim_start_matches("--memory-service-url=").to_string();
            }
            _ => {}
        }
        i += 1;
    }

    let queue: Arc<dyn DistillQueue> = if local_queue_backend_enabled() {
        LocalDistillQueue::from_env(settings.clone())
    } else {
        Arc::new(RedisDistillQueue::new(settings.clone())?)
    };
    let provider: Arc<dyn DistillProvider> =
        Arc::new(HttpDistillProvider::new(settings.llm_config()));
    let backend: Arc<dyn MemoryBackend> = Arc::new(HttpMemoryBackend::new(&memory_url)?);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);

    tokio::spawn(async move {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate()).ok();
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = async {
                    match term.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {}
            }
        }
        #[cfg(not(unix))]
        {
            let _ = tokio::signal::ctrl_c().await;
        }
        tracing::info!("shutdown signal received; finishing in-flight distill jobs");
        let _ = shutdown_tx.send(true);
    });

    run_worker_with_shutdown(
        settings,
        WorkerConfig {
            memory_service_url: memory_url,
            once,
            worker_id: default_worker_id(),
            concurrency: distill_concurrency(),
        },
        queue,
        provider,
        backend,
        shutdown_rx,
    )
    .await?;
    Ok(0)
}

#[cfg(test)]
mod retry_tests {
    use super::is_non_retryable_error;

    #[test]
    fn retry_classification_matches_python_auth_and_validation_rules() {
        for non_retry in [
            "HTTP 401: Unauthorized",
            "HTTP 403: memory user scope denied",
            "HTTP 400: bad request",
            "HTTP 422: preferences write requires key",
            "model_not_found: no such model",
            "deploymentnotfound",
        ] {
            assert!(
                is_non_retryable_error(non_retry),
                "expected non-retryable: {non_retry}"
            );
        }
        for retryable in [
            "HTTP 500: Internal server error",
            "HTTP 502: bad gateway",
            "HTTP 503: memory service unreachable",
            "HTTP 429: rate limit exceeded",
            "HTTP 408: request timeout",
            "timeout connecting to LLM",
        ] {
            assert!(
                !is_non_retryable_error(retryable),
                "expected retryable: {retryable}"
            );
        }
    }
}

use reqwest::Client;
use serde_json::Value;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;

pub struct DecisionClient {
    client: Client,
    pub url: String,
    api_key: Option<String>,
    gate: Semaphore,
    in_flight: AtomicUsize,
    pub timeout_budget: Duration,
    pub max_retries: usize,
    pub retry_base_delay: Duration,
}

#[derive(Debug, Clone, Copy)]
pub struct DecisionTuning {
    pub timeout_budget: Duration,
    pub max_retries: usize,
    pub retry_base_delay: Duration,
}

/// Default decision endpoint when `DECISION_API_URL` is unset: empty (disabled).
///
/// An operator must explicitly configure `DECISION_API_URL`; never send user queries
/// to a hardcoded external plaintext HTTP endpoint.
pub const DEFAULT_DECISION_URL: &str = "";

pub struct DecisionOutcome {
    pub body: Value,
    pub attempts: usize,
}

impl DecisionClient {
    pub fn from_env(client: Client) -> Self {
        let url = std::env::var("DECISION_API_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| DEFAULT_DECISION_URL.to_string());
        let url = if url.is_empty() || url.ends_with("/decide") {
            url
        } else {
            format!("{}/decide", url.trim_end_matches('/'))
        };
        let timeout_s = env_f64("DECISION_TIMEOUT", 4.5);
        Self {
            client,
            url,
            api_key: std::env::var("DECISION_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            gate: Semaphore::new(1),
            in_flight: AtomicUsize::new(0),
            timeout_budget: Duration::from_secs_f64(timeout_s),
            max_retries: std::env::var("DECISION_MAX_RETRIES")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(2),
            retry_base_delay: Duration::from_millis(250),
        }
    }

    pub fn with_url(client: Client, url: String, api_key: Option<String>) -> Self {
        Self {
            client,
            url,
            api_key,
            gate: Semaphore::new(1),
            in_flight: AtomicUsize::new(0),
            timeout_budget: Duration::from_secs_f64(4.5),
            max_retries: 2,
            retry_base_delay: Duration::from_millis(250),
        }
    }

    pub fn with_tuning(mut self, tuning: DecisionTuning) -> Self {
        self.timeout_budget = tuning.timeout_budget;
        self.max_retries = tuning.max_retries;
        self.retry_base_delay = tuning.retry_base_delay;
        self
    }

    pub fn is_configured(&self) -> bool {
        !self.url.trim().is_empty()
    }

    pub async fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Relaxed)
    }

    /// Non-blocking single-flight: returns `None` immediately when another
    /// decision call is already in flight (no queueing latency buildup).
    pub async fn decide_nonblocking(
        &self,
        state: Value,
        questions: Value,
    ) -> Option<DecisionOutcome> {
        self.decide_nonblocking_with_budget(state, questions, self.timeout_budget)
            .await
    }

    pub async fn decide_nonblocking_with_budget(
        &self,
        state: Value,
        questions: Value,
        budget: Duration,
    ) -> Option<DecisionOutcome> {
        if !self.is_configured() {
            return None;
        }
        let permit = self.gate.try_acquire().ok()?;
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        let result = self
            .decide_inner(state, questions, budget.min(self.timeout_budget))
            .await;
        self.in_flight.fetch_sub(1, Ordering::Relaxed);
        drop(permit);
        result
    }

    /// Single-flight decision request with bounded 429 retry inside one wall-clock budget.
    pub async fn decide(&self, state: Value, questions: Value) -> Option<DecisionOutcome> {
        if !self.is_configured() {
            return None;
        }
        let _permit = self.gate.acquire().await.ok()?;
        self.in_flight.fetch_add(1, Ordering::Relaxed);
        let result = self
            .decide_inner(state, questions, self.timeout_budget)
            .await;
        self.in_flight
            .fetch_add(1usize.wrapping_neg(), Ordering::Relaxed);
        result
    }

    async fn decide_inner(
        &self,
        state: Value,
        questions: Value,
        budget: Duration,
    ) -> Option<DecisionOutcome> {
        let deadline = Instant::now() + budget;
        for attempt in 1..=(self.max_retries + 1) {
            let remaining = deadline.checked_duration_since(Instant::now())?;
            if remaining < Duration::from_millis(50) {
                return None;
            }
            let mut req = self
                .client
                .post(&self.url)
                .json(&serde_json::json!({"state": state, "questions": questions}))
                .timeout(remaining);
            if let Some(k) = &self.api_key {
                req = req.bearer_auth(k);
            }
            let sent = req.send().await;
            match sent {
                Ok(resp) if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS => {
                    if attempt > self.max_retries {
                        return None;
                    }
                    let shift = (attempt - 1).min(6);
                    let delay =
                        (self.retry_base_delay * (1u32 << shift)).min(Duration::from_secs(2));
                    let now = Instant::now();
                    if delay < deadline.saturating_duration_since(now) {
                        tokio::time::sleep(delay).await;
                        continue;
                    }
                    return None;
                }
                Ok(resp) if resp.status().is_success() => {
                    let body: Value = resp.json().await.ok()?;
                    return Some(DecisionOutcome {
                        body,
                        attempts: attempt,
                    });
                }
                _ => return None,
            }
        }
        None
    }

    pub async fn route_query(&self, question: &str) -> Option<Value> {
        let questions = serde_json::json!({
            "need_graph": {"type": "choice", "instructions": "Does answering this user query benefit from relation triple memory or multi-hop reasoning?", "criteria": {"yes": "Relation triple or multi-hop reasoning needed", "no": "Direct fact lookup"}},
            "need_bm25": {"type": "choice", "instructions": "Does this query contain exact names, codes, identifiers, or specific keywords where BM25 lexical matching helps?", "criteria": {"yes": "Exact identifiers or keywords", "no": "Semantic concept"}},
            "need_rerank": {"type": "choice", "instructions": "Should candidate passages be refined with a Cross-Encoder reranker for higher precision?", "criteria": {"yes": "Precision-sensitive query", "no": "Broad or simple query"}}
        });
        let outcome = self
            .decide(
                Value::String(format!(
                    "User query: {}",
                    &question.chars().take(1500).collect::<String>()
                )),
                questions,
            )
            .await?;
        let answers = outcome.body.get("answers")?;
        Some(serde_json::json!({
            "use_graph": answers.get("need_graph").and_then(|v| v.get("choice")).and_then(|v| v.as_str()) == Some("yes"),
            "use_bm25": answers.get("need_bm25").and_then(|v| v.get("choice")).and_then(|v| v.as_str()) == Some("yes"),
            "use_rerank": answers.get("need_rerank").and_then(|v| v.get("choice")).and_then(|v| v.as_str()) == Some("yes"),
            "raw": answers,
            "attempts": outcome.attempts,
        }))
    }
}

fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|v| *v > 0.0)
        .unwrap_or(default)
}

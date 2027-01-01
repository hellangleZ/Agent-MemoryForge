use axum::{
    http::header,
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use once_cell::sync::Lazy;
use parking_lot::Mutex;
use serde::Serialize;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

pub struct MetricsRegistry {
    started: Instant,
    latency_ms: Mutex<BTreeMap<&'static str, VecDeque<f64>>>,
    counters: Mutex<BTreeMap<&'static str, u64>>,
    cache_counters: Mutex<BTreeMap<&'static str, u64>>,
}

pub static METRICS: Lazy<Arc<MetricsRegistry>> = Lazy::new(|| Arc::new(MetricsRegistry::new()));

impl Default for MetricsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl MetricsRegistry {
    pub fn new() -> Self {
        Self {
            started: Instant::now(),
            latency_ms: Mutex::new(BTreeMap::new()),
            counters: Mutex::new(BTreeMap::new()),
            cache_counters: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn observe(&self, endpoint: &'static str, duration: Duration) {
        let mut map = self.latency_ms.lock();
        let q = map.entry(endpoint).or_default();
        q.push_back(duration.as_secs_f64() * 1000.0);
        if q.len() > 2048 {
            q.pop_front();
        }
        *self.counters.lock().entry(endpoint).or_insert(0) += 1;
    }

    pub fn inc_counter(&self, name: &'static str) {
        *self.counters.lock().entry(name).or_insert(0) += 1;
    }

    pub fn inc_cache(&self, kind: &'static str, hit: bool) {
        let key = if hit {
            match kind {
                "query_vec" | "simple_query_vec" => "query_vec_cache_hits",
                _ => "negative_cache_hits",
            }
        } else {
            match kind {
                "query_vec" | "simple_query_vec" => "query_vec_cache_misses",
                _ => "negative_cache_misses",
            }
        };
        *self.cache_counters.lock().entry(key).or_insert(0) += 1;
    }

    pub fn percentiles(endpoint: &str) -> Option<Percentiles> {
        METRICS.percentiles_for(endpoint)
    }

    pub fn percentiles_for(&self, endpoint: &str) -> Option<Percentiles> {
        let map = self.latency_ms.lock();
        let q = map.get(endpoint)?;
        if q.is_empty() {
            return None;
        }
        let mut v: Vec<f64> = q.iter().copied().collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let at = |p: f64| v[((v.len() - 1) as f64 * p).round() as usize];
        Some(Percentiles {
            count: v.len(),
            p50: at(0.50),
            p95: at(0.95),
            p99: at(0.99),
        })
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        let mut p = BTreeMap::new();
        let keys: Vec<&'static str> = self.latency_ms.lock().keys().copied().collect();
        for key in keys {
            if let Some(pc) = self.percentiles_for(key) {
                p.insert(key, pc);
            }
        }
        MetricsSnapshot {
            uptime_s: self.started.elapsed().as_secs_f64(),
            percentiles_ms: p,
            counters: self.counters.lock().clone(),
            cache: self.cache_counters.lock().clone(),
        }
    }

    pub fn prometheus(&self) -> String {
        let snap = self.snapshot();
        let mut out = String::new();
        out.push_str("# TYPE amf_uptime_seconds gauge\n");
        out.push_str(&format!("amf_uptime_seconds {:.3}\n", snap.uptime_s));
        for (k, pc) in &snap.percentiles_ms {
            for (q, val) in [("p50", pc.p50), ("p95", pc.p95), ("p99", pc.p99)] {
                out.push_str(&format!(
                    "amf_request_latency_ms{{endpoint=\"{}\",quantile=\"{}\"}} {:.3}\n",
                    k, q, val
                ));
            }
        }
        for (k, v) in &snap.counters {
            out.push_str(&format!("amf_{}_total {}\n", k, v));
        }
        for (k, v) in &snap.cache {
            out.push_str(&format!("amf_{} {}\n", k, v));
        }
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Percentiles {
    pub count: usize,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricsSnapshot {
    pub uptime_s: f64,
    pub percentiles_ms: BTreeMap<&'static str, Percentiles>,
    pub counters: BTreeMap<&'static str, u64>,
    pub cache: BTreeMap<&'static str, u64>,
}

pub async fn prometheus_handler() -> Response {
    (
        [(
            header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        METRICS.prometheus(),
    )
        .into_response()
}
pub async fn metrics_json_handler() -> axum::Json<MetricsSnapshot> {
    axum::Json(METRICS.snapshot())
}

pub fn metrics_router<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/metrics", get(prometheus_handler))
        .route("/metrics.json", get(metrics_json_handler))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn record_then_metrics_and_metrics_json_both_return_200() {
        METRICS.observe("snapshot_self_deadlock_probe", Duration::from_millis(12));
        let router: Router = metrics_router();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });
        let client = reqwest::Client::new();
        for path in ["/metrics", "/metrics.json"] {
            let resp = tokio::time::timeout(
                Duration::from_secs(2),
                client.get(format!("http://{addr}{path}")).send(),
            )
            .await
            .expect("metrics endpoint must not deadlock")
            .unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::OK);
            let body = resp.text().await.unwrap();
            assert!(body.contains("snapshot_self_deadlock_probe"));
        }
    }
}

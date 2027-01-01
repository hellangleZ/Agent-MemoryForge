use parking_lot::Mutex;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, VecDeque},
    time::{Duration, Instant},
};

struct VecCacheEntry {
    embedding: Vec<f32>,
    stored_at: Instant,
}

pub struct JinaClient {
    client: Client,
    pub embed_url: String,
    pub rerank_url: String,
    api_key: Option<String>,
    pub embed_model: String,
    pub rerank_model: String,
    cache_ttl: Duration,
    cache: Mutex<(HashMap<String, VecCacheEntry>, VecDeque<String>, usize)>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RerankResult {
    pub index: usize,
    pub relevance_score: f64,
}

impl JinaClient {
    pub fn from_env(client: Client) -> Self {
        let base = std::env::var("JINA_BASE_URL")
            .or_else(|_| std::env::var("A102_JINA_BASE_URL"))
            .unwrap_or_else(|_| "https://api.jina.ai".to_string());
        let base = base.trim_end_matches('/').to_string();
        let embed_url = std::env::var("JINA_EMBEDDING_URL")
            .or_else(|_| std::env::var("EMBEDDING_SERVICE_URL"))
            .unwrap_or_else(|_| format!("{base}/v1/embeddings"));
        let rerank_url = std::env::var("JINA_RERANK_URL")
            .or_else(|_| std::env::var("RERANK_URL"))
            .unwrap_or_else(|_| {
                if let Ok(rb) = std::env::var("RERANK_BASE_URL") {
                    format!("{}/v1/rerank", rb.trim_end_matches('/'))
                } else {
                    format!("{base}/v1/rerank")
                }
            });
        Self {
            client,
            embed_url,
            rerank_url,
            api_key: std::env::var("JINA_API_KEY")
                .or_else(|_| std::env::var("EMBEDDING_API_KEY"))
                .ok()
                .filter(|s| !s.trim().is_empty()),
            embed_model: std::env::var("JINA_EMBEDDING_MODEL")
                .or_else(|_| std::env::var("EMBEDDING_MODEL_NAME"))
                .unwrap_or_else(|_| "jina-embeddings-v3".into()),
            rerank_model: std::env::var("JINA_RERANK_MODEL")
                .or_else(|_| std::env::var("RERANK_MODEL"))
                .unwrap_or_else(|_| "jina-reranker-v2-base-multilingual".into()),
            cache_ttl: Duration::from_secs(
                std::env::var("JINA_VECTOR_CACHE_TTL_S")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(300),
            ),
            cache: Mutex::new((HashMap::new(), VecDeque::new(), 4096)),
        }
    }

    pub fn from_urls(
        client: Client,
        base_url: &str,
        api_key: Option<String>,
        embed_model: &str,
        rerank_model: &str,
    ) -> Self {
        let base = base_url.trim_end_matches('/');
        Self {
            client,
            embed_url: format!("{base}/v1/embeddings"),
            rerank_url: format!("{base}/v1/rerank"),
            api_key,
            embed_model: embed_model.to_string(),
            rerank_model: rerank_model.to_string(),
            cache_ttl: Duration::from_secs(300),
            cache: Mutex::new((HashMap::new(), VecDeque::new(), 4096)),
        }
    }

    fn key_hash(&self, text: &str) -> String {
        let mut h = Sha256::new();
        h.update(self.embed_model.as_bytes());
        h.update([0]);
        h.update(text.as_bytes());
        hex_string(&h.finalize())
    }

    pub async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let key = self.key_hash(text);
        {
            let guard = self.cache.lock();
            if let Some(entry) = guard.0.get(&key) {
                if entry.stored_at.elapsed() < self.cache_ttl {
                    amf_metrics::METRICS.inc_cache("query_vec", true);
                    return Ok(entry.embedding.clone());
                }
            }
        }
        amf_metrics::METRICS.inc_cache("query_vec", false);
        let vecs = self.embed_batch(&[text]).await?;
        let vec = vecs
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no embedding returned"))?;
        {
            let mut guard = self.cache.lock();
            if !guard.0.contains_key(&key) {
                if guard.2 >= 4096 {
                    if let Some(old) = guard.1.pop_front() {
                        guard.0.remove(&old);
                    }
                } else {
                    guard.2 += 1;
                }
            }
            guard.1.push_back(key.clone());
            guard.0.insert(
                key,
                VecCacheEntry {
                    embedding: normalize_vec(&vec),
                    stored_at: Instant::now(),
                },
            );
        }
        Ok(vec)
    }

    pub async fn embed_batch(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let mut req = self.client.post(&self.embed_url).json(&json!({
            "model": self.embed_model,
            "input": texts,
            "task": "retrieval.query",
        }));
        if let Some(k) = &self.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req.timeout(Duration::from_secs(15)).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("embedding endpoint returned HTTP {}", resp.status());
        }
        let body: serde_json::Value = resp.json().await?;
        let mut data: Vec<(usize, Vec<f32>)> = Vec::new();
        if let Some(arr) = body.get("data").and_then(|v| v.as_array()) {
            for item in arr {
                let idx = item.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                let vec = parse_embedding(item.get("embedding"));
                data.push((idx, vec));
            }
        }
        if data.len() != texts.len() {
            anyhow::bail!(
                "embedding count {} != input count {}",
                data.len(),
                texts.len()
            );
        }
        data.sort_by_key(|(i, _)| *i);
        Ok(data.into_iter().map(|(_, v)| normalize_vec(&v)).collect())
    }

    pub async fn rerank(
        &self,
        query: &str,
        documents: &[String],
        top_n: usize,
    ) -> anyhow::Result<Vec<RerankResult>> {
        let mut req = self.client.post(&self.rerank_url).json(&json!({
            "model": self.rerank_model,
            "query": query,
            "documents": documents,
            "top_n": top_n.min(documents.len()),
        }));
        if let Some(k) = &self.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req.timeout(Duration::from_secs(15)).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("rerank endpoint returned HTTP {}", resp.status());
        }
        let body: serde_json::Value = resp.json().await?;
        let results = body
            .get("results")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(results
            .into_iter()
            .filter_map(|v| serde_json::from_value(v).ok())
            .collect())
    }

    pub fn validate_url(&self) -> bool {
        Url::parse(&self.embed_url).is_ok()
    }
}

pub fn normalize_vec(v: &[f32]) -> Vec<f32> {
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= 1e-12 {
        return v.to_vec();
    }
    v.iter().map(|x| x / norm).collect()
}

fn parse_embedding(v: Option<&serde_json::Value>) -> Vec<f32> {
    match v {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(|x| x.as_f64().map(|f| f as f32))
            .collect(),
        Some(serde_json::Value::String(s)) => {
            use base64::Engine;
            match base64::engine::general_purpose::STANDARD.decode(s.as_bytes()) {
                Ok(bytes) => bytes
                    .chunks_exact(4)
                    .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                    .collect(),
                Err(_) => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

pub fn cosine_normalized(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    #[cfg(target_arch = "aarch64")]
    {
        unsafe { dot_neon(a, b) }
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
    }
}

#[cfg(target_arch = "aarch64")]
unsafe fn dot_neon(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    let n = a.len().min(b.len());
    let mut i = 0usize;
    let mut acc = vdupq_n_f32(0.0);
    while i + 4 <= n {
        let va = vld1q_f32(a.as_ptr().add(i));
        let vb = vld1q_f32(b.as_ptr().add(i));
        acc = vfmaq_f32(acc, va, vb);
        i += 4;
    }
    let mut sum = vaddvq_f32(acc);
    while i < n {
        sum += *a.get_unchecked(i) * *b.get_unchecked(i);
        i += 1;
    }
    sum
}

fn hex_string(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn simd_cosine_matches_reference_and_normalization() {
        let raw = vec![3.0f32, 4.0f32];
        let n = normalize_vec(&raw);
        assert!((n[0] - 0.6).abs() < 1e-6);
        assert!((n[1] - 0.8).abs() < 1e-6);
        let c = cosine_normalized(&n, &n);
        assert!((c - 1.0).abs() < 1e-5);
        let v_long: Vec<f32> = (0..1030).map(|i| (i as f32).sin()).collect();
        let vn = normalize_vec(&v_long);
        assert!((cosine_normalized(&vn, &vn) - 1.0).abs() < 1e-4);
    }
}

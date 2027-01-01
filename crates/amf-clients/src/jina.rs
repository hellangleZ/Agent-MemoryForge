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
    cache: Mutex<(HashMap<String, VecCacheEntry>, VecDeque<String>)>,
    is_azure: bool,
    azure_config_error: Option<String>,
}

const AZURE_MISSING_MSG: &str =
    "Azure embedding config missing. Need AZURE_EMBEDDING_BASE_URL/AZURE_EMBEDDING_API_KEY/AZURE_EMBEDDING_DEPLOYMENT";
const VECTOR_CACHE_CAPACITY: usize = 4096;

fn azure_provider_from_env() -> bool {
    std::env::var("EMBEDDING_PROVIDER")
        .map(|v| v.trim().eq_ignore_ascii_case("azure"))
        .unwrap_or(false)
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

#[derive(Debug, Clone, Deserialize)]
pub struct RerankResult {
    pub index: usize,
    pub relevance_score: f64,
}

impl JinaClient {
    pub fn from_env(client: Client) -> Self {
        if azure_provider_from_env() {
            let azure = match (
                non_empty_env("AZURE_EMBEDDING_BASE_URL"),
                non_empty_env("AZURE_EMBEDDING_API_KEY"),
                non_empty_env("AZURE_EMBEDDING_DEPLOYMENT"),
            ) {
                (Some(b), Some(k), Some(d)) => {
                    Some((format!("{}/embeddings", b.trim_end_matches('/')), k, d))
                }
                _ => None,
            };
            return Self {
                client,
                embed_url: azure
                    .as_ref()
                    .map(|(u, _, _)| u.clone())
                    .unwrap_or_default(),
                rerank_url: std::env::var("JINA_RERANK_URL")
                    .or_else(|_| std::env::var("RERANK_URL"))
                    .unwrap_or_else(|_| "https://api.jina.ai/v1/rerank".to_string()),
                api_key: azure.as_ref().map(|(_, k, _)| k.clone()),
                embed_model: azure
                    .as_ref()
                    .map(|(_, _, m)| m.clone())
                    .unwrap_or_default(),
                rerank_model: std::env::var("JINA_RERANK_MODEL")
                    .or_else(|_| std::env::var("RERANK_MODEL"))
                    .unwrap_or_else(|_| "jina-reranker-v2-base-multilingual".into()),
                cache_ttl: Duration::from_secs(
                    std::env::var("JINA_VECTOR_CACHE_TTL_S")
                        .ok()
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(300),
                ),
                cache: Mutex::new((HashMap::new(), VecDeque::new())),
                is_azure: true,
                azure_config_error: if azure.is_none() {
                    Some(AZURE_MISSING_MSG.to_string())
                } else {
                    None
                },
            };
        }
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
            cache: Mutex::new((HashMap::new(), VecDeque::new())),
            is_azure: false,
            azure_config_error: None,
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
            cache: Mutex::new((HashMap::new(), VecDeque::new())),
            is_azure: false,
            azure_config_error: None,
        }
    }

    fn embed_request(
        &self,
        texts: &[&str],
    ) -> anyhow::Result<(String, Option<String>, serde_json::Value)> {
        if self.is_azure {
            if let Some(err) = &self.azure_config_error {
                anyhow::bail!("{err}");
            }
            if self.embed_url.is_empty()
                || self.api_key.as_deref().unwrap_or("").is_empty()
                || self.embed_model.is_empty()
            {
                anyhow::bail!("{AZURE_MISSING_MSG}");
            }
            return Ok((
                self.embed_url.clone(),
                self.api_key.clone(),
                json!({"model": self.embed_model, "input": texts}),
            ));
        }
        let mut body = json!({
            "model": self.embed_model,
            "input": texts,
        });
        // Strict OpenAI-compatible /v1/embeddings providers reject Jina-only `task`.
        if let Some(task) = non_empty_env("JINA_EMBEDDING_TASK") {
            body["task"] = serde_json::Value::String(task);
        } else if self.embed_url.to_lowercase().contains("jina") {
            body["task"] = json!("retrieval.query");
        }
        Ok((self.embed_url.clone(), self.api_key.clone(), body))
    }

    fn key_hash(&self, text: &str) -> String {
        let mut h = Sha256::new();
        h.update(self.embed_model.as_bytes());
        h.update([0]);
        h.update(text.as_bytes());
        hex_string(&h.finalize())
    }

    fn cache_get(&self, key: &str) -> Option<Vec<f32>> {
        let mut guard = self.cache.lock();
        if let Some(entry) = guard.0.get(key) {
            if entry.stored_at.elapsed() < self.cache_ttl {
                return Some(entry.embedding.clone());
            }
        }
        // Not found or expired: drop expired entry from both map and queue so counts stay exact.
        if guard.0.remove(key).is_some() {
            guard.1.retain(|k| k != key);
        }
        None
    }

    fn cache_store(&self, key: String, vec: Vec<f32>) {
        let mut guard = self.cache.lock();
        if guard.0.contains_key(&key) {
            // Overwrite existing key: remove old LRU position so queue never holds duplicate keys.
            guard.1.retain(|k| k != &key);
        } else {
            // Brand-new key: evict oldest entries until there is room.
            while guard.0.len() >= VECTOR_CACHE_CAPACITY {
                match guard.1.pop_front() {
                    Some(old_key) => {
                        guard.0.remove(&old_key);
                    }
                    None => break,
                }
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

    pub async fn embed(&self, text: &str) -> anyhow::Result<Vec<f32>> {
        let key = self.key_hash(text);
        if let Some(hit) = self.cache_get(&key) {
            amf_metrics::METRICS.inc_cache("query_vec", true);
            return Ok(hit);
        }
        amf_metrics::METRICS.inc_cache("query_vec", false);
        let vecs = self.embed_batch(&[text]).await?;
        let vec = vecs
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no embedding returned"))?;
        self.cache_store(key, vec.clone());
        Ok(vec)
    }

    pub async fn embed_batch(&self, texts: &[&str]) -> anyhow::Result<Vec<Vec<f32>>> {
        if texts.is_empty() {
            return Ok(Vec::new());
        }
        let (url, api_key, body) = self.embed_request(texts)?;
        let mut req = self.client.post(&url).json(&body);
        if let Some(k) = &api_key {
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
                    .as_chunks::<4>()
                    .0
                    .iter()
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

    static ENV_LOCK: std::sync::LazyLock<tokio::sync::Mutex<()>> =
        std::sync::LazyLock::new(|| tokio::sync::Mutex::new(()));

    fn clear_embed_env() {
        for key in [
            "EMBEDDING_PROVIDER",
            "AZURE_EMBEDDING_BASE_URL",
            "AZURE_EMBEDDING_API_KEY",
            "AZURE_EMBEDDING_DEPLOYMENT",
            "JINA_BASE_URL",
            "A102_JINA_BASE_URL",
            "JINA_EMBEDDING_URL",
            "EMBEDDING_SERVICE_URL",
            "JINA_API_KEY",
            "EMBEDDING_API_KEY",
            "JINA_EMBEDDING_MODEL",
            "EMBEDDING_MODEL_NAME",
            "JINA_EMBEDDING_TASK",
        ] {
            std::env::remove_var(key);
        }
    }

    struct MockHttpServer {
        url: String,
        received: std::sync::Arc<std::sync::Mutex<Vec<(String, String, serde_json::Value)>>>,
        stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(self.url.trim_start_matches("http://"));
        }
    }

    fn spawn_embedding_server(path_prefix: &str) -> MockHttpServer {
        use std::io::{BufRead, BufReader, Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let received = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let rec_clone = received.clone();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_clone = stop.clone();
        let prefix = path_prefix.to_string();
        std::thread::spawn(move || {
            while !stop_clone.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        stream.set_nonblocking(false).ok();
                        stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                        let mut reader = BufReader::new(stream.try_clone().unwrap());
                        let mut line = String::new();
                        if reader.read_line(&mut line).is_err() || line.is_empty() {
                            continue;
                        }
                        let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                        let mut headers = String::new();
                        let mut content_len = 0usize;
                        loop {
                            let mut hl = String::new();
                            if reader.read_line(&mut hl).is_err() || hl == "\r\n" || hl.is_empty() {
                                break;
                            }
                            if let Some(v) = hl.to_ascii_lowercase().strip_prefix("content-length:")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                            headers.push_str(&hl);
                        }
                        let mut body = vec![0u8; content_len];
                        let _ = reader.read_exact(&mut body);
                        let val: serde_json::Value =
                            serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
                        let is_expected = if prefix.is_empty() {
                            true
                        } else {
                            path.starts_with(&prefix)
                        };
                        if is_expected {
                            rec_clone.lock().unwrap().push((path, headers, val.clone()));
                        }
                        let inputs = val
                            .get("input")
                            .and_then(|v| v.as_array())
                            .cloned()
                            .unwrap_or_default();
                        let data: Vec<serde_json::Value> = inputs
                            .iter()
                            .enumerate()
                            .map(|(i, _)| serde_json::json!({"index": i, "embedding": [3.0, 4.0]}))
                            .collect();
                        let payload =
                            serde_json::json!({"object": "list", "data": data}).to_string();
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            payload.len(),
                            payload
                        );
                        let _ = stream.write_all(resp.as_bytes());
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        MockHttpServer {
            url: format!("http://{addr}"),
            received,
            stop,
        }
    }

    #[tokio::test]
    async fn azure_embedder_posts_openai_shape_without_task_and_bearer_key() {
        let _guard = ENV_LOCK.lock().await;
        clear_embed_env();
        let srv = spawn_embedding_server("");
        std::env::set_var("EMBEDDING_PROVIDER", "Azure");
        std::env::set_var(
            "AZURE_EMBEDDING_BASE_URL",
            format!("{}/openai/v1/", srv.url),
        );
        std::env::set_var("AZURE_EMBEDDING_API_KEY", "azure-secret-key");
        std::env::set_var("AZURE_EMBEDDING_DEPLOYMENT", "emb-deployment-1");

        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let jina = JinaClient::from_env(client);
        assert_eq!(jina.embed_model, "emb-deployment-1");
        assert_eq!(jina.embed_url, format!("{}/openai/v1/embeddings", srv.url));
        let vecs = jina.embed_batch(&["hello", "world"]).await.unwrap();
        assert_eq!(vecs.len(), 2);
        assert!((vecs[0][0] - 0.6).abs() < 1e-5);

        let recs = srv.received.lock().unwrap();
        assert_eq!(recs.len(), 1);
        assert_eq!(recs[0].0, "/openai/v1/embeddings");
        assert!(recs[0]
            .1
            .to_ascii_lowercase()
            .contains("authorization: bearer azure-secret-key"));
        assert_eq!(recs[0].2["model"], serde_json::json!("emb-deployment-1"));
        assert_eq!(recs[0].2["input"], serde_json::json!(["hello", "world"]));
        assert!(
            recs[0].2.get("task").is_none(),
            "Azure request must not include task: {}",
            recs[0].2
        );
        drop(recs);
        clear_embed_env();
    }

    #[tokio::test]
    async fn azure_missing_config_bails_with_python_message() {
        let _guard = ENV_LOCK.lock().await;
        clear_embed_env();
        std::env::set_var("EMBEDDING_PROVIDER", "azure");
        std::env::set_var("AZURE_EMBEDDING_API_KEY", "only-key");
        let jina = JinaClient::from_env(Client::new());
        let err = jina.embed_batch(&["hi"]).await.unwrap_err().to_string();
        assert_eq!(err, AZURE_MISSING_MSG);
        clear_embed_env();
    }

    #[tokio::test]
    async fn non_jina_embedding_omits_task_unless_explicitly_configured() {
        let _guard = ENV_LOCK.lock().await;
        clear_embed_env();
        let srv = spawn_embedding_server("");
        std::env::set_var(
            "EMBEDDING_SERVICE_URL",
            format!("{}/v1/embeddings", srv.url),
        );
        std::env::set_var("EMBEDDING_MODEL_NAME", "local-bge");
        let jina = JinaClient::from_env(Client::new());
        jina.embed_batch(&["a"]).await.unwrap();
        {
            let recs = srv.received.lock().unwrap();
            assert_eq!(recs.len(), 1);
            assert!(
                recs[0].2.get("task").is_none(),
                "non-Jina URL must omit task: {}",
                recs[0].2
            );
            assert_eq!(recs[0].2["model"], serde_json::json!("local-bge"));
        }
        // Explicit JINA_EMBEDDING_TASK opt-in includes task even on custom URLs.
        std::env::set_var("JINA_EMBEDDING_TASK", "retrieval.passage");
        jina.embed_batch(&["b"]).await.unwrap();
        {
            let recs = srv.received.lock().unwrap();
            assert_eq!(recs[1].2["task"], serde_json::json!("retrieval.passage"));
        }
        clear_embed_env();

        // Jina URL includes default retrieval.query task.
        std::env::set_var(
            "EMBEDDING_SERVICE_URL",
            format!("{}/jina/v1/embeddings", srv.url),
        );
        let jina2 = JinaClient::from_env(Client::new());
        jina2.embed_batch(&["c"]).await.unwrap();
        {
            let recs = srv.received.lock().unwrap();
            assert_eq!(recs[2].2["task"], serde_json::json!("retrieval.query"));
        }
        clear_embed_env();
    }

    #[tokio::test]
    async fn vector_cache_stores_multiple_distinct_entries_and_dedupes_overwrites() {
        let _guard = ENV_LOCK.lock().await;
        clear_embed_env();
        let srv = spawn_embedding_server("");
        std::env::set_var(
            "EMBEDDING_SERVICE_URL",
            format!("{}/v1/embeddings", srv.url),
        );
        let client = JinaClient::from_env(Client::new());

        // Three distinct texts must all be cached; subsequent embed() hits must make ZERO new HTTP calls.
        for text in ["q1", "q2", "q3"] {
            client.embed(text).await.unwrap();
        }
        assert_eq!(
            srv.received.lock().unwrap().len(),
            3,
            "first fetch per query calls HTTP once"
        );
        for text in ["q1", "q2", "q3"] {
            let v = client.embed(text).await.unwrap();
            assert!((v.iter().map(|x| x * x).sum::<f32>() - 1.0).abs() < 1e-4);
        }
        assert_eq!(
            srv.received.lock().unwrap().len(),
            3,
            "cache must hold all 3 entries (not capacity=1) and serve them without HTTP"
        );
        assert_eq!(client.cache.lock().0.len(), 3);

        // Overwriting an existing key must not push duplicate keys into the LRU queue.
        for _ in 0..10 {
            client.cache_store("k_dup".to_string(), vec![1.0, 0.0]);
        }
        {
            let guard = client.cache.lock();
            assert_eq!(guard.0.len(), 4); // q1,q2,q3,k_dup
            assert_eq!(guard.1.len(), 4, "VecDeque must not contain duplicate keys");
            assert_eq!(guard.1.iter().filter(|k| *k == "k_dup").count(), 1);
        }

        // Expired entries are removed from both map and queue on read.
        {
            let mut guard = client.cache.lock();
            if let Some(e) = guard.0.get_mut("k_dup") {
                e.stored_at = Instant::now() - Duration::from_secs(3600);
            }
        }
        assert!(client.cache_get("k_dup").is_none());
        {
            let guard = client.cache.lock();
            assert!(!guard.0.contains_key("k_dup"));
            assert!(!guard.1.contains(&"k_dup".to_string()));
        }

        // Capacity eviction at VECTOR_CACHE_CAPACITY never exceeds capacity and evicts FIFO oldest.
        for i in 0..(VECTOR_CACHE_CAPACITY + 5) {
            client.cache_store(format!("bulk_{i}"), vec![0.5, 0.5]);
        }
        {
            let guard = client.cache.lock();
            assert_eq!(guard.0.len(), VECTOR_CACHE_CAPACITY);
            assert_eq!(guard.1.len(), VECTOR_CACHE_CAPACITY);
            assert!(
                !guard.0.contains_key("q1"),
                "oldest keys should have been evicted"
            );
            assert!(guard
                .0
                .contains_key(&format!("bulk_{}", VECTOR_CACHE_CAPACITY + 4)));
        }
        clear_embed_env();
    }
}

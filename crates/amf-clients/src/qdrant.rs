use reqwest::Client;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct QdrantPoint {
    pub id: String,
    pub vector: Vec<f32>,
    pub payload: Value,
}

pub struct QdrantClient {
    client: Client,
    pub base_url: String,
    pub collection: String,
    api_key: Option<String>,
}

impl QdrantClient {
    pub fn from_env(client: Client) -> Self {
        let base = std::env::var("QDRANT_BASE_URL")
            .or_else(|_| std::env::var("QDRANT_URL"))
            .unwrap_or_else(|_| "http://127.0.0.1:6333".into());
        Self {
            client,
            base_url: base.trim_end_matches('/').to_string(),
            collection: std::env::var("QDRANT_COLLECTION")
                .unwrap_or_else(|_| "byrag_amf_memory".into()),
            api_key: std::env::var("QDRANT_API_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
        }
    }

    fn url(&self, path: &str) -> String {
        let b = &self.base_url;
        let b = if b.ends_with("/qdrant") {
            b.clone()
        } else {
            format!("{b}/qdrant")
        };
        format!("{b}/collections/{}{}", self.collection, path)
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let r = self.client.request(method, self.url(path));
        match &self.api_key {
            Some(k) => r.header("api-key", k.as_str()),
            None => r,
        }
    }

    pub async fn ensure_collection(&self, dim: usize) -> anyhow::Result<()> {
        let resp = self
            .req(reqwest::Method::PUT, "")
            .json(&json!({
                "vectors": {"size": dim, "distance": "Cosine"}
            }))
            .send()
            .await?;
        if resp.status().is_success() || resp.status().as_u16() == 409 {
            return Ok(());
        }
        anyhow::bail!("qdrant create collection HTTP {}", resp.status())
    }

    pub async fn upsert(&self, points: &[QdrantPoint]) -> anyhow::Result<()> {
        if points.is_empty() {
            return Ok(());
        }
        let pts: Vec<Value> = points
            .iter()
            .map(|p| json!({"id": p.id, "vector": p.vector, "payload": p.payload}))
            .collect();
        let resp = self
            .req(reqwest::Method::PUT, "/points?wait=true")
            .json(&json!({"points": pts}))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("qdrant upsert HTTP {}", resp.status());
        }
        Ok(())
    }

    pub async fn search(
        &self,
        vector: &[f32],
        limit: usize,
        filter: Option<Value>,
    ) -> anyhow::Result<Vec<Value>> {
        let mut body = json!({"vector": vector, "limit": limit, "with_payload": true});
        if let Some(f) = filter {
            body["filter"] = f;
        }
        let resp = self
            .req(reqwest::Method::POST, "/points/search")
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("qdrant search HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        Ok(val
            .get("result")
            .and_then(|r| r.as_array())
            .cloned()
            .unwrap_or_default())
    }

    pub async fn delete_filter(&self, filter: Value) -> anyhow::Result<()> {
        let resp = self
            .req(reqwest::Method::POST, "/points/delete?wait=true")
            .json(&json!({"filter": filter}))
            .send()
            .await?;
        if !resp.status().is_success() {
            anyhow::bail!("qdrant delete HTTP {}", resp.status());
        }
        Ok(())
    }
}

impl QdrantClient {
    pub fn with_url(
        client: Client,
        base_url: String,
        collection: String,
        api_key: Option<String>,
    ) -> Self {
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            collection,
            api_key,
        }
    }
}

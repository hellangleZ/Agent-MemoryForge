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
    base_path: String,
}

impl QdrantClient {
    /// Build a client from environment variables.
    ///
    /// `QDRANT_BASE_URL` (preferred) or `QDRANT_URL` is used verbatim as the REST root
    /// (`{base}/collections/<collection>/...`), so a standard Qdrant at
    /// `http://127.0.0.1:6333` works out of the box. If your deployment sits behind an
    /// `/qdrant` reverse-proxy prefix, include `/qdrant` in `QDRANT_BASE_URL` or set
    /// `QDRANT_USE_PROXY_SUBPATH=1`.
    pub fn from_env(client: Client) -> Self {
        let base = non_empty_env("QDRANT_BASE_URL")
            .or_else(|| non_empty_env("QDRANT_URL"))
            .unwrap_or_else(|| "http://127.0.0.1:6333".into());
        let proxy_subpath = std::env::var("QDRANT_USE_PROXY_SUBPATH")
            .ok()
            .map(|v| {
                let v = v.trim();
                v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
            })
            .unwrap_or(false);
        Self {
            client,
            base_url: base.trim_end_matches('/').to_string(),
            collection: non_empty_env("QDRANT_COLLECTION")
                .unwrap_or_else(|| "byrag_amf_memory".into()),
            api_key: non_empty_env("QDRANT_API_KEY"),
            base_path: if proxy_subpath {
                "/qdrant".into()
            } else {
                String::new()
            },
        }
    }

    fn url(&self, path: &str) -> String {
        let b = self.base_url.trim_end_matches('/');
        let prefix = self.base_path.trim_end_matches('/');
        // Avoid double-appending when `base_url` itself already ends with `/qdrant`.
        let effective = if prefix.is_empty() || b.ends_with(prefix) {
            b.to_string()
        } else {
            format!("{b}{prefix}")
        };
        format!("{effective}/collections/{}{}", self.collection, path)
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

    /// Construct a client for the legacy A102 gateway layout: appends `/qdrant` to a
    /// bare origin (kept for backwards compatibility with existing `with_url` callers
    /// and A102 proxy mocks). Use [`QdrantClient::with_base_url`] or
    /// [`QdrantClient::from_env`] for standard Qdrant REST paths (`/collections/...`).
    pub fn with_url(
        client: Client,
        base_url: String,
        collection: String,
        api_key: Option<String>,
    ) -> Self {
        let clean_base = base_url.trim_end_matches('/').to_string();
        let base_path = if clean_base.ends_with("/qdrant") {
            String::new()
        } else {
            "/qdrant".to_string()
        };
        Self {
            client,
            base_url: clean_base,
            collection,
            api_key,
            base_path,
        }
    }

    /// Construct a client using standard Qdrant REST paths (`{base_url}/collections/...`)
    /// without any `/qdrant` reverse-proxy prefix.
    pub fn with_base_url(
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
            base_path: String::new(),
        }
    }

    /// Override the reverse-proxy path prefix (e.g. `"/qdrant"` or `""`).
    pub fn with_base_path(mut self, subpath: &str) -> Self {
        let trimmed = subpath.trim();
        self.base_path = if trimmed.is_empty() || trimmed == "/" {
            String::new()
        } else {
            format!("/{}", trimmed.trim_matches('/'))
        };
        self
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

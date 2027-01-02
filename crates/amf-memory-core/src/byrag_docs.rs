//! Opt-in BY_RAG document-RAG projection client (`byrag-rag` `/api/retrieve`).
//!
//! Disabled by default: nothing runs unless `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED`
//! is truthy AND `AGENT_MEMORY_BYRAG_DOCS_URL` + `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY`
//! are non-empty. When enabled, fetches document evidence using the caller's
//! authenticated tenant/workspace/user identity headers (`X-Byrag-Tenant-Key`,
//! `X-Tenant-Id`, `X-Workspace-Id`, `X-Actor-User-Id`) — never `/api/query` (no LLM).

use serde_json::{json, Value};
use std::time::Duration;

pub const ENV_DOCS_FANOUT_ENABLED: &str = "AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED";
pub const ENV_DOCS_URL: &str = "AGENT_MEMORY_BYRAG_DOCS_URL";
pub const ENV_PROJECTION_KEY: &str = "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY";
pub const ENV_DOCS_TIMEOUT_MS: &str = "AGENT_MEMORY_BYRAG_DOCS_TIMEOUT_MS";
pub const ENV_DOCS_TOP_K: &str = "AGENT_MEMORY_BYRAG_DOCS_TOP_K";
pub const ENV_DOCS_GRAPH: &str = "AGENT_MEMORY_BYRAG_DOCS_GRAPH_ENABLED";
pub const ENV_DOCS_RERANK: &str = "AGENT_MEMORY_BYRAG_DOCS_RERANK_ENABLED";

pub const DEFAULT_DOCS_TIMEOUT_MS: u64 = 2000;
pub const MAX_DOCS_TIMEOUT_MS: u64 = 15_000;
pub const DEFAULT_DOCS_TOP_K: u32 = 5;

fn truthy(raw: Option<&str>) -> bool {
    raw.map(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
    .unwrap_or(false)
}

#[derive(Clone)]
pub struct ByragDocsConfig {
    pub base_url: String,
    pub projection_key: String,
    pub timeout: Duration,
    pub top_k: u32,
    pub use_graph: Option<bool>,
    pub use_rerank: Option<bool>,
}

impl std::fmt::Debug for ByragDocsConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByragDocsConfig")
            .field("base_url", &self.base_url)
            .field("projection_key", &"<redacted>")
            .field("timeout", &self.timeout)
            .field("top_k", &self.top_k)
            .finish()
    }
}

impl ByragDocsConfig {
    pub fn from_env() -> Option<Self> {
        if !truthy(std::env::var(ENV_DOCS_FANOUT_ENABLED).ok().as_deref()) {
            return None;
        }
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    pub fn from_lookup<F>(get: F) -> Option<Self>
    where
        F: Fn(&str) -> Option<String>,
    {
        if !truthy(get(ENV_DOCS_FANOUT_ENABLED).as_deref()) {
            return None;
        }
        let base_url = get(ENV_DOCS_URL)?.trim().trim_end_matches('/').to_string();
        let projection_key = get(ENV_PROJECTION_KEY)?.trim().to_string();
        if base_url.is_empty() || projection_key.is_empty() {
            return None;
        }
        let timeout_ms = get(ENV_DOCS_TIMEOUT_MS)
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_DOCS_TIMEOUT_MS)
            .clamp(100, MAX_DOCS_TIMEOUT_MS);
        let top_k = get(ENV_DOCS_TOP_K)
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(DEFAULT_DOCS_TOP_K)
            .clamp(1, 20);
        Some(Self {
            base_url,
            projection_key,
            timeout: Duration::from_millis(timeout_ms),
            top_k,
            use_graph: get(ENV_DOCS_GRAPH)
                .filter(|s| !s.trim().is_empty())
                .map(|s| truthy(Some(&s))),
            use_rerank: get(ENV_DOCS_RERANK)
                .filter(|s| !s.trim().is_empty())
                .map(|s| truthy(Some(&s))),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocsCallerIdentity {
    pub tenant_id: String,
    pub workspace_id: String,
    pub actor_user_id: Option<String>,
}

pub struct ByragDocsClient {
    config: ByragDocsConfig,
    http: reqwest::Client,
}

impl ByragDocsClient {
    pub fn from_env() -> Option<Self> {
        Self::new(ByragDocsConfig::from_env()?)
    }

    /// Fact publication is independent of document retrieval and memory storage.
    pub fn for_graph() -> Option<Self> {
        if !truthy(
            std::env::var("AGENT_MEMORY_BYRAG_GRAPH_WRITE_ENABLED")
                .ok()
                .as_deref(),
        ) {
            return None;
        }
        let config = ByragDocsConfig::from_lookup(|key| match key {
            ENV_DOCS_FANOUT_ENABLED => Some("1".into()),
            ENV_DOCS_URL => std::env::var("AGENT_MEMORY_BYRAG_RAG_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| std::env::var(key).ok()),
            k => std::env::var(k).ok(),
        })?;
        Self::new(config)
    }

    fn scoped(
        &self,
        req: reqwest::RequestBuilder,
        identity: &DocsCallerIdentity,
    ) -> reqwest::RequestBuilder {
        let req = req
            .header("X-Byrag-Tenant-Key", &self.config.projection_key)
            .header("X-Tenant-Id", identity.tenant_id.trim())
            .header("X-Workspace-Id", identity.workspace_id.trim());
        if let Some(actor) = identity
            .actor_user_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            req.header("X-Actor-User-Id", actor)
        } else {
            req
        }
    }

    /// Validate a citation again before showing it in a historical trace.
    pub async fn passage(
        &self,
        identity: &DocsCallerIdentity,
        id: &str,
        revision: &str,
    ) -> Result<Value, (u16, String)> {
        use sha2::{Digest, Sha256};
        let req = self
            .http
            .post(format!("{}/api/passage", self.config.base_url));
        let res = self
            .scoped(req, identity)
            .json(&json!({"id":id,"passage_revision":revision}))
            .send()
            .await
            .map_err(|_| (503, "Document service unavailable".to_string()))?;
        let missing = || (410, "Cited document version unavailable".to_string());
        if matches!(res.status().as_u16(), 404 | 409 | 410) {
            return Err(missing());
        }
        if !res.status().is_success() {
            return Err((502, "Unable to verify document version".into()));
        }
        let val = res
            .json::<Value>()
            .await
            .map_err(|_| (502, "Invalid passage response".into()))?;
        let text = val["text"].as_str().ok_or_else(missing)?;
        if val["id"] != id
            || val["passage_revision"] != revision
            || format!("{:x}", Sha256::digest(text.as_bytes())) != revision
        {
            return Err(missing());
        }
        Ok(json!({"id":id,"text":text,"source":val["source"],"passage_revision":revision}))
    }

    pub async fn fact_request(
        &self,
        identity: &DocsCallerIdentity,
        action: &str,
        body: &Value,
    ) -> Result<Value, (u16, String)> {
        let method = match action {
            "schema" => reqwest::Method::GET,
            "publish" | "retract" => reqwest::Method::POST,
            _ => return Err((422, "Unknown graph operation".into())),
        };
        let url = format!("{}/graph/facts/{action}", self.config.base_url);
        let mut req = self.scoped(self.http.request(method, url), identity);
        if action != "schema" {
            req = req.json(body);
        }
        let res = req
            .send()
            .await
            .map_err(|_| (503, "Fact service unavailable".to_string()))?;
        let status = res.status().as_u16();
        let json = res
            .json::<Value>()
            .await
            .map_err(|_| (502, "Invalid fact service response".to_owned()))?;
        if !(200..300).contains(&status) {
            let detail = if matches!(status, 409 | 422) {
                json["detail"]
                    .as_str()
                    .unwrap_or("Review ontology and fact")
            } else {
                "Fact service unavailable or access denied"
            };
            return Err((status, detail.to_owned()));
        }
        Ok(json)
    }

    pub fn new(config: ByragDocsConfig) -> Option<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(1500).min(config.timeout))
            .timeout(config.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .ok()?;
        Some(Self { config, http })
    }

    pub fn config(&self) -> &ByragDocsConfig {
        &self.config
    }

    /// Fetch document evidence from BY_RAG `/api/retrieve` using external tenant projection headers.
    /// Always returns a self-contained JSON object and never errors out to the caller.
    pub async fn fetch_documents(&self, identity: &DocsCallerIdentity, question: &str) -> Value {
        let q = question.trim();
        if q.is_empty() || identity.tenant_id.trim().is_empty() {
            return docs_unavailable("empty_query_or_tenant");
        }
        let top_k = self.config.top_k;
        let mut body = json!({"question": q, "top_k": top_k,"use_bm25":true});
        if let Some(enabled) = self.config.use_graph {
            body["use_graph"] = json!(enabled);
        }
        if let Some(enabled) = self.config.use_rerank {
            body["use_rerank"] = json!(enabled);
        }
        if self.config.use_graph.is_some() || self.config.use_rerank.is_some() {
            body["auto_route"] = json!(false);
        }
        let url = format!("{}/api/retrieve", self.config.base_url);
        let req = self.scoped(self.http.post(&url), identity).json(&body);

        let fut = async { req.send().await };
        let send_result = match tokio::time::timeout(self.config.timeout, fut).await {
            Ok(res) => res,
            Err(_) => {
                tracing::warn!(
                    timeout_ms = self.config.timeout.as_millis() as u64,
                    "byrag docs fanout timed out"
                );
                return docs_unavailable("timeout");
            }
        };
        let resp = match send_result {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!(
                    is_timeout = e.is_timeout(),
                    "byrag docs fanout connection failed"
                );
                return docs_unavailable(if e.is_timeout() {
                    "timeout"
                } else {
                    "unreachable"
                });
            }
        };
        let status = resp.status().as_u16();
        if status == 404
            || status == 400
            || status == 409
            || status == 422
            || (400..500).contains(&status)
        {
            // e.g. 400 "Missing required files: corpus metadata" when tenant has not built docs yet.
            tracing::info!(status, "byrag docs fanout returned non-success status");
            return docs_unavailable(&format!("http_{status}"));
        }
        if !(200..300).contains(&status) {
            tracing::warn!(status, "byrag docs fanout server error");
            return docs_unavailable(&format!("http_{status}"));
        }
        let val: Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => return docs_unavailable("invalid_json"),
        };
        let Some(sources) = val.get("source_documents").and_then(Value::as_array) else {
            return docs_unavailable("invalid_evidence");
        };
        let errors = val["channel_errors"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let issues = !errors.is_empty()
            || val["degraded"] == true
            || matches!(
                val["evidence_status"].as_str(),
                Some("partial" | "unavailable")
            );
        let state = match (sources.is_empty(), issues) {
            (true, true) => "unavailable",
            (true, false) => "empty",
            (false, true) => "partial",
            (false, false) => "complete",
        };
        let mut items = Vec::with_capacity(sources.len());
        for doc in sources {
            let text = doc
                .get("text")
                .or_else(|| doc.get("content"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if text.trim().is_empty() {
                return docs_unavailable("invalid_passage");
            }
            let score = doc
                .get("rerank_score")
                .and_then(Value::as_f64)
                .or_else(|| doc.get("score").and_then(Value::as_f64))
                .or_else(|| doc.get("rrf_score").and_then(Value::as_f64))
                .unwrap_or(0.0);
            items.push(json!({
                "text": text,
                "content": text,
                "document_id":doc["document_id"], "chunk_index":doc["chunk_index"],
                "passage_revision":doc["passage_revision"],
                "matched_via":doc["matched_via"],
                "source": doc.get("source").cloned().unwrap_or(Value::Null),
                "score": score,
                "id": doc.get("id").cloned().unwrap_or(Value::Null),
            }));
        }
        json!({
            "enabled": true,
            "ok": state!="unavailable",
            "source": "byrag-rag",
            "degraded": issues,
            "evidence_status":state,
            "channels_used":val["channels_used"],
            "channel_errors":errors,
            "count": items.len(),
            "items": items,
            "source_documents": sources,
            "graph_context": val.get("graph_context").cloned().unwrap_or(Value::Null),
            "reason": issues.then_some("channel_failure"),
            "warnings": errors,
        })
    }
}

pub fn docs_unavailable(reason: &str) -> Value {
    json!({
        "enabled": true,
        "ok": false,
        "evidence_status":"unavailable",
        "source": "byrag-rag",
        "degraded": true,
        "count": 0,
        "items": [],
        "source_documents": [],
        "reason": reason,
        "warnings": [format!("byrag_docs_unavailable:{reason}")],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_is_opt_in_and_never_prints_key_in_debug() {
        assert!(ByragDocsConfig::from_lookup(|_| None).is_none());
        let partial = ByragDocsConfig::from_lookup(|k| match k {
            ENV_DOCS_URL => Some("http://docs.local:8000/".into()),
            _ => None,
        });
        assert!(partial.is_none());
        let cfg = ByragDocsConfig::from_lookup(|k| match k {
            ENV_DOCS_FANOUT_ENABLED => Some("1".into()),
            ENV_DOCS_URL => Some("http://docs.local:8000/".into()),
            ENV_PROJECTION_KEY => Some("super-secret-projection-key".into()),
            ENV_DOCS_TIMEOUT_MS => Some("999999".into()),
            ENV_DOCS_GRAPH => Some(String::new()),
            ENV_DOCS_RERANK => Some("false".into()),
            _ => None,
        })
        .expect("enabled config");
        assert_eq!(cfg.base_url, "http://docs.local:8000");
        assert_eq!(cfg.timeout.as_millis(), u128::from(MAX_DOCS_TIMEOUT_MS));
        assert_eq!(cfg.top_k, DEFAULT_DOCS_TOP_K);
        assert_eq!(cfg.use_graph, None);
        assert_eq!(cfg.use_rerank, Some(false));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-projection-key"), "{dbg}");
    }
}

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use reqwest::Client;
use serde_json::{json, Value};

#[derive(Debug, Clone)]
pub struct GraphEdge {
    pub subject: String,
    pub relation: String,
    pub obj: String,
    pub tenant_id: String,
    pub workspace_id: String,
    pub scope: String,
    pub entry_id: String,
    pub source_path: String,
}

pub struct Neo4jClient {
    client: Client,
    pub tx_url: String,
    auth_header: Option<String>,
}

impl Neo4jClient {
    /// Build a client from environment variables.
    ///
    /// Priority:
    /// 1. `NEO4J_HTTP_TX_URL` (exact transactional commit endpoint URL, used verbatim)
    /// 2. `NEO4J_HTTP_BASE_URL`, then `A102_NEO4J_URL`, then `http://127.0.0.1:7474`,
    ///    using standard `{base}/db/neo4j/tx/commit` (no `/neo4j` proxy prefix) unless
    ///    `base` already ends with `/tx/commit` or `NEO4J_USE_PROXY_SUBPATH=1` is set.
    pub fn from_env(client: Client) -> Self {
        let explicit_tx = non_empty_env("NEO4J_HTTP_TX_URL");
        let base = non_empty_env("NEO4J_HTTP_BASE_URL")
            .or_else(|| non_empty_env("A102_NEO4J_URL"))
            .unwrap_or_else(|| "http://127.0.0.1:7474".into());
        let tx_url = match explicit_tx {
            Some(url) => url,
            None => standard_tx_url_from_base(&base, proxy_subpath_enabled()),
        };
        let auth_header = match (non_empty_env("NEO4J_USER"), non_empty_env("NEO4J_PASSWORD")) {
            (Some(u), Some(p)) => Some(format!("Basic {}", B64.encode(format!("{u}:{p}")))),
            _ => None,
        };
        Self {
            client,
            tx_url,
            auth_header,
        }
    }

    /// Construct a client for the legacy A102 `/neo4j` gateway prefix:
    /// `{base}/neo4j/db/neo4j/tx/commit` (unless `base` already includes a full tx
    /// path). Use [`Neo4jClient::with_http_base_url`] or [`Neo4jClient::from_env`]
    /// for direct standard Neo4j HTTP endpoints.
    pub fn with_url(
        client: Client,
        base: &str,
        user: Option<&str>,
        password: Option<&str>,
    ) -> Self {
        let b = base.trim_end_matches('/');
        let tx_url =
            if b.ends_with("/neo4j/db/neo4j/tx/commit") || b.ends_with("/db/neo4j/tx/commit") {
                b.to_string()
            } else if b.ends_with("/db/neo4j") {
                format!("{b}/tx/commit")
            } else {
                format!("{b}/neo4j/db/neo4j/tx/commit")
            };
        Self {
            client,
            tx_url,
            auth_header: build_basic_auth(user, password),
        }
    }

    /// Construct a client using standard Neo4j HTTP transactional paths
    /// (`{base_url}/db/neo4j/tx/commit`) without any `/neo4j` proxy prefix.
    /// Passing a full URL ending in `/tx/commit` uses it verbatim.
    pub fn with_http_base_url(
        client: Client,
        base_url: &str,
        user: Option<&str>,
        password: Option<&str>,
    ) -> Self {
        let b = base_url.trim_end_matches('/');
        let tx_url = if b.ends_with("/tx/commit") {
            b.to_string()
        } else if b.ends_with("/db/neo4j") {
            format!("{b}/tx/commit")
        } else {
            format!("{b}/db/neo4j/tx/commit")
        };
        Self {
            client,
            tx_url,
            auth_header: build_basic_auth(user, password),
        }
    }

    pub async fn run(&self, statements: &[Value]) -> anyhow::Result<Value> {
        let mut req = self
            .client
            .post(&self.tx_url)
            .json(&json!({"statements": statements}));
        if let Some(a) = &self.auth_header {
            req = req.header(reqwest::header::AUTHORIZATION, a);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("neo4j HTTP {}", resp.status());
        }
        let val: Value = resp.json().await?;
        if val
            .get("errors")
            .and_then(|e| e.as_array())
            .map(|a| !a.is_empty())
            .unwrap_or(false)
        {
            anyhow::bail!("neo4j cypher error: {}", val["errors"]);
        }
        Ok(val)
    }

    pub async fn upsert_edge(&self, edge: &GraphEdge) -> anyhow::Result<()> {
        let stmt = json!({
            "statement": "MERGE (s:AMFEntity {name: $subject, tenant_id: $tenant_id, workspace_id: $workspace_id}) MERGE (o:AMFEntity {name: $obj, tenant_id: $tenant_id, workspace_id: $workspace_id}) MERGE (s)-[r:AMF_RELATION {relation: $relation}]->(o) SET r.scope = $scope, r.entry_id = $entry_id, r.source_path = $source_path",
            "parameters": {
                "subject": edge.subject, "relation": edge.relation, "obj": edge.obj,
                "tenant_id": edge.tenant_id, "workspace_id": edge.workspace_id, "scope": edge.scope,
                "entry_id": edge.entry_id, "source_path": edge.source_path,
            }
        });
        self.run(&[stmt]).await.map(|_| ())
    }

    pub async fn delete_by_path(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        path: &str,
    ) -> anyhow::Result<()> {
        let stmt = json!({
            "statement": "MATCH (s:AMFEntity {tenant_id: $tenant_id, workspace_id: $workspace_id})-[r:AMF_RELATION {source_path: $path}]->(o:AMFEntity) DELETE r",
            "parameters": {"tenant_id": tenant_id, "workspace_id": workspace_id, "path": path}
        });
        self.run(&[stmt]).await.map(|_| ())
    }
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn proxy_subpath_enabled() -> bool {
    std::env::var("NEO4J_USE_PROXY_SUBPATH")
        .ok()
        .map(|v| {
            let v = v.trim();
            v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes")
        })
        .unwrap_or(false)
}

fn standard_tx_url_from_base(base: &str, proxy_subpath: bool) -> String {
    let b = base.trim().trim_end_matches('/');
    if b.ends_with("/tx/commit") {
        return b.to_string();
    }
    if b.ends_with("/db/neo4j") {
        return format!("{b}/tx/commit");
    }
    if proxy_subpath {
        if b.ends_with("/neo4j") {
            format!("{b}/db/neo4j/tx/commit")
        } else {
            format!("{b}/neo4j/db/neo4j/tx/commit")
        }
    } else {
        // Standard direct Neo4j path; if `base` already ends with `/neo4j` (e.g. an
        // explicit proxy prefix in `NEO4J_HTTP_BASE_URL`), append `/db/neo4j/tx/commit`.
        format!("{b}/db/neo4j/tx/commit")
    }
}

fn build_basic_auth(user: Option<&str>, password: Option<&str>) -> Option<String> {
    match (user, password) {
        (Some(u), Some(p)) if !u.is_empty() && !p.is_empty() => {
            Some(format!("Basic {}", B64.encode(format!("{u}:{p}"))))
        }
        _ => None,
    }
}

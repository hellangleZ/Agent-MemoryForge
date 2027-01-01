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
    pub fn from_env(client: Client) -> Self {
        let base = std::env::var("NEO4J_HTTP_BASE_URL")
            .or_else(|_| std::env::var("A102_NEO4J_URL"))
            .unwrap_or_else(|_| "http://127.0.0.1:7474".into());
        let tx_url = format!("{}/neo4j/db/neo4j/tx/commit", base.trim_end_matches('/'));
        let auth_header = match (std::env::var("NEO4J_USER"), std::env::var("NEO4J_PASSWORD")) {
            (Ok(u), Ok(p)) if !u.is_empty() => {
                Some(format!("Basic {}", B64.encode(format!("{u}:{p}"))))
            }
            _ => None,
        };
        Self {
            client,
            tx_url,
            auth_header,
        }
    }

    pub fn with_url(
        client: Client,
        base: &str,
        user: Option<&str>,
        password: Option<&str>,
    ) -> Self {
        Self {
            client,
            tx_url: format!("{}/neo4j/db/neo4j/tx/commit", base.trim_end_matches('/')),
            auth_header: match (user, password) {
                (Some(u), Some(p)) => Some(format!("Basic {}", B64.encode(format!("{u}:{p}")))),
                _ => None,
            },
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

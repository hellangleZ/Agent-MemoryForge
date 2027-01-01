use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "kebab-case")]
pub enum McpServerConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: std::collections::HashMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: std::collections::HashMap<String, String>,
        #[serde(default)]
        timeout_s: Option<f64>,
    },
}

#[async_trait]
pub trait McpClient: Send + Sync {
    fn namespace(&self) -> &str;
    async fn initialize(&self) -> anyhow::Result<Value>;
    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>>;
    async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value>;
}

pub struct StdioMcpClient {
    pub namespace: String,
    pub config: McpServerConfig,
}

impl StdioMcpClient {
    pub fn new(
        namespace: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            config: McpServerConfig::Stdio {
                command: command.into(),
                args,
                env: Default::default(),
                cwd: None,
            },
        }
    }
}

#[async_trait]
impl McpClient for StdioMcpClient {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    async fn initialize(&self) -> anyhow::Result<Value> {
        anyhow::bail!("stdio MCP client initialize: pending worker B2")
    }
    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>> {
        Ok(Vec::new())
    }
    async fn call_tool(&self, name: &str, _arguments: Value) -> anyhow::Result<Value> {
        anyhow::bail!("stdio MCP tool {name} call: pending worker B2")
    }
}

pub struct StreamableHttpMcpClient {
    pub namespace: String,
    pub config: McpServerConfig,
    pub http: reqwest::Client,
}

impl StreamableHttpMcpClient {
    pub fn new(namespace: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            namespace: namespace.into(),
            config: McpServerConfig::StreamableHttp {
                url: url.into(),
                headers: Default::default(),
                timeout_s: Some(30.0),
            },
            http: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl McpClient for StreamableHttpMcpClient {
    fn namespace(&self) -> &str {
        &self.namespace
    }
    async fn initialize(&self) -> anyhow::Result<Value> {
        anyhow::bail!("streamable-http MCP client initialize: pending worker B2")
    }
    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>> {
        Ok(Vec::new())
    }
    async fn call_tool(&self, name: &str, _arguments: Value) -> anyhow::Result<Value> {
        anyhow::bail!("streamable-http MCP tool {name} call: pending worker B2")
    }
}

//! MCP clients (stdio and streamable HTTP) and workspace MCP server resolution.
//!
//! Mirrors `agent_memory_framework/mcp_http_client.py`, `mcp_stdio_client.py`,
//! `mcp_base.py`, and `portal_helpers.py::_build_mcp_clients_from_workspace_config`.

use once_cell::sync::Lazy;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpToolSpec {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "transport", rename_all = "kebab-case")]
pub enum McpServerConfig {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: HashMap<String, String>,
        #[serde(default)]
        cwd: Option<String>,
    },
    #[serde(alias = "http", alias = "streamable_http")]
    StreamableHttp {
        url: String,
        #[serde(default)]
        headers: HashMap<String, String>,
        #[serde(default)]
        timeout_s: Option<f64>,
    },
}

impl McpServerConfig {
    pub fn stdio(command: impl Into<String>, args: Vec<String>) -> Self {
        Self::Stdio {
            command: command.into(),
            args,
            env: HashMap::new(),
            cwd: None,
        }
    }

    pub fn streamable_http(url: impl Into<String>) -> Self {
        Self::StreamableHttp {
            url: url.into(),
            headers: HashMap::new(),
            timeout_s: Some(30.0),
        }
    }

    pub fn timeout_duration(&self) -> Duration {
        match self {
            Self::StreamableHttp { timeout_s, .. } => {
                Duration::from_secs_f64(timeout_s.unwrap_or(30.0).clamp(0.5, 300.0))
            }
            Self::Stdio { .. } => Duration::from_secs(30),
        }
    }
}

#[async_trait::async_trait]
pub trait McpClient: Send + Sync {
    fn namespace(&self) -> &str;
    async fn initialize(&self) -> anyhow::Result<Value>;
    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>>;
    async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value>;

    async fn list_resources(&self) -> anyhow::Result<Vec<Value>> {
        Ok(Vec::new())
    }

    async fn read_resource(&self, uri: &str) -> anyhow::Result<Value> {
        anyhow::bail!("MCP read_resource unsupported ({uri})")
    }
}

pub fn build_mcp_client(namespace: &str, config: &McpServerConfig) -> Arc<dyn McpClient> {
    match config {
        McpServerConfig::Stdio { .. } => Arc::new(StdioMcpClient::from_config(
            namespace.to_string(),
            config.clone(),
        )),
        McpServerConfig::StreamableHttp { .. } => Arc::new(StreamableHttpMcpClient::from_config(
            namespace.to_string(),
            config.clone(),
        )),
    }
}

fn tools_from_result(result: &Value) -> Vec<McpToolSpec> {
    let items: Vec<Value> = match result {
        Value::Array(arr) => arr.clone(),
        Value::Object(obj) => obj
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    items
        .into_iter()
        .filter_map(|v| {
            let obj = v.as_object()?;
            let name = obj.get("name")?.as_str()?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            let description = obj
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let input_schema = obj
                .get("inputSchema")
                .or_else(|| obj.get("input_schema"))
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            Some(McpToolSpec {
                name,
                description,
                input_schema,
            })
        })
        .collect()
}

pub fn normalize_mcp_input_schema(schema: &Map<String, Value>) -> Map<String, Value> {
    if schema.get("type").is_some() {
        schema.clone()
    } else if schema.is_empty() {
        serde_json::from_value(json!({"type": "object", "properties": {}})).unwrap_or_default()
    } else {
        let mut out = Map::new();
        out.insert("type".into(), Value::String("object".into()));
        out.insert("properties".into(), Value::Object(schema.clone()));
        out
    }
}

/// Python `discover_tools_from_mcp`: returns `(full_name, description, mcp_tool_name, parameters, category)`.
type McpToolDefinition = (String, String, String, Map<String, Value>, String);

pub fn mcp_tool_definitions(namespace: &str, tools: &[McpToolSpec]) -> Vec<McpToolDefinition> {
    tools
        .iter()
        .map(|t| {
            let full_name = if namespace.is_empty() {
                t.name.clone()
            } else {
                format!("{namespace}.{}", t.name)
            };
            let desc = if t.description.is_empty() {
                format!("MCP tool: {}", t.name)
            } else {
                t.description.clone()
            };
            (
                full_name,
                desc,
                t.name.clone(),
                normalize_mcp_input_schema(&t.input_schema),
                namespace.to_string(),
            )
        })
        .collect()
}

pub struct StdioMcpClient {
    pub namespace: String,
    pub config: McpServerConfig,
    session: Mutex<Option<StdioSession>>,
    next_id: std::sync::atomic::AtomicI64,
}

struct StdioSession {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Drop for StdioSession {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl StdioMcpClient {
    pub fn new(
        namespace: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self::from_config(namespace.into(), McpServerConfig::stdio(command, args))
    }

    pub fn from_config(namespace: String, config: McpServerConfig) -> Self {
        Self {
            namespace,
            config,
            session: Mutex::new(None),
            next_id: std::sync::atomic::AtomicI64::new(1),
        }
    }

    async fn ensure_session(&self, guard: &mut Option<StdioSession>) -> anyhow::Result<Value> {
        if let Some(sess) = guard.as_mut() {
            if matches!(sess.child.try_wait(), Ok(None)) {
                return Ok(json!({"ok": true}));
            }
            *guard = None;
        }
        let McpServerConfig::Stdio {
            command,
            args,
            env,
            cwd,
        } = &self.config
        else {
            anyhow::bail!("StdioMcpClient requires stdio config");
        };
        // Resolve to an absolute canonical binary path with parent trusted PATH before applying
        // any environment overrides so tenant env cannot hijack binary lookup.
        let resolved_bin = resolve_stdio_binary(command)?;
        let child_env = stdio_child_environment(env);
        let mut cmd = Command::new(resolved_bin);
        cmd.env_clear()
            .args(args)
            .envs(&child_env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(dir) = cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let cwd_path = validate_stdio_cwd_path(dir).map_err(|e| anyhow::anyhow!(e.detail))?;
            cmd.current_dir(cwd_path);
        }
        let mut child = cmd.spawn()?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing stdout"))?;
        *guard = Some(StdioSession {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        });
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let init_msg = json_rpc_request(
            id,
            "initialize",
            json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "agent-memory-framework", "version": "1.0.0"}
            }),
        );
        let res = write_and_read(guard.as_mut().unwrap(), id, &init_msg).await;
        match res {
            Ok(result) => {
                let note =
                    json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
                let mut line = serde_json::to_string(&note)?;
                line.push('\n');
                let s = guard.as_mut().unwrap();
                s.stdin.write_all(line.as_bytes()).await?;
                s.stdin.flush().await?;
                Ok(result)
            }
            Err(e) => {
                *guard = None;
                Err(e)
            }
        }
    }

    async fn request(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let timeout_dur = self.config.timeout_duration();
        let fut = async {
            let mut guard = self.session.lock().await;
            self.ensure_session(&mut guard).await?;
            let id = self
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let msg = json_rpc_request(id, method, params);
            match write_and_read(guard.as_mut().unwrap(), id, &msg).await {
                Ok(v) => Ok(v),
                Err(first_err) => {
                    *guard = None;
                    if self.ensure_session(&mut guard).await.is_err() {
                        return Err(first_err);
                    }
                    write_and_read(guard.as_mut().unwrap(), id, &msg).await
                }
            }
        };
        tokio::time::timeout(timeout_dur, fut)
            .await
            .map_err(|_| anyhow::anyhow!("MCP stdio {method} timed out"))?
    }
}

fn json_rpc_request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

async fn write_and_read(sess: &mut StdioSession, id: i64, msg: &Value) -> anyhow::Result<Value> {
    let mut line = serde_json::to_string(msg)?;
    line.push('\n');
    sess.stdin.write_all(line.as_bytes()).await?;
    sess.stdin.flush().await?;
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = sess.stdout.read_line(&mut buf).await?;
        if n == 0 {
            anyhow::bail!("MCP stdio server closed stdout");
        }
        let trimmed = buf.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if let Some(rid) = val.get("id") {
            if rid.as_i64() == Some(id) || rid.as_str() == Some(&id.to_string()) {
                if let Some(err) = val.get("error").filter(|e| !e.is_null()) {
                    anyhow::bail!("MCP error: {err}");
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
        }
    }
}

#[async_trait::async_trait]
impl McpClient for StdioMcpClient {
    fn namespace(&self) -> &str {
        &self.namespace
    }

    async fn initialize(&self) -> anyhow::Result<Value> {
        let timeout_dur = self.config.timeout_duration();
        tokio::time::timeout(timeout_dur, async {
            let mut guard = self.session.lock().await;
            *guard = None;
            self.ensure_session(&mut guard).await
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP stdio initialize timed out"))?
    }

    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>> {
        let res = self.request("tools/list", json!({})).await?;
        Ok(tools_from_result(&res))
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        self.request("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    async fn list_resources(&self) -> anyhow::Result<Vec<Value>> {
        let res = self.request("resources/list", json!({})).await?;
        Ok(res
            .get("resources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn read_resource(&self, uri: &str) -> anyhow::Result<Value> {
        self.request("resources/read", json!({"uri": uri})).await
    }
}

pub struct StreamableHttpMcpClient {
    pub namespace: String,
    pub config: McpServerConfig,
    pub http: reqwest::Client,
    session_id: Mutex<Option<String>>,
    negotiated_protocol: Mutex<Option<String>>,
    init_lock: Mutex<()>,
    next_id: std::sync::atomic::AtomicI64,
}

impl StreamableHttpMcpClient {
    pub fn new(namespace: impl Into<String>, url: impl Into<String>) -> Self {
        Self::with_http_client(
            namespace.into(),
            McpServerConfig::streamable_http(url),
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_else(|_| no_redirect_client()),
        )
    }

    pub fn from_config(namespace: String, config: McpServerConfig) -> Self {
        let dur = config.timeout_duration();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(dur)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| no_redirect_client());
        Self::with_http_client(namespace, config, http)
    }

    pub fn with_http_client(
        namespace: String,
        config: McpServerConfig,
        http: reqwest::Client,
    ) -> Self {
        Self {
            namespace,
            config,
            http,
            session_id: Mutex::new(None),
            negotiated_protocol: Mutex::new(None),
            init_lock: Mutex::new(()),
            next_id: std::sync::atomic::AtomicI64::new(1),
        }
    }

    fn url(&self) -> &str {
        match &self.config {
            McpServerConfig::StreamableHttp { url, .. } => url.as_str(),
            _ => "",
        }
    }

    fn headers(&self) -> HashMap<String, String> {
        match &self.config {
            McpServerConfig::StreamableHttp { headers, .. } => headers.clone(),
            _ => HashMap::new(),
        }
    }

    async fn send_raw(
        &self,
        body: &Value,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
        is_init: bool,
    ) -> anyhow::Result<reqwest::Response> {
        let mut req = self
            .http
            .post(self.url())
            .header("Content-Type", "application/json")
            .header("Accept", "application/json, text/event-stream");
        for (k, v) in self.headers() {
            req = req.header(k, v);
        }
        if !is_init {
            req = req.header(
                "MCP-Protocol-Version",
                protocol_version.unwrap_or("2025-03-26"),
            );
        }
        if let Some(sid) = session_id.filter(|s| !s.is_empty()) {
            req = req.header("Mcp-Session-Id", sid);
        }
        Ok(req.json(body).send().await?)
    }

    async fn post_rpc(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
        protocol_version: Option<&str>,
    ) -> anyhow::Result<Value> {
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let body = json_rpc_request(id, method, params);
        let resp = self
            .send_raw(&body, session_id, protocol_version, false)
            .await?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND
            || resp.status() == reqwest::StatusCode::NOT_ACCEPTABLE
        {
            anyhow::bail!(
                "MCP HTTP session expired or not found ({})",
                resp.status().as_u16()
            );
        }
        parse_http_rpc_response(resp, id).await
    }

    async fn ensure_initialized(
        &self,
        force: bool,
    ) -> anyhow::Result<(Option<String>, String, Value)> {
        if !force {
            let sid = self.session_id.lock().await.clone();
            let proto = self.negotiated_protocol.lock().await.clone();
            if let (Some(sid), Some(proto)) = (sid, proto) {
                return Ok((Some(sid), proto, Value::Null));
            }
        }
        let _guard = self.init_lock.lock().await;
        {
            let sid = self.session_id.lock().await.clone();
            let proto = self.negotiated_protocol.lock().await.clone();
            if !force {
                if let (Some(sid), Some(proto)) = (sid, proto) {
                    return Ok((Some(sid), proto, Value::Null));
                }
            }
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let body = json_rpc_request(
            id,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "agent-memory-framework", "version": "1.0.0"}
            }),
        );
        let resp = self.send_raw(&body, None, None, true).await?;
        let sid_header = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let result = parse_http_rpc_response(resp, id).await?;
        let proto = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("2025-03-26")
            .to_string();
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized", "params": {}});
        let _ = self
            .send_raw(&note, sid_header.as_deref(), Some(&proto), false)
            .await?;
        *self.session_id.lock().await = sid_header.clone();
        *self.negotiated_protocol.lock().await = Some(proto.clone());
        Ok((sid_header, proto, result))
    }

    async fn rpc_with_session(&self, method: &str, params: Value) -> anyhow::Result<Value> {
        let timeout_dur = self.config.timeout_duration();
        tokio::time::timeout(timeout_dur, async {
            let (mut sid, mut proto, _) = self.ensure_initialized(false).await?;
            match self
                .post_rpc(method, params.clone(), sid.as_deref(), Some(&proto))
                .await
            {
                Ok(v) => Ok(v),
                Err(_) => {
                    let (s2, p2, _) = self.ensure_initialized(true).await?;
                    sid = s2;
                    proto = p2;
                    self.post_rpc(method, params, sid.as_deref(), Some(&proto))
                        .await
                }
            }
        })
        .await
        .map_err(|_| anyhow::anyhow!("MCP HTTP {method} timed out"))?
    }
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap_or_default()
}

async fn parse_http_rpc_response(
    resp: reqwest::Response,
    expected_id: i64,
) -> anyhow::Result<Value> {
    let status = resp.status();
    let ctype = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    let text = resp.text().await?;
    if !status.is_success() {
        anyhow::bail!("MCP HTTP {}: {}", status.as_u16(), truncate(&text, 500));
    }
    if ctype.contains("text/event-stream")
        || text.starts_with("event:")
        || text.contains("\nevent:")
        || text.starts_with("data:")
    {
        let mut best: Option<Value> = None;
        for line in text.lines() {
            let Some(data) = line.trim().strip_prefix("data:") else {
                continue;
            };
            let payload = data.trim();
            if payload.is_empty() || payload == "[DONE]" {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(payload) {
                let matches = val
                    .get("id")
                    .map(|rid| {
                        rid.as_i64() == Some(expected_id)
                            || rid.as_str() == Some(&expected_id.to_string())
                    })
                    .unwrap_or(false);
                if matches || best.is_none() {
                    if matches {
                        return extract_rpc_result(&val);
                    }
                    best = Some(val);
                }
            }
        }
        if let Some(val) = best {
            return extract_rpc_result(&val);
        }
        anyhow::bail!("MCP SSE response contained no JSON-RPC result");
    }
    if text.trim().is_empty() {
        return Ok(Value::Null);
    }
    let val: Value = serde_json::from_str(text.trim())?;
    extract_rpc_result(&val)
}

fn extract_rpc_result(val: &Value) -> anyhow::Result<Value> {
    if let Some(err) = val.get("error").filter(|e| !e.is_null()) {
        anyhow::bail!("MCP error: {err}");
    }
    Ok(val.get("result").cloned().unwrap_or_else(|| val.clone()))
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[async_trait::async_trait]
impl McpClient for StreamableHttpMcpClient {
    fn namespace(&self) -> &str {
        &self.namespace
    }

    async fn initialize(&self) -> anyhow::Result<Value> {
        self.ensure_initialized(true).await.map(|(_, _, v)| v)
    }

    async fn list_tools(&self) -> anyhow::Result<Vec<McpToolSpec>> {
        let res = self.rpc_with_session("tools/list", json!({})).await?;
        Ok(tools_from_result(&res))
    }

    async fn call_tool(&self, name: &str, arguments: Value) -> anyhow::Result<Value> {
        self.rpc_with_session("tools/call", json!({"name": name, "arguments": arguments}))
            .await
    }

    async fn list_resources(&self) -> anyhow::Result<Vec<Value>> {
        let res = self.rpc_with_session("resources/list", json!({})).await?;
        Ok(res
            .get("resources")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default())
    }

    async fn read_resource(&self, uri: &str) -> anyhow::Result<Value> {
        self.rpc_with_session("resources/read", json!({"uri": uri}))
            .await
    }
}

// ---------------------------------------------------------------------------
// Workspace MCP configuration resolution (Python portal_helpers parity)
// ---------------------------------------------------------------------------

static ENV_REF_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
static SECRET_NAME_RE: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").unwrap());
static INLINE_SECRET_NAME_RE: Lazy<Regex> = Lazy::new(|| {
    Regex::new(r"(?i)(^|_)(API_KEY|ACCESS_TOKEN|TOKEN|SECRET|PASSWORD|PRIVATE_KEY|ACCESS_KEY)$")
        .unwrap()
});

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ResolvedWorkspaceMcp {
    pub clients: BTreeMap<String, McpServerConfig>,
    pub names: BTreeMap<String, String>,
    pub errors: Vec<String>,
}

#[derive(Debug)]
pub struct WorkspaceMcpConfigError {
    pub status: u16,
    pub detail: String,
}

impl std::fmt::Display for WorkspaceMcpConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.detail)
    }
}

impl std::error::Error for WorkspaceMcpConfigError {}

impl WorkspaceMcpConfigError {
    fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: 400,
            detail: msg.into(),
        }
    }
}

pub fn expand_refs(
    value: &str,
    source: &HashMap<String, String>,
    missing: &mut Vec<String>,
) -> String {
    ENV_REF_RE
        .replace_all(value, |caps: &regex::Captures<'_>| {
            let name = caps[1].trim();
            match source.get(name).filter(|v| !v.is_empty()) {
                Some(v) => v.clone(),
                None => {
                    missing.push(name.to_string());
                    String::new()
                }
            }
        })
        .to_string()
}

pub fn resolve_mcp_server_env(
    server: &Value,
    source: &HashMap<String, String>,
) -> (HashMap<String, String>, Vec<String>) {
    let mut resolved = HashMap::new();
    let mut missing = Vec::new();
    if let Some(env_obj) = server.get("env").and_then(Value::as_object) {
        for (k, v) in env_obj {
            let name = k.trim();
            if name.is_empty() || v.is_null() || unsafe_stdio_env_key(name) {
                continue;
            }
            let text = crate::util::py_str(Some(v));
            if ENV_REF_RE.is_match(&text) {
                resolved.insert(name.to_string(), expand_refs(&text, source, &mut missing));
            } else {
                resolved.insert(name.to_string(), text);
            }
        }
    }
    for name in string_list(server.get("env_from")) {
        if unsafe_stdio_env_key(&name) {
            continue;
        }
        if let Some(v) = source.get(&name).filter(|s| !s.is_empty()) {
            resolved.insert(name, v.clone());
        }
    }
    for name in string_list(server.get("required_env")) {
        if let Some(v) = source.get(&name).filter(|s| !s.is_empty()) {
            resolved.insert(name, v.clone());
        } else {
            missing.push(name);
        }
    }
    missing.sort();
    missing.dedup();
    (resolved, missing)
}

pub fn resolve_mcp_server_args(
    server: &Value,
    source: &HashMap<String, String>,
) -> (Vec<String>, Vec<String>) {
    let mut missing = Vec::new();
    let args = string_list(server.get("args"))
        .into_iter()
        .map(|a| expand_refs(&a, source, &mut missing))
        .collect();
    missing.sort();
    missing.dedup();
    (args, missing)
}

pub fn resolve_mcp_server_headers(
    server: &Value,
    source: &HashMap<String, String>,
) -> (HashMap<String, String>, Vec<String>) {
    let mut out = HashMap::new();
    let mut missing = Vec::new();
    if let Some(h) = server.get("headers").and_then(Value::as_object) {
        for (k, v) in h {
            let name = k.trim();
            if name.is_empty() || v.is_null() {
                continue;
            }
            let val = expand_refs(&crate::util::py_str(Some(v)), source, &mut missing);
            out.insert(name.to_string(), val);
        }
    }
    missing.sort();
    missing.dedup();
    (out, missing)
}

fn string_list(v: Option<&Value>) -> Vec<String> {
    match v {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .map(|x| crate::util::py_str(Some(x)).trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

fn workspace_secrets(cfg: &Value, tenant_id: &str, workspace_id: &str) -> HashMap<String, String> {
    let env_name = std::env::var("APP_ENV")
        .or_else(|_| std::env::var("ENVIRONMENT"))
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let is_prod = matches!(env_name.as_str(), "prod" | "production");
    let Ok(key) = amf_store::secrets_key_from_env_pub(is_prod) else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    if let Some(raw) = cfg
        .get("tenant_workspace_mcp_secrets")
        .and_then(|v| v.get(tenant_id))
        .and_then(|v| v.get(workspace_id))
        .and_then(Value::as_object)
    {
        for (k, v) in raw {
            let name = k.trim();
            if !SECRET_NAME_RE.is_match(name) {
                continue;
            }
            // Python only decrypts Fernet objects or legacy plaintext strings; here
            // amf-store decrypts {"alg": "fernet-sha256", ...} and passes strings through.
            let decrypted = amf_store::decrypt_secret_value(v, &key);
            if !decrypted.is_empty() {
                out.insert(name.to_string(), decrypted);
            }
        }
    }
    out
}

fn reject_secret_args(
    server: &Value,
    secrets: &HashMap<String, String>,
) -> Result<(), WorkspaceMcpConfigError> {
    let raw_args: Vec<String> = match server.get("args") {
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr.iter().map(|v| crate::util::py_str(Some(v))).collect(),
        _ => Vec::new(),
    };
    for arg in raw_args {
        for caps in ENV_REF_RE.captures_iter(&arg) {
            let name = caps[1].trim();
            if secrets.contains_key(name) || INLINE_SECRET_NAME_RE.is_match(name) {
                return Err(WorkspaceMcpConfigError::bad_request(
                    "Workspace MCP secrets must be passed through env or headers, not command args",
                ));
            }
        }
    }
    Ok(())
}

fn canonical_path_or(raw: &str) -> PathBuf {
    std::fs::canonicalize(raw).unwrap_or_else(|_| PathBuf::from(raw))
}

fn unsafe_stdio_env_key(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    upper == "PATH"
        || upper == "LD_PRELOAD"
        || upper == "LD_LIBRARY_PATH"
        || upper == "LD_AUDIT"
        || upper.starts_with("DYLD_")
}

fn stdio_child_environment(env: &HashMap<String, String>) -> HashMap<String, String> {
    // Match Python MCP SDK `get_default_environment()` safe defaults plus locale/tempdir keys.
    // Never inherit AUTH_JWT_SECRET, MEMORY_SERVICE_API_KEY, OPENAI_API_KEY, or PORTAL_SECRETS_KEY.
    let mut out = HashMap::new();
    for key in [
        "HOME", "LOGNAME", "PATH", "SHELL", "TERM", "USER", "LANG", "TMPDIR",
    ] {
        if let Some(value) = std::env::var_os(key) {
            out.insert(key.to_string(), value.to_string_lossy().into_owned());
        }
    }
    for (k, v) in env {
        let name = k.trim();
        if !unsafe_stdio_env_key(name) {
            out.insert(name.to_string(), v.clone());
        }
    }
    out
}

fn resolve_stdio_binary(command: &str) -> Result<PathBuf, anyhow::Error> {
    let cmd = command.trim();
    if cmd.is_empty() || cmd.contains('\0') {
        anyhow::bail!("Workspace stdio MCP command is required");
    }
    let found = if cmd.contains('/') || cmd.contains('\\') {
        let p = PathBuf::from(cmd);
        if p.is_file() {
            Some(p)
        } else {
            None
        }
    } else {
        which_in_path(cmd)
    }
    .ok_or_else(|| anyhow::anyhow!("Workspace stdio MCP command binary not found: {cmd}"))?;
    std::fs::canonicalize(&found)
        .map_err(|e| anyhow::anyhow!("Failed to canonicalize command {cmd}: {e}"))
}

fn validate_stdio_cwd(cwd: &str) -> Result<Option<PathBuf>, WorkspaceMcpConfigError> {
    Ok(Some(validate_stdio_cwd_path(cwd)?))
}

fn validate_stdio_cwd_path(cwd: &str) -> Result<PathBuf, WorkspaceMcpConfigError> {
    let trimmed = cwd.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(WorkspaceMcpConfigError::bad_request(
            "Invalid workspace stdio cwd",
        ));
    }
    let canonical = std::fs::canonicalize(trimmed)
        .map_err(|_| WorkspaceMcpConfigError::bad_request("Workspace stdio cwd does not exist"))?;
    if !canonical.is_dir() {
        return Err(WorkspaceMcpConfigError::bad_request(
            "Workspace stdio cwd must be a directory",
        ));
    }
    if let Ok(allowed_root) = std::env::var("AGENT_WORKSPACE_MCP_STDIO_CWD_ROOT") {
        let allowed = allowed_root.trim();
        if !allowed.is_empty() {
            let root = std::fs::canonicalize(allowed).map_err(|_| {
                WorkspaceMcpConfigError::bad_request("Configured stdio cwd root is invalid")
            })?;
            if !canonical.starts_with(&root) {
                return Err(WorkspaceMcpConfigError::bad_request(
                    "Workspace stdio cwd escapes configured root",
                ));
            }
        }
    }
    Ok(canonical)
}

fn which_in_path(cmd: &str) -> Option<PathBuf> {
    if cmd.contains('/') || cmd.contains('\\') {
        let p = PathBuf::from(cmd);
        return if p.is_file() { Some(p) } else { None };
    }
    let paths = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&paths) {
        let p = dir.join(cmd);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub fn validate_workspace_mcp_stdio_command(command: &str) -> Result<(), WorkspaceMcpConfigError> {
    if !crate::util::env_bool("AGENT_WORKSPACE_MCP_STDIO_ENABLED", false) {
        return Err(WorkspaceMcpConfigError::bad_request(
            "Workspace stdio MCP is disabled; use HTTP MCP or operator-registered MCP servers",
        ));
    }
    let raw_allow = std::env::var("AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS").unwrap_or_default();
    let allowlist: Vec<String> = raw_allow
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if allowlist.is_empty() {
        return Err(WorkspaceMcpConfigError::bad_request(
            "Workspace stdio MCP requires AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS",
        ));
    }
    let cmd = command.trim();
    if cmd.is_empty() {
        return Err(WorkspaceMcpConfigError::bad_request(
            "Workspace stdio MCP command is required",
        ));
    }
    let mut path_allow = std::collections::HashSet::new();
    let mut name_allow = std::collections::HashSet::new();
    for entry in &allowlist {
        if entry.contains('/') || entry.contains('\\') {
            path_allow.insert(canonical_path_or(entry));
        } else {
            name_allow.insert(entry.clone());
            if let Some(p) = which_in_path(entry) {
                path_allow.insert(canonical_path_or(&p.to_string_lossy()));
            }
        }
    }
    if cmd.contains('/') || cmd.contains('\\') {
        if path_allow.contains(&canonical_path_or(cmd)) {
            return Ok(());
        }
        return Err(WorkspaceMcpConfigError::bad_request(
            "Workspace stdio MCP command is not allowed",
        ));
    }
    if name_allow.contains(cmd) {
        return Ok(());
    }
    if let Some(p) = which_in_path(cmd) {
        if path_allow.contains(&canonical_path_or(&p.to_string_lossy())) {
            return Ok(());
        }
    }
    Err(WorkspaceMcpConfigError::bad_request(
        "Workspace stdio MCP command is not allowed",
    ))
}

fn host_matches_allowlist(host: &str, allowlist: &[String]) -> bool {
    let value = host.trim().to_ascii_lowercase();
    let value = value.trim_matches('.');
    if value.is_empty() {
        return false;
    }
    allowlist.iter().any(|a| {
        let entry = a.trim().to_ascii_lowercase();
        let entry = entry.trim_matches('.');
        if entry.is_empty() {
            return false;
        }
        if let Some(rest) = entry.strip_prefix("*.") {
            return value == rest || value.ends_with(&format!(".{rest}"));
        }
        value == entry
    })
}

fn is_private_mcp_host(host: &str) -> bool {
    let value = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if value.is_empty() || value == "localhost" || value == "localhost.localdomain" {
        return true;
    }
    if let Ok(ip) = value.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_private()
                    || v4.is_loopback()
                    || v4.is_link_local()
                    || v4.is_multicast()
                    || v4.is_unspecified()
                    || v4.is_broadcast()
                    || v4.is_documentation()
            }
            IpAddr::V6(v6) => {
                if let Some(mapped) = v6.to_ipv4_mapped() {
                    return is_private_mcp_host(&mapped.to_string());
                }
                v6.is_loopback()
                    || v6.is_multicast()
                    || v6.is_unspecified()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        };
    }
    false
}

pub fn validate_workspace_mcp_http_url(url: &str) -> Result<(), WorkspaceMcpConfigError> {
    let raw = url.trim();
    let parsed = reqwest::Url::parse(raw)
        .map_err(|_| WorkspaceMcpConfigError::bad_request("invalid MCP HTTP URL"))?;
    let scheme = parsed.scheme();
    if !matches!(scheme, "http" | "https") || parsed.host_str().is_none() {
        return Err(WorkspaceMcpConfigError::bad_request("invalid MCP HTTP URL"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(WorkspaceMcpConfigError::bad_request(
            "MCP HTTP URL must not include credentials",
        ));
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let allow_private = std::env::var("AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE")
        .map(|v| v == "1")
        .unwrap_or(false);
    if !allow_private && (scheme != "https" || is_private_mcp_host(&host)) {
        return Err(WorkspaceMcpConfigError::bad_request(
            "MCP HTTP URL must be public HTTPS unless explicitly allowed by the operator",
        ));
    }
    let allowlist: Vec<String> = std::env::var("AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS")
        .unwrap_or_else(|_| "mcp.context7.com,mcp.neon.tech,mcp.supabase.com,supabase.com".into())
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if !host_matches_allowlist(&host, &allowlist) {
        return Err(WorkspaceMcpConfigError::bad_request(
            "MCP HTTP host is not in AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS",
        ));
    }
    Ok(())
}

/// Python `_build_mcp_clients_from_workspace_config`.
/// Missing env references skip the affected server; invalid URL/stdio policy raises 400.
pub fn build_workspace_mcp_configs(
    cfg: &Value,
    tenant_id: &str,
    workspace_id: &str,
) -> Result<ResolvedWorkspaceMcp, WorkspaceMcpConfigError> {
    let raw = cfg
        .get("tenant_workspace_mcp")
        .and_then(|v| v.get(tenant_id))
        .and_then(|v| v.get(workspace_id))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let has_workspace_mcp_config = !raw.is_empty();
    let secret_env = workspace_secrets(cfg, tenant_id, workspace_id);
    let mut out = ResolvedWorkspaceMcp::default();

    fn push_stdio_client(
        out: &mut ResolvedWorkspaceMcp,
        secret_env: &HashMap<String, String>,
        server: &Value,
        default_ns: &str,
    ) -> Result<(), WorkspaceMcpConfigError> {
        let namespace = server
            .get("namespace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(default_ns)
            .to_string();
        let cmd = server
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if cmd.is_empty() {
            return Ok(());
        }
        reject_secret_args(server, secret_env)?;
        let (args, missing_args) = resolve_mcp_server_args(server, secret_env);
        let (env, missing_env) = resolve_mcp_server_env(server, secret_env);
        if !missing_args.is_empty() || !missing_env.is_empty() {
            return Ok(());
        }
        validate_workspace_mcp_stdio_command(&cmd)?;
        let cwd = server
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let cwd = match cwd {
            Some(dir) => {
                let checked = validate_stdio_cwd(dir)
                    .map_err(|e| WorkspaceMcpConfigError::bad_request(e.detail))?;
                checked.map(|p| p.to_string_lossy().into_owned())
            }
            None => None,
        };
        out.clients.insert(
            namespace.clone(),
            McpServerConfig::Stdio {
                command: cmd,
                args,
                env,
                cwd,
            },
        );
        out.names.insert(namespace, "stdio".into());
        Ok(())
    }

    fn push_http_client(
        out: &mut ResolvedWorkspaceMcp,
        secret_env: &HashMap<String, String>,
        server: &Value,
        default_ns: &str,
    ) -> Result<(), WorkspaceMcpConfigError> {
        let namespace = server
            .get("namespace")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .or_else(|| server.get("namespace").and_then(Value::as_str))
            .unwrap_or(default_ns)
            .trim()
            .to_string();
        let namespace = if namespace.is_empty() {
            "mcp".into()
        } else {
            namespace
        };
        let url = server
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if url.is_empty() {
            return Ok(());
        }
        validate_workspace_mcp_http_url(&url)?;
        let (headers, missing_headers) = resolve_mcp_server_headers(server, secret_env);
        if !missing_headers.is_empty() {
            return Ok(());
        }
        let timeout_s = server
            .get("timeout_s")
            .and_then(Value::as_f64)
            .unwrap_or(30.0);
        out.clients.insert(
            namespace.clone(),
            McpServerConfig::StreamableHttp {
                url,
                headers,
                timeout_s: Some(timeout_s),
            },
        );
        out.names.insert(namespace, "http".into());
        Ok(())
    }

    if let Some(raw_servers) = raw.get("mcp_servers_json").and_then(Value::as_str) {
        let raw_servers = raw_servers.trim();
        if !raw_servers.is_empty() {
            let parsed: Value = serde_json::from_str(raw_servers).map_err(|e| {
                WorkspaceMcpConfigError::bad_request(format!("invalid mcp_servers_json: {e}"))
            })?;
            if let Some(arr) = parsed.as_array() {
                for server in arr.iter().filter(|s| s.is_object()) {
                    let transport = server
                        .get("transport")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if transport == "stdio" {
                        push_stdio_client(&mut out, &secret_env, server, "mcp")?;
                    } else if matches!(
                        transport.as_str(),
                        "http" | "streamable-http" | "streamable_http"
                    ) {
                        push_http_client(&mut out, &secret_env, server, "mcp")?;
                    }
                }
            }
        }
    }

    if let Some(raw_stdio) = raw.get("mcp_stdio_json").and_then(Value::as_str) {
        let raw_stdio = raw_stdio.trim();
        if !raw_stdio.is_empty() && !out.clients.contains_key("mcp") {
            let obj: Value = serde_json::from_str(raw_stdio).map_err(|e| {
                WorkspaceMcpConfigError::bad_request(format!("invalid mcp_stdio_json: {e}"))
            })?;
            if obj.is_object() {
                push_stdio_client(&mut out, &secret_env, &obj, "mcp")?;
            }
        }
    }

    if let Some(http_url) = raw
        .get("mcp_http_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let namespace = raw
            .get("mcp_http_namespace")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mcp")
            .to_string();
        if !out.clients.contains_key(&namespace) {
            let mut obj = json!({"url": http_url, "namespace": namespace, "transport": "http"});
            if let Some(headers_json) = raw
                .get("mcp_http_headers_json")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if let Ok(h) = serde_json::from_str::<Value>(headers_json) {
                    obj["headers"] = h;
                }
            }
            push_http_client(&mut out, &secret_env, &obj, &namespace)?;
        }
    }

    if out.clients.is_empty()
        && !has_workspace_mcp_config
        && crate::util::env_bool("AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK", false)
    {
        let op_env: HashMap<String, String> = std::env::vars().collect();
        if let Ok(raw_op) = std::env::var("AGENT_MEMORY_MCP_SERVERS") {
            if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&raw_op) {
                for server in arr.iter().filter(|s| s.is_object()) {
                    let namespace = server
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("mcp")
                        .to_string();
                    let transport = server
                        .get("transport")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    if transport == "stdio" {
                        if let Some(cmd) = server
                            .get("command")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            let (args, ma) = resolve_mcp_server_args(server, &op_env);
                            let (env, me) = resolve_mcp_server_env(server, &op_env);
                            if ma.is_empty() && me.is_empty() {
                                out.clients.insert(
                                    namespace.clone(),
                                    McpServerConfig::Stdio {
                                        command: cmd.to_string(),
                                        args,
                                        env,
                                        cwd: None,
                                    },
                                );
                                out.names.insert(namespace, "stdio".into());
                            }
                        }
                    } else if matches!(
                        transport.as_str(),
                        "http" | "streamable-http" | "streamable_http"
                    ) {
                        if let Some(url) = server
                            .get("url")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                        {
                            let (headers, mh) = resolve_mcp_server_headers(server, &op_env);
                            if mh.is_empty() {
                                let timeout_s = server
                                    .get("timeout_s")
                                    .and_then(Value::as_f64)
                                    .unwrap_or(30.0);
                                out.clients.insert(
                                    namespace.clone(),
                                    McpServerConfig::StreamableHttp {
                                        url: url.to_string(),
                                        headers,
                                        timeout_s: Some(timeout_s),
                                    },
                                );
                                out.names.insert(namespace, "http".into());
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(out)
}

pub fn workspace_mcp_cache_key(tenant_id: &str, workspace_id: &str) -> String {
    let t_hash = &crate::util::sha256_hex(tenant_id.as_bytes())[..16];
    let w_hash = &crate::util::sha256_hex(workspace_id.as_bytes())[..16];
    let raw: String = tenant_id
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let prefix = raw.trim_matches(|c| c == '.' || c == '_');
    let prefix = if prefix.is_empty() { "unknown" } else { prefix };
    format!("{prefix}:{t_hash}:{w_hash}")
}

pub fn _unused_path_check(p: &Path) -> bool {
    p.exists()
}

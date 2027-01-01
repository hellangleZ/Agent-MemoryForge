//! Workspace MCP config parsing, SSRF/stdio guards, and tool discovery helpers.
//!
//! Mirrors `portal_helpers._build_mcp_clients_from_workspace_config`,
//! `_validate_workspace_mcp_http_url`, `_validate_workspace_mcp_stdio_command`,
//! and `plugins.discover_tools_from_mcp` / `discover_tools_grouped`.

use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    path::PathBuf,
    time::Duration,
};

use amf_store::{decrypt_secret_value, secrets_key_from_env_pub};

#[derive(Debug, Clone)]
pub struct PortalHttpError {
    pub status: u16,
    pub detail: String,
}

impl PortalHttpError {
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self {
            status: 400,
            detail: msg.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum McpTransportConfig {
    Http {
        url: String,
        headers: BTreeMap<String, String>,
        timeout_s: f64,
    },
    Stdio {
        command: String,
        args: Vec<String>,
        env: BTreeMap<String, String>,
        cwd: Option<String>,
    },
}

#[derive(Debug, Clone)]
pub struct McpClientSpec {
    pub namespace: String,
    pub transport: McpTransportConfig,
}

pub fn default_mcp_http_allowed_hosts() -> BTreeSet<String> {
    [
        "mcp.context7.com",
        "mcp.neon.tech",
        "mcp.supabase.com",
        "supabase.com",
    ]
    .into_iter()
    .map(str::to_string)
    .collect()
}

pub fn workspace_mcp_http_allowed_hosts() -> BTreeSet<String> {
    match std::env::var("AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS") {
        Ok(raw) => raw
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect(),
        Err(_) => default_mcp_http_allowed_hosts(),
    }
}

pub fn host_matches_allowlist(host: &str, allowlist: &BTreeSet<String>) -> bool {
    let value = host.trim().to_ascii_lowercase();
    let value = value.trim_matches('.');
    if value.is_empty() {
        return false;
    }
    for allowed in allowlist {
        let entry = allowed.trim().to_ascii_lowercase();
        let entry = entry.trim_matches('.');
        if entry.is_empty() {
            continue;
        }
        if value == entry {
            return true;
        }
        if let Some(suffix) = entry.strip_prefix("*.") {
            if value.ends_with(&format!(".{suffix}")) {
                return true;
            }
        }
        if let Some(rest) = allowed.trim().strip_prefix('.') {
            if value.ends_with(&format!(".{}", rest.trim_matches('.'))) {
                return true;
            }
        }
    }
    false
}

fn ipv4_is_private_like(ip: std::net::Ipv4Addr) -> bool {
    // Python ipaddress.IPv4Address: is_private or is_loopback or is_link_local or
    // is_multicast or is_unspecified or is_reserved (plus 192.0.0.0/24 and benchmarking ranges).
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_unspecified()
        || ip.is_broadcast()
        || (ip.octets()[0] == 192 && ip.octets()[1] == 0 && ip.octets()[2] == 0)
        || (ip.octets()[0] == 198 && (ip.octets()[1] == 18 || ip.octets()[1] == 19))
        || ip.octets()[0] >= 240
        || ip.octets()[0] == 0
}

pub fn is_private_mcp_host(host: &str) -> bool {
    let value = host
        .trim()
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    if value.is_empty() || value == "localhost" || value == "localhost.localdomain" {
        return true;
    }
    match value.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => ipv4_is_private_like(v4),
        Ok(IpAddr::V6(v6)) => {
            if v6.is_loopback()
                || v6.is_multicast()
                || v6.is_unspecified()
                || (v6.segments()[0] & 0xfe00) == 0xfc00 // unique local fc00::/7
                || (v6.segments()[0] & 0xffc0) == 0xfe80
            // link local fe80::/10
            {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return ipv4_is_private_like(v4);
            }
            false
        }
        Err(_) => false,
    }
}

pub fn validate_workspace_mcp_http_url(url: &str) -> Result<String, PortalHttpError> {
    let raw = url.trim();
    let parsed = reqwest::Url::parse(raw)
        .map_err(|_| PortalHttpError::bad_request("invalid MCP HTTP URL"))?;
    if !matches!(parsed.scheme(), "https" | "http") || parsed.host_str().is_none() {
        return Err(PortalHttpError::bad_request("invalid MCP HTTP URL"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(PortalHttpError::bad_request(
            "MCP HTTP URL must not include credentials",
        ));
    }
    let host = parsed.host_str().unwrap_or("").trim().to_ascii_lowercase();
    let allow_private = std::env::var("AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    if !allow_private && (parsed.scheme() != "https" || is_private_mcp_host(&host)) {
        return Err(PortalHttpError::bad_request(
            "MCP HTTP URL must be public HTTPS unless explicitly allowed by the operator",
        ));
    }
    if !host_matches_allowlist(&host, &workspace_mcp_http_allowed_hosts()) {
        return Err(PortalHttpError::bad_request(
            "MCP HTTP host is not in AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS",
        ));
    }
    Ok(raw.to_string())
}

fn which_in_path(cmd: &str) -> Option<PathBuf> {
    let path = std::env::var("PATH").unwrap_or_default();
    for dir in path.split(':').filter(|d| !d.is_empty()) {
        let candidate = PathBuf::from(dir).join(cmd);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn realpath_lossy(p: &std::path::Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            std::env::current_dir().unwrap_or_default().join(p)
        }
    })
}

pub fn validate_workspace_mcp_stdio_command(command: &str) -> Result<(), PortalHttpError> {
    let enabled = std::env::var("AGENT_WORKSPACE_MCP_STDIO_ENABLED")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false);
    if !enabled {
        return Err(PortalHttpError::bad_request(
            "Workspace stdio MCP is disabled; use HTTP MCP or operator-registered MCP servers",
        ));
    }
    let raw_allow = std::env::var("AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS").unwrap_or_default();
    let allowlist: BTreeSet<String> = raw_allow
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    if allowlist.is_empty() {
        return Err(PortalHttpError::bad_request(
            "Workspace stdio MCP requires AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS",
        ));
    }
    let cmd = command.trim();
    if cmd.is_empty() {
        return Err(PortalHttpError::bad_request(
            "Workspace stdio MCP command is required",
        ));
    }
    let mut path_allowlist: BTreeSet<PathBuf> = BTreeSet::new();
    let mut name_allowlist: BTreeSet<String> = BTreeSet::new();
    for entry in &allowlist {
        if entry.contains('/') || entry.contains('\\') {
            path_allowlist.insert(realpath_lossy(&PathBuf::from(entry)));
            continue;
        }
        name_allowlist.insert(entry.clone());
        if let Some(res) = which_in_path(entry) {
            path_allowlist.insert(realpath_lossy(&res));
        }
    }
    if cmd.contains('/') || cmd.contains('\\') {
        if path_allowlist.contains(&realpath_lossy(&PathBuf::from(cmd))) {
            return Ok(());
        }
        return Err(PortalHttpError::bad_request(
            "Workspace stdio MCP command is not allowed",
        ));
    }
    if name_allowlist.contains(cmd) {
        return Ok(());
    }
    if let Some(res) = which_in_path(cmd) {
        if path_allowlist.contains(&realpath_lossy(&res)) {
            return Ok(());
        }
    }
    Err(PortalHttpError::bad_request(
        "Workspace stdio MCP command is not allowed",
    ))
}

fn reject_workspace_secret_args(server: &Value) -> Result<(), PortalHttpError> {
    let mut args: Vec<String> = Vec::new();
    match server.get("args") {
        Some(Value::Array(arr)) => {
            for a in arr {
                args.push(
                    a.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| a.to_string()),
                );
            }
        }
        Some(Value::String(s)) => args.push(s.clone()),
        _ => {}
    }
    static ENV_REF_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap());
    static SUFFIX_RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i)(^|_)(API_KEY|ACCESS_TOKEN|TOKEN|SECRET|PASSWORD|PRIVATE_KEY|ACCESS_KEY)$",
        )
        .unwrap()
    });
    for text in args {
        for caps in ENV_REF_RE.captures_iter(&text) {
            let name = caps[1].trim().to_ascii_uppercase();
            let suffix_match = SUFFIX_RE.is_match(&name);
            if suffix_match || matches!(name.as_str(), "AUTHORIZATION" | "X_API_KEY" | "API_KEY") {
                return Err(PortalHttpError::bad_request(
                    "Workspace MCP secrets must be passed through env or headers, not command args",
                ));
            }
        }
    }
    Ok(())
}

fn expand_refs(
    value: &str,
    source: &BTreeMap<String, String>,
    missing: &mut Vec<String>,
) -> String {
    let re = regex::Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap();
    re.replace_all(value, |caps: &regex::Captures<'_>| {
        let name = caps[1].trim().to_string();
        let found = source.get(&name).map(|s| s.as_str()).unwrap_or("");
        if found.is_empty() {
            missing.push(name);
            String::new()
        } else {
            found.to_string()
        }
    })
    .to_string()
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| {
                v.as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn resolve_args(server: &Value, source: &BTreeMap<String, String>) -> (Vec<String>, Vec<String>) {
    let mut missing = Vec::new();
    let args = string_list(server.get("args"))
        .iter()
        .map(|a| expand_refs(a, source, &mut missing))
        .collect();
    missing.sort();
    missing.dedup();
    (args, missing)
}

fn resolve_env(
    server: &Value,
    source: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut missing = Vec::new();
    if let Some(obj) = server.get("env").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let name = k.trim();
            if name.is_empty() || v.is_null() {
                continue;
            }
            let text = v
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string());
            out.insert(name.to_string(), expand_refs(&text, source, &mut missing));
        }
    }
    for name in string_list(server.get("env_from")) {
        if let Some(val) = source.get(&name).filter(|s| !s.is_empty()) {
            out.insert(name, val.clone());
        }
    }
    for name in string_list(server.get("required_env")) {
        let name = name.trim().to_string();
        if let Some(val) = source.get(&name).filter(|s| !s.is_empty()) {
            out.insert(name, val.clone());
        } else {
            missing.push(name);
        }
    }
    missing.sort();
    missing.dedup();
    (out, missing)
}

fn resolve_headers(
    server: &Value,
    source: &BTreeMap<String, String>,
) -> (BTreeMap<String, String>, Vec<String>) {
    let mut out = BTreeMap::new();
    let mut missing = Vec::new();
    if let Some(obj) = server.get("headers").and_then(|v| v.as_object()) {
        for (k, v) in obj {
            let name = k.trim();
            if name.is_empty() || v.is_null() {
                continue;
            }
            let text = v
                .as_str()
                .map(str::to_string)
                .unwrap_or_else(|| v.to_string());
            out.insert(name.to_string(), expand_refs(&text, source, &mut missing));
        }
    }
    missing.sort();
    missing.dedup();
    (out, missing)
}

pub fn workspace_secret_map(
    cfg: &Value,
    tenant: &str,
    ws: &str,
    is_prod: bool,
) -> BTreeMap<String, String> {
    static NAME_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^[A-Za-z_][A-Za-z0-9_]{0,127}$").unwrap());
    let mut out = BTreeMap::new();
    let Ok(key) = secrets_key_from_env_pub(is_prod) else {
        return out;
    };
    if let Some(obj) = cfg
        .get("tenant_workspace_mcp_secrets")
        .and_then(|v| v.get(tenant))
        .and_then(|v| v.get(ws))
        .and_then(|v| v.as_object())
    {
        for (k, v) in obj {
            let name = k.trim();
            if !NAME_RE.is_match(name) {
                continue;
            }
            let val = decrypt_secret_value(v, &key);
            if !val.is_empty() {
                out.insert(name.to_string(), val);
            }
        }
    }
    out
}

fn operator_fallback_enabled() -> bool {
    std::env::var("AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK")
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

/// Python `_build_mcp_clients_from_workspace_config`.
pub fn build_workspace_mcp_specs(
    cfg: &Value,
    tenant_id: &str,
    workspace_id: &str,
    is_prod: bool,
) -> Result<BTreeMap<String, McpClientSpec>, PortalHttpError> {
    let raw = cfg
        .get("tenant_workspace_mcp")
        .and_then(|v| v.get(tenant_id))
        .and_then(|v| v.get(workspace_id))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let has_workspace_mcp_config = !raw.is_empty();
    let secret_env = workspace_secret_map(cfg, tenant_id, workspace_id, is_prod);
    let mut clients: BTreeMap<String, McpClientSpec> = BTreeMap::new();

    let servers_json = raw
        .get("mcp_servers_json")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !servers_json.is_empty() {
        let parsed: Value = serde_json::from_str(&servers_json)
            .map_err(|e| PortalHttpError::bad_request(format!("Invalid mcp_servers_json: {e}")))?;
        if let Some(servers) = parsed.as_array() {
            for server in servers {
                if !server.is_object() {
                    continue;
                }
                let transport = server
                    .get("transport")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let namespace = server
                    .get("namespace")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("mcp")
                    .to_string();
                if transport == "stdio" {
                    let cmd = server
                        .get("command")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if cmd.is_empty() {
                        continue;
                    }
                    reject_workspace_secret_args(server)?;
                    let (args, missing_args) = resolve_args(server, &secret_env);
                    let (env, missing_env) = resolve_env(server, &secret_env);
                    let mut missing = missing_args;
                    missing.extend(missing_env);
                    missing.sort();
                    missing.dedup();
                    if !missing.is_empty() {
                        continue;
                    }
                    validate_workspace_mcp_stdio_command(&cmd)?;
                    let cwd = server
                        .get("cwd")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    clients.insert(
                        namespace.clone(),
                        McpClientSpec {
                            namespace,
                            transport: McpTransportConfig::Stdio {
                                command: cmd,
                                args,
                                env,
                                cwd,
                            },
                        },
                    );
                } else if matches!(
                    transport.as_str(),
                    "http" | "streamable-http" | "streamable_http"
                ) {
                    let url = server
                        .get("url")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if url.is_empty() {
                        continue;
                    }
                    let url = validate_workspace_mcp_http_url(&url)?;
                    let (headers, missing_headers) = resolve_headers(server, &secret_env);
                    if !missing_headers.is_empty() {
                        continue;
                    }
                    let timeout_s = server
                        .get("timeout_s")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(30.0);
                    clients.insert(
                        namespace.clone(),
                        McpClientSpec {
                            namespace,
                            transport: McpTransportConfig::Http {
                                url,
                                headers,
                                timeout_s,
                            },
                        },
                    );
                }
            }
        }
    }

    let stdio_json = raw
        .get("mcp_stdio_json")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !stdio_json.is_empty() && !clients.contains_key("mcp") {
        let obj: Value = serde_json::from_str(&stdio_json)
            .map_err(|e| PortalHttpError::bad_request(format!("Invalid mcp_stdio_json: {e}")))?;
        if obj.is_object() {
            let cmd = obj
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !cmd.is_empty() {
                reject_workspace_secret_args(&obj)?;
                let (args, missing_args) = resolve_args(&obj, &secret_env);
                let (env, missing_env) = resolve_env(&obj, &secret_env);
                let mut missing = missing_args;
                missing.extend(missing_env);
                missing.sort();
                missing.dedup();
                if missing.is_empty() {
                    validate_workspace_mcp_stdio_command(&cmd)?;
                    let namespace = "mcp".to_string();
                    clients.insert(
                        namespace.clone(),
                        McpClientSpec {
                            namespace,
                            transport: McpTransportConfig::Stdio {
                                command: cmd,
                                args,
                                env,
                                cwd: None,
                            },
                        },
                    );
                }
            }
        }
    }

    let mut http_url = raw
        .get("mcp_http_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !http_url.is_empty() {
        http_url = validate_workspace_mcp_http_url(&http_url)?;
        let namespace = raw
            .get("mcp_http_namespace")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mcp")
            .to_string();
        if !clients.contains_key(&namespace) {
            let mut headers = BTreeMap::new();
            let headers_json = raw
                .get("mcp_http_headers_json")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if !headers_json.is_empty() {
                let obj: Value = serde_json::from_str(&headers_json).map_err(|e| {
                    PortalHttpError::bad_request(format!("Invalid mcp_http_headers_json: {e}"))
                })?;
                if obj.is_object() {
                    let (resolved, missing) =
                        resolve_headers(&json!({"headers": obj}), &secret_env);
                    if !missing.is_empty() {
                        // Python logs and skips this HTTP server when secret placeholders are unresolved.
                        http_url.clear();
                    } else {
                        headers = resolved;
                    }
                }
            }
            if !http_url.is_empty() {
                clients.insert(
                    namespace.clone(),
                    McpClientSpec {
                        namespace,
                        transport: McpTransportConfig::Http {
                            url: http_url,
                            headers,
                            timeout_s: 30.0,
                        },
                    },
                );
            }
        }
    }

    if clients.is_empty() && !has_workspace_mcp_config && operator_fallback_enabled() {
        let mut env_map = BTreeMap::new();
        for (k, v) in std::env::vars() {
            env_map.insert(k, v);
        }
        if let Ok(raw_env) = std::env::var("AGENT_MEMORY_MCP_SERVERS") {
            if let Ok(Value::Array(servers)) = serde_json::from_str::<Value>(&raw_env) {
                for server in servers {
                    if !server.is_object() {
                        continue;
                    }
                    let namespace = server
                        .get("namespace")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("mcp")
                        .to_string();
                    let transport = server
                        .get("transport")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    if transport == "stdio" {
                        let cmd = server
                            .get("command")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if cmd.is_empty() {
                            continue;
                        }
                        let (args, ma) = resolve_args(&server, &env_map);
                        let (env, me) = resolve_env(&server, &env_map);
                        if !ma.is_empty() || !me.is_empty() {
                            continue;
                        }
                        clients.insert(
                            namespace.clone(),
                            McpClientSpec {
                                namespace,
                                transport: McpTransportConfig::Stdio {
                                    command: cmd,
                                    args,
                                    env,
                                    cwd: None,
                                },
                            },
                        );
                    } else if matches!(
                        transport.as_str(),
                        "http" | "streamable-http" | "streamable_http"
                    ) {
                        let url = server
                            .get("url")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if url.is_empty() {
                            continue;
                        }
                        let (headers, mh) = resolve_headers(&server, &env_map);
                        if !mh.is_empty() {
                            continue;
                        }
                        clients.insert(
                            namespace.clone(),
                            McpClientSpec {
                                namespace,
                                transport: McpTransportConfig::Http {
                                    url,
                                    headers,
                                    timeout_s: 30.0,
                                },
                            },
                        );
                    }
                }
            }
        }
    }

    Ok(clients)
}

/// Collision-resistant workspace cache key matching Python `_workspace_mcp_cache_key`.
pub fn workspace_mcp_cache_key(tenant_id: &str, workspace_id: &str) -> String {
    use sha2::{Digest, Sha256};
    fn digest16(s: &str) -> String {
        let d = Sha256::digest(s.as_bytes());
        hex::encode(&d[..8])
    }
    let raw_t = tenant_id;
    let mut out = String::new();
    for ch in raw_t.chars() {
        if ch.is_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches(|c| c == '.' || c == '_');
    let prefix: String = trimmed.chars().take(96).collect();
    let prefix = if prefix.is_empty() {
        "unknown".to_string()
    } else {
        prefix
    };
    let safe_t = format!("{}--{}", prefix, digest16(tenant_id));
    let t_short: String = safe_t.chars().take(40).collect();
    format!(
        "{}:{}:{}",
        t_short,
        digest16(tenant_id),
        digest16(workspace_id)
    )
}

/// Convert a raw MCP `tools/list` item into Python `DiscoveredTool.to_metadata()` shape.
pub fn mcp_tool_metadata(namespace: &str, raw: &Value) -> Option<Value> {
    let name = raw
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if name.is_empty() {
        return None;
    }
    let description = raw
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let input_schema = raw
        .get("inputSchema")
        .or_else(|| raw.get("input_schema"))
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let category = raw
        .get("category")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(namespace)
        .to_string();
    let namespaced_name = if namespace.is_empty() {
        name.clone()
    } else {
        format!("{namespace}.{name}")
    };
    let desc = if description.is_empty() {
        format!("MCP tool: {name}")
    } else {
        description
    };
    Some(json!({
        "name": namespaced_name,
        "category": category,
        "schema": {"description": desc, "parameters": Value::Object(input_schema)},
        "spec": format!("mcp:{name}"),
    }))
}

async fn mcp_http_tools_list(
    client: &reqwest::Client,
    url: &str,
    headers: &BTreeMap<String, String>,
) -> Result<Vec<Value>, String> {
    let parse_payload = |bytes: &[u8]| -> Result<Value, String> {
        if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
            return Ok(v);
        }
        // Streamable HTTP SSE framing: extract JSON payloads after `data:`.
        let text = String::from_utf8_lossy(bytes);
        for line in text.lines() {
            let line = line.trim();
            if let Some(data) = line.strip_prefix("data:") {
                let data = data.trim();
                if let Ok(v) = serde_json::from_str::<Value>(data) {
                    return Ok(v);
                }
            }
        }
        Err("non-JSON MCP response".into())
    };

    let init_req = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "amf-portal", "version": "0.1.0"},
        }
    });
    let mut req = client.post(url).json(&init_req);
    req = req.header("accept", "application/json, text/event-stream");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let init_resp = req.send().await.map_err(|e| e.to_string())?;
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let init_bytes = init_resp.bytes().await.map_err(|e| e.to_string())?;
    if let Ok(val) = parse_payload(&init_bytes) {
        if val.get("error").is_some() {
            return Err(format!("MCP initialize error: {}", val["error"]));
        }
    }

    if let Some(ref sid) = session_id {
        let mut n = client
            .post(url)
            .header("accept", "application/json, text/event-stream")
            .header("mcp-session-id", sid.as_str())
            .header("content-type", "application/json")
            .body(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
        for (k, v) in headers {
            n = n.header(k.as_str(), v.as_str());
        }
        let _ = n.send().await;
    }

    let list_req = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
    let mut r = client
        .post(url)
        .json(&list_req)
        .header("accept", "application/json, text/event-stream");
    if let Some(ref sid) = session_id {
        r = r.header("mcp-session-id", sid.as_str());
    }
    for (k, v) in headers {
        r = r.header(k.as_str(), v.as_str());
    }
    let resp = r.send().await.map_err(|e| e.to_string())?;
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    let val = parse_payload(&bytes)?;
    let tools = val
        .get("result")
        .and_then(|res| res.get("tools").or(Some(res)))
        .or_else(|| val.get("tools"));
    match tools {
        Some(Value::Array(arr)) => Ok(arr.clone()),
        _ => Ok(Vec::new()),
    }
}

/// Discover external MCP tools from a configured client spec (`tools/list`).
pub async fn discover_client_tools(spec: &McpClientSpec) -> Result<Vec<Value>, String> {
    let raw = match &spec.transport {
        McpTransportConfig::Http {
            url,
            headers,
            timeout_s,
        } => {
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs_f64(timeout_s.clamp(0.1, 30.0)))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?;
            mcp_http_tools_list(&client, url, headers).await
        }
        McpTransportConfig::Stdio { .. } => {
            // Workspace stdio specs already passed `validate_workspace_mcp_stdio_command`
            // in `build_workspace_mcp_specs`. Run with sanitized env and bounded timeout.
            let McpTransportConfig::Stdio {
                command,
                args,
                env,
                cwd,
            } = &spec.transport
            else {
                unreachable!()
            };
            mcp_stdio_tools_list(command, args, env, cwd.as_deref(), Duration::from_secs(5)).await
        }
    }?;
    let mut out = Vec::new();
    let mut seen = BTreeSet::new();
    for t in raw {
        if let Some(m) = mcp_tool_metadata(&spec.namespace, &t) {
            let n = m["name"].as_str().unwrap_or("").to_string();
            if seen.insert(n) {
                out.push(m);
            }
        }
    }
    Ok(out)
}

/// Spawn a stdio MCP server with a minimal environment whitelist (never leaks parent secrets
/// implicitly; explicit `env` from server config is passed), perform MCP `initialize` +
/// `notifications/initialized` + `tools/list` over newline-delimited JSON-RPC, and kill the child.
async fn mcp_stdio_tools_list(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&str>,
    timeout_s: Duration,
) -> Result<Vec<Value>, String> {
    if command.trim().is_empty() || command.contains('\0') {
        return Err("stdio MCP command is empty or invalid".into());
    }
    let fut = mcp_stdio_session(command, args, env, cwd);
    match tokio::time::timeout(timeout_s, fut).await {
        Ok(res) => res,
        Err(_) => Err(format!(
            "stdio MCP discovery timed out after {}s",
            timeout_s.as_secs()
        )),
    }
}

async fn mcp_stdio_session(
    command: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&str>,
) -> Result<Vec<Value>, String> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::process::Command;

    let mut cmd = Command::new(command);
    cmd.args(args)
        .env_clear()
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for key in [
        "PATH", "HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "LANG", "LC_ALL", "LC_CTYPE",
    ] {
        if let Ok(val) = std::env::var(key) {
            if !val.is_empty() {
                cmd.env(key, val);
            }
        }
    }
    cmd.env(
        "TERM",
        std::env::var("TERM").unwrap_or_else(|_| "xterm".into()),
    );
    if !env.contains_key("PATH") && std::env::var("PATH").is_err() {
        cmd.env("PATH", "/usr/local/bin:/usr/bin:/bin");
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        cmd.current_dir(dir);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("stdio spawn failed: {e}"))?;
    let result = async {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "stdio stdin unavailable".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "stdio stdout unavailable".to_string())?;
        let mut reader = BufReader::new(stdout).lines();

        async fn read_response<T>(
            reader: &mut tokio::io::Lines<tokio::io::BufReader<tokio::process::ChildStdout>>,
            id: u64,
        ) -> Result<serde_json::Value, String>
        where
            T: Send,
        {
            let _ = std::marker::PhantomData::<T>;
            for _ in 0..500 {
                let line = reader
                    .next_line()
                    .await
                    .map_err(|e| format!("stdio read error: {e}"))?
                    .ok_or_else(|| "stdio MCP server closed stdout".to_string())?;
                if line.len() > 16 * 1024 * 1024 {
                    return Err("stdio MCP line exceeds size limit".into());
                }
                let trimmed = line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                    continue;
                };
                if val.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(err) = val.get("error") {
                    return Err(format!("MCP JSON-RPC error: {err}"));
                }
                return val
                    .get("result")
                    .cloned()
                    .ok_or_else(|| "MCP response missing result".to_string());
            }
            Err("too many non-matching MCP messages".into())
        }

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "amf-portal", "version": "0.1.0"},
            }
        });
        write_json_line(&mut stdin, &init).await?;
        let _init_res = read_response::<()>(&mut reader, 1).await?;

        let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        write_json_line(&mut stdin, &initialized).await?;

        let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}});
        write_json_line(&mut stdin, &list).await?;
        let list_res = read_response::<()>(&mut reader, 2).await?;
        match list_res.get("tools").and_then(|t| t.as_array()) {
            Some(arr) => Ok(arr.clone()),
            None => Ok(Vec::new()),
        }
    }
    .await;

    let _ = child.kill().await;
    result
}

async fn write_json_line(
    stdin: &mut tokio::process::ChildStdin,
    value: &serde_json::Value,
) -> Result<(), String> {
    use tokio::io::AsyncWriteExt;
    let mut bytes = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    bytes.push(b'\n');
    stdin
        .write_all(&bytes)
        .await
        .map_err(|e| format!("stdio write error: {e}"))?;
    stdin
        .flush()
        .await
        .map_err(|e| format!("stdio flush error: {e}"))
}

fn mcp_style_metadata(name: &str, category: &str, desc: &str, params: Value, spec: &str) -> Value {
    json!({
        "name": name,
        "category": category,
        "schema": {"description": desc, "parameters": params},
        "spec": spec,
    })
}

/// Built-in / custom memory tools exposed by the AMF Rust product surface
/// (core `DemoAgent._register_core_tools` memory tools + AMF memory MCP tools).
pub fn builtin_memory_tools() -> BTreeMap<String, Vec<Value>> {
    let mut m: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let obj_schema =
        |props: Value, req: Value| json!({"type": "object", "properties": props, "required": req});
    let core = vec![
        mcp_style_metadata(
            "retrieve_stm_summaries",
            "memory",
            "Retrieve recent STM summaries only when the user explicitly asks about previous conversation memory or history.",
            obj_schema(
                json!({"last_k": {"type": "integer", "default": 15}}),
                json!([]),
            ),
            "agent_memory_framework.demo_agent:DemoAgent._tool_retrieve_stm_summaries",
        ),
        mcp_style_metadata(
            "retrieve_ltm_preferences",
            "memory",
            "Read user long-term preferences only when the user explicitly asks about a preference, setting, remembered key, or personal memory. Do not call for greetings or general chat.",
            obj_schema(
                json!({"key": {"type": "string", "description": "Optional exact preference key."}, "limit": {"type": "integer", "default": 50}}),
                json!([]),
            ),
            "agent_memory_framework.demo_agent:DemoAgent._tool_retrieve_ltm_preferences",
        ),
        mcp_style_metadata(
            "search_semantic_memories",
            "memory",
            "Search durable semantic facts only when the user explicitly asks about remembered facts, decisions, requirements, or project knowledge. Do not call for greetings or general chat.",
            obj_schema(
                json!({"query": {"type": "string"}, "top_k": {"type": "integer", "default": 5}}),
                json!(["query"]),
            ),
            "agent_memory_framework.demo_agent:DemoAgent._tool_search_semantic_memories",
        ),
        mcp_style_metadata(
            "search_graph_memories",
            "memory",
            "Search knowledge graph relations only when the user explicitly asks about remembered entity relationships or graph facts. Do not call for greetings or general chat.",
            obj_schema(
                json!({"query": {"type": "string"}, "top_k": {"type": "integer", "default": 5}}),
                json!(["query"]),
            ),
            "agent_memory_framework.demo_agent:DemoAgent._tool_search_graph_memories",
        ),
        mcp_style_metadata(
            "manage_working_memory",
            "memory",
            "Manage conversation-scoped working memory only for an active confirmed step-mode task. Do not call for greetings, normal chat, or memory lookup.",
            obj_schema(
                json!({"action": {"type": "string"}, "content": {"type": "string"}}),
                json!(["action"]),
            ),
            "agent_memory_framework.demo_agent:DemoAgent._tool_manage_working_memory",
        ),
    ];
    m.insert("memory".into(), core);

    let memory_mcp = vec![
        mcp_style_metadata(
            "memory_context",
            "memory",
            "Build scoped memory context for a query",
            obj_schema(json!({"query": {"type": "string"}}), json!(["query"])),
            "mcp:memory_context",
        ),
        mcp_style_metadata(
            "memory_write",
            "memory",
            "Write a memory entry to a tier through the AMF gateway",
            obj_schema(
                json!({"tier": {"type": "string"}, "content": {"type": "string"}}),
                json!(["tier", "content"]),
            ),
            "mcp:memory_write",
        ),
        mcp_style_metadata(
            "memory_search",
            "memory",
            "Search memories across tiers and scopes",
            obj_schema(
                json!({"query": {"type": "string"}, "top_k": {"type": "integer"}}),
                json!(["query"]),
            ),
            "mcp:memory_search",
        ),
        mcp_style_metadata(
            "memory_read",
            "memory",
            "Read entries from a specific memory tier",
            obj_schema(json!({"tier": {"type": "string"}}), json!(["tier"])),
            "mcp:memory_read",
        ),
        mcp_style_metadata(
            "memory_get",
            "memory",
            "Read a file-backed memory by path and optional line range",
            obj_schema(json!({"path": {"type": "string"}}), json!(["path"])),
            "mcp:memory_get",
        ),
        mcp_style_metadata(
            "memory_stats",
            "memory",
            "Return memory store statistics for the scoped workspace",
            obj_schema(json!({}), json!([])),
            "mcp:memory_stats",
        ),
        mcp_style_metadata(
            "memory_status",
            "memory",
            "Return gateway and memory backend status (takes no arguments)",
            obj_schema(json!({}), json!([])),
            "mcp:memory_status",
        ),
    ];
    m.insert("mcp".into(), memory_mcp);
    m
}

fn operator_env_map() -> BTreeMap<String, String> {
    std::env::vars().collect()
}

fn mcp_servers_from_env_list() -> Result<Vec<Value>, String> {
    let raw = std::env::var("AGENT_MEMORY_MCP_SERVERS").unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Array(arr)) => Ok(arr.into_iter().filter(|v| v.is_object()).collect()),
        Ok(_) => Err("Invalid AGENT_MEMORY_MCP_SERVERS: expected JSON list".into()),
        Err(e) => Err(format!("Invalid AGENT_MEMORY_MCP_SERVERS: {e}")),
    }
}

fn server_transport(s: &Value) -> String {
    s.get("transport")
        .or_else(|| s.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn server_namespace(s: &Value) -> String {
    s.get("namespace")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("mcp")
        .to_string()
}

fn push_grouped_unique(
    out: &mut BTreeMap<String, Vec<Value>>,
    namespace: &str,
    raw_tools: Vec<Value>,
) {
    let entry = out.entry(namespace.to_string()).or_default();
    for t in raw_tools {
        if let Some(meta) = mcp_tool_metadata(namespace, &t) {
            let name = meta["name"].as_str().unwrap_or("").to_string();
            if !entry
                .iter()
                .any(|m| m["name"].as_str() == Some(name.as_str()))
            {
                entry.push(meta);
            }
        }
    }
}

/// Python `plugins.discover_tools_grouped()`.
pub async fn discover_operator_tools_grouped() -> Result<BTreeMap<String, Vec<Value>>, String> {
    let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    let mut servers = mcp_servers_from_env_list()?;
    if servers.is_empty() {
        // Python `mcp_servers_from_env() or mcp_servers_from_settings()` — settings bridge
        // (`MCP_STDIO_COMMAND`) is checked before the `AGENT_MEMORY_MCP_STDIO` fallback.
        let enabled = std::env::var("MCP_ENABLED")
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "y" | "on"
                )
            })
            .unwrap_or(true);
        let cmd = std::env::var("MCP_STDIO_COMMAND").unwrap_or_default();
        let cmd = cmd.trim();
        if enabled && !cmd.is_empty() {
            let args_text = std::env::var("MCP_STDIO_ARGS").unwrap_or_default();
            let args: Vec<String> = args_text.split_whitespace().map(str::to_string).collect();
            let ns = std::env::var("MCP_NAMESPACE")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "mcp".to_string());
            servers.push(json!({
                "transport": "stdio",
                "namespace": ns,
                "command": cmd,
                "args": args,
            }));
        }

        // Only fall back to `AGENT_MEMORY_MCP_STDIO` when `servers` is still empty
        // (i.e. `MCP_STDIO_COMMAND` unset or `MCP_ENABLED` false).
        if servers.is_empty() {
            let stdio_raw = std::env::var("AGENT_MEMORY_MCP_STDIO").unwrap_or_default();
            if !stdio_raw.trim().is_empty() {
                let obj: Value = serde_json::from_str(stdio_raw.trim())
                    .map_err(|e| format!("Invalid AGENT_MEMORY_MCP_STDIO: {e}"))?;
                if !obj.is_object() {
                    return Err("Invalid AGENT_MEMORY_MCP_STDIO: expected JSON object".into());
                }
                let cmd = obj
                    .get("command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if cmd.is_empty() {
                    return Err("Invalid AGENT_MEMORY_MCP_STDIO: missing 'command'".into());
                }
                let env_map = operator_env_map();
                let (args, ma) = resolve_args(&obj, &env_map);
                let (env, me) = resolve_env(&obj, &env_map);
                if !ma.is_empty() || !me.is_empty() {
                    let mut missing = ma;
                    missing.extend(me);
                    missing.sort();
                    missing.dedup();
                    return Err(format!(
                        "Invalid AGENT_MEMORY_MCP_STDIO: missing required environment variables: {}",
                        missing.join(", ")
                    ));
                }
                let cwd = obj
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty());
                let tools =
                    mcp_stdio_tools_list(&cmd, &args, &env, cwd, Duration::from_secs(5)).await?;
                push_grouped_unique(&mut out, "mcp", tools);
                return Ok(out);
            }
        }
    }

    let env_map = operator_env_map();
    for s in servers {
        let transport = server_transport(&s);
        let ns = server_namespace(&s);
        if transport == "stdio" {
            let cmd = s
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if cmd.is_empty() {
                continue;
            }
            let (args, ma) = resolve_args(&s, &env_map);
            let (env, me) = resolve_env(&s, &env_map);
            if !ma.is_empty() || !me.is_empty() {
                continue;
            }
            let cwd = s
                .get("cwd")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let tools =
                mcp_stdio_tools_list(&cmd, &args, &env, cwd, Duration::from_secs(5)).await?;
            push_grouped_unique(&mut out, &ns, tools);
        } else if matches!(
            transport.as_str(),
            "http" | "streamable-http" | "streamable_http"
        ) {
            let url = s
                .get("url")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string();
            if url.is_empty() {
                continue;
            }
            let (headers, mh) = resolve_headers(&s, &env_map);
            if !mh.is_empty() {
                continue;
            }
            let timeout_s = s.get("timeout_s").and_then(|v| v.as_f64()).unwrap_or(30.0);
            let client = reqwest::Client::builder()
                .timeout(Duration::from_secs_f64(timeout_s.clamp(0.1, 30.0)))
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| e.to_string())?;
            let tools = mcp_http_tools_list(&client, &url, &headers).await?;
            push_grouped_unique(&mut out, &ns, tools);
        }
    }
    Ok(out)
}

/// Discover operator-configured MCP tools (`AGENT_MEMORY_MCP_SERVERS` / `MCP_STDIO_*`).
pub async fn discover_operator_tools() -> BTreeMap<String, Vec<Value>> {
    discover_operator_tools_grouped().await.unwrap_or_default()
}

/// Python `portal_routes._discover_tools_payload` + `portal_list_tools` exception mapping.
pub async fn discover_tools_grouped_for_workspace(
    applied_cfg: Option<&Value>,
    cfg: &Value,
    tenant: &str,
    ws: &str,
    is_prod: bool,
    applied_mcp: &amf_contract::AppliedMcpRegistry,
) -> (BTreeMap<String, Vec<Value>>, Option<String>) {
    let mut specs = applied_cfg
        .and_then(|snap| build_workspace_mcp_specs(snap, tenant, ws, is_prod).ok())
        .unwrap_or_default();
    if specs.is_empty() {
        if let Ok(built) = build_workspace_mcp_specs(cfg, tenant, ws, is_prod) {
            if !built.is_empty() {
                // Python `_discover_tools_payload` stores newly built clients into
                // `_workspace_mcp_clients()` so subsequent chats see them too.
                applied_mcp.set(tenant, ws, cfg.clone());
                let mut namespaces: Vec<String> = built.keys().cloned().collect();
                namespaces.sort();
                APPLIED_MCP_NS_REGISTRY
                    .lock()
                    .insert(workspace_mcp_cache_key(tenant, ws), namespaces);
                specs = built;
            }
        }
    }

    if !specs.is_empty() {
        let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (ns, spec) in &specs {
            match tokio::time::timeout(Duration::from_secs(10), discover_client_tools(spec)).await {
                Ok(Ok(tools)) => {
                    out.insert(ns.clone(), tools);
                }
                Ok(Err(e)) => return (BTreeMap::new(), Some(e)),
                Err(_) => {
                    return (
                        BTreeMap::new(),
                        Some(format!("MCP discovery timed out for namespace {ns}")),
                    )
                }
            }
        }
        return (out, None);
    }

    match discover_operator_tools_grouped().await {
        Ok(grouped) => (grouped, None),
        Err(e) => (BTreeMap::new(), Some(e)),
    }
}

/// Shared view of namespaces active in `_workspace_mcp_clients` (used by `tools/status`).
pub static APPLIED_MCP_NS_REGISTRY: std::sync::LazyLock<
    parking_lot::Mutex<BTreeMap<String, Vec<String>>>,
> = std::sync::LazyLock::new(|| parking_lot::Mutex::new(BTreeMap::new()));

pub fn enabled_for_policy(policy: &Value, name: &str) -> bool {
    let allow: Vec<&str> = policy
        .get("allowlist")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    let deny: Vec<&str> = policy
        .get("denylist")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();
    if let Some(v) = policy.get("overrides").and_then(|o| o.get(name)) {
        return python_truthy(v);
    }
    if !allow.is_empty() && !allow.contains(&name) {
        return false;
    }
    if deny.contains(&name) {
        return false;
    }
    true
}

pub fn python_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

pub fn tool_status_list(tools_payload: &Value, policy: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    if let Some(obj) = tools_payload.as_object() {
        for (ns, arr) in obj {
            if let Some(list) = arr.as_array() {
                for t in list {
                    let Some(name) = t
                        .get("name")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                    else {
                        continue;
                    };
                    out.push(json!({
                        "name": name,
                        "enabled": enabled_for_policy(policy, name),
                        "status": "available",
                        "config": {"namespace": ns},
                    }));
                }
            }
        }
    }
    out
}

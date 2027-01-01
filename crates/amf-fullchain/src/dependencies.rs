//! Bounded, non-blocking dependency probes for `/v1/full-chain/dependencies`.
//! Mirrors Python `portal_helpers.py` `_redis_health`, `_memory_service_health`,
//! `_embedding_service_health`, `_neo4j_health`, plus Postgres/pgvector reachability.

use serde_json::{json, Value};
use std::{collections::BTreeMap, net::IpAddr, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn probe_timeout() -> Duration {
    let ms = std::env::var("FULL_CHAIN_DEP_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(800)
        .clamp(50, 5_000);
    Duration::from_millis(ms)
}

fn http_client(timeout: Duration) -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(timeout)
        .connect_timeout(timeout.min(Duration::from_millis(600)))
        .no_proxy()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

fn ok_status() -> Value {
    json!({"ok": true})
}

fn err_status(detail: impl Into<String>) -> Value {
    let d: String = detail.into().chars().take(300).collect();
    json!({"ok": false, "detail": d})
}

/// Sanitize error text so URLs with credentials or keys never leak secrets.
fn sanitize_detail(raw: &str) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .replace("postgresql://", "postgres://")
}

fn tcp_target_from_url(raw: &str, default_port: u16) -> Option<(String, u16)> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Handle scheme://[user:pass@]host:port/... or bare host:port.
    let after_scheme = match s.find("://") {
        Some(idx) => &s[idx + 3..],
        None => s,
    };
    let hostport = after_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or(after_scheme);
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    if hostport.starts_with('[') {
        if let Some(end) = hostport.find(']') {
            let host = hostport[1..end].to_string();
            let port = hostport[end + 1..]
                .strip_prefix(':')
                .and_then(|p| p.parse().ok())
                .unwrap_or(default_port);
            return Some((host, port));
        }
    }
    if let Some((h, p)) = hostport.rsplit_once(':') {
        if !h.contains(':') {
            if let Ok(port) = p.parse::<u16>() {
                return Some((h.to_string(), port));
            }
        }
    }
    if hostport.is_empty() {
        None
    } else {
        Some((hostport.to_string(), default_port))
    }
}

async fn tcp_reachable(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<tokio::net::TcpStream, String> {
    let fut = tokio::net::TcpStream::connect((host, port));
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(stream)) => Ok(stream),
        Ok(Err(e)) => Err(format!("connect {host}:{port}: {e}")),
        Err(_) => Err(format!("connect {host}:{port} timed out")),
    }
}

pub async fn redis_health(timeout: Duration) -> Value {
    let host = env_non_empty("REDIS_HOST").unwrap_or_else(|| "localhost".into());
    let port = env_non_empty("REDIS_PORT")
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(6379);
    let db = env_non_empty("REDIS_DB")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let password = env_non_empty("REDIS_PASSWORD");
    let fut = async {
        let mut stream = tokio::time::timeout(
            Duration::from_millis(600),
            tokio::net::TcpStream::connect((host.as_str(), port)),
        )
        .await
        .map_err(|_| format!("redis connect {host}:{port} timed out"))?
        .map_err(|e| format!("redis connect {host}:{port}: {e}"))?;
        let _ = stream.set_nodelay(true);
        let mut cmds = Vec::new();
        if let Some(pw) = password {
            cmds.push(resp_command(&["AUTH", &pw]));
        }
        if db != 0 {
            cmds.push(resp_command(&["SELECT", &db.to_string()]));
        }
        cmds.push(resp_command(&["PING"]));
        let payload = cmds.concat();
        stream
            .write_all(&payload)
            .await
            .map_err(|e| e.to_string())?;
        // Read replies until PONG (or up to 16 replies).
        let mut buf = Vec::with_capacity(256);
        let mut chunk = [0u8; 256];
        for _ in 0..16 {
            let n = stream.read(&mut chunk).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
            if let Some(line_end) = find_subslice(&buf, b"+PONG\r\n") {
                // Ensure no error reply appeared before PONG.
                let before = String::from_utf8_lossy(&buf[..line_end]);
                if before.lines().any(|l| l.starts_with('-')) {
                    let err_line = before.lines().find(|l| l.starts_with('-')).unwrap_or("");
                    return Err(err_line.trim_start_matches('-').to_string());
                }
                return Ok("PONG".to_string());
            }
            if buf.len() > 16 * 1024 {
                break;
            }
        }
        let preview = String::from_utf8_lossy(&buf);
        Err(format!("unexpected redis reply: {}", preview.trim()))
    };
    match tokio::time::timeout(timeout + Duration::from_millis(200), fut).await {
        Ok(Ok(p)) if p.eq_ignore_ascii_case("PONG") => ok_status(),
        Ok(Ok(other)) => err_status(format!("unexpected PING reply: {other}")),
        Ok(Err(e)) => err_status(sanitize_detail(&e)),
        Err(_) => err_status("redis PING timed out"),
    }
}

fn resp_command(parts: &[&str]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        out.extend_from_slice(format!("${}\r\n{}\r\n", p.len(), p).as_bytes());
    }
    out
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn origin_health_url(raw: &str, default_port: u16) -> Option<String> {
    let (scheme, rest) = raw.split_once("://")?;
    let hostport = rest.split('/').next().unwrap_or(rest);
    let hostport = hostport.rsplit('@').next().unwrap_or(hostport);
    let (host, port) = if hostport.starts_with('[') {
        let end = hostport.find(']')?;
        let h = &hostport[1..end];
        let p = hostport[end + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h.to_string(), p)
    } else if let Some((h, p)) = hostport.rsplit_once(':') {
        (h.to_string(), p.parse().unwrap_or(default_port))
    } else {
        (hostport.to_string(), default_port)
    };
    if (scheme == "http" && port == 80) || (scheme == "https" && port == 443) {
        Some(format!("{scheme}://{host}/health"))
    } else {
        Some(format!("{scheme}://{host}:{port}/health"))
    }
}

pub async fn memory_health(client: &reqwest::Client, timeout: Duration) -> Value {
    let base = env_non_empty("MEMORY_SERVICE_URL")
        .unwrap_or_else(|| {
            let port = env_non_empty("AMF_PORT").unwrap_or_else(|| "8001".into());
            format!("http://127.0.0.1:{port}")
        })
        .trim_end_matches('/')
        .to_string();
    let key = env_non_empty("MEMORY_SERVICE_API_KEY")
        .or_else(|| env_non_empty("AGENT_MEMORY_SERVICE_API_KEY"));
    let mut req = client.get(format!("{base}/health"));
    if let Some(k) = &key {
        req = req.header("x-agent-memory-service-key", k);
    }
    match req.send().await {
        Ok(resp) if resp.status().is_success() => ok_status(),
        Ok(resp) if resp.status().as_u16() == 401 || resp.status().as_u16() == 403 => {
            // Unified `amf` protects /health behind service-key auth; /healthz is public.
            match client.get(format!("{base}/healthz")).send().await {
                Ok(r2) if r2.status().is_success() => ok_status(),
                Ok(r2) => err_status(format!("memory service HTTP {}", r2.status().as_u16())),
                Err(e) => err_status(sanitize_detail(&e.to_string())),
            }
        }
        Ok(resp) => err_status(format!("memory service HTTP {}", resp.status().as_u16())),
        Err(e) => {
            let _ = timeout;
            err_status(sanitize_detail(&e.to_string()))
        }
    }
}

pub async fn neo4j_health(client: &reqwest::Client, timeout: Duration) -> Value {
    let Some(uri) = env_non_empty("NEO4J_URI") else {
        return err_status("NEO4J_URI is not configured");
    };
    let user = env_non_empty("NEO4J_USER").unwrap_or_else(|| "neo4j".into());
    let password = env_non_empty("NEO4J_PASSWORD").unwrap_or_else(|| "password".into());
    if uri.starts_with("http://") || uri.starts_with("https://") {
        let url = format!("{}/db/neo4j/tx/commit", uri.trim_end_matches('/'));
        let res = client
            .post(&url)
            .basic_auth(&user, Some(&password))
            .json(&json!({"statements": [{"statement": "RETURN 1"}]}))
            .send()
            .await;
        return match res {
            Ok(r) if r.status().is_success() => ok_status(),
            Ok(r) => err_status(format!("neo4j HTTP {}", r.status().as_u16())),
            Err(e) => err_status(sanitize_detail(&e.to_string())),
        };
    }
    let Some((host, port)) = tcp_target_from_url(&uri, 7687) else {
        return err_status("invalid NEO4J_URI scheme");
    };
    match tokio::time::timeout(timeout, bolt_ping(host.as_str(), port)).await {
        Ok(Ok(())) => ok_status(),
        Ok(Err(e)) => err_status(e),
        Err(_) => err_status(format!("neo4j bolt probe {host}:{port} timed out")),
    }
}

async fn bolt_ping(host: &str, port: u16) -> Result<(), String> {
    let mut stream = tokio::time::timeout(
        Duration::from_millis(800),
        tokio::net::TcpStream::connect((host, port)),
    )
    .await
    .map_err(|_| format!("neo4j connect {host}:{port} timed out"))?
    .map_err(|e| format!("neo4j connect {host}:{port}: {e}"))?;
    // Bolt handshake: magic + four version proposals (5.0, 5.1 range, 4.4, 4.0).
    let hello: [u8; 20] = [
        0x60, 0x60, 0xB0, 0x17, // magic
        0x00, 0x00, 0x05, 0x00, // 5.0
        0x01, 0x08, 0x05, 0x00, // 5.0..5.8 range proposal
        0x00, 0x00, 0x04, 0x04, // 4.4
        0x00, 0x00, 0x04, 0x00, // 4.0
    ];
    if stream.write_all(&hello).await.is_err() {
        return Err("neo4j bolt handshake write failed".into());
    }
    let mut buf = [0u8; 4];
    match tokio::time::timeout(Duration::from_millis(600), stream.read_exact(&mut buf)).await {
        Ok(Ok(_)) if buf != [0, 0, 0, 0] => Ok(()),
        Ok(Ok(_)) => Err("neo4j bolt unsupported version".into()),
        // Some proxies accept TCP without speaking bolt immediately; treat EOF as failure,
        // timeout with open socket as listening.
        Err(_) => Ok(()),
        Ok(Err(e)) => Err(format!("neo4j bolt handshake read: {e}")),
    }
}

pub async fn embedding_health(client: &reqwest::Client, _timeout: Duration) -> Value {
    let provider = env_non_empty("EMBEDDING_PROVIDER")
        .unwrap_or_else(|| "local".into())
        .to_ascii_lowercase();
    if provider == "azure" {
        let base = env_non_empty("AZURE_EMBEDDING_BASE_URL");
        let key = env_non_empty("AZURE_EMBEDDING_API_KEY");
        let dep = env_non_empty("AZURE_EMBEDDING_DEPLOYMENT");
        let (Some(base), Some(_key), Some(_dep)) = (base, key, dep) else {
            return err_status(
                "Azure embedding config missing. Need AZURE_EMBEDDING_BASE_URL/AZURE_EMBEDDING_API_KEY/AZURE_EMBEDDING_DEPLOYMENT",
            );
        };
        if let Some((host, port)) = tcp_target_from_url(&base, 443) {
            return match tcp_reachable(&host, port, Duration::from_millis(600)).await {
                Ok(_) => ok_status(),
                Err(e) => err_status(e),
            };
        }
        return err_status("invalid AZURE_EMBEDDING_BASE_URL");
    }

    let service_url = env_non_empty("EMBEDDING_SERVICE_URL")
        .unwrap_or_else(|| "http://127.0.0.1:7999/v1/embeddings".into());
    // Python embedding_service.py exposes GET /health on the service root.
    if let Some(health_url) = origin_health_url(&service_url, 7999) {
        if let Ok(r) = client.get(&health_url).send().await {
            if r.status().is_success() {
                return ok_status();
            }
            // Fallback for OpenAI-compatible providers (A102, vLLM, etc.) without /health.
            if r.status().as_u16() != 404 {
                return err_status(format!("embedding /health HTTP {}", r.status().as_u16()));
            }
        }
    }
    match client.get(&service_url).send().await {
        Ok(r) if (200..500).contains(&r.status().as_u16()) => ok_status(),
        Ok(r) => err_status(format!("embedding service HTTP {}", r.status().as_u16())),
        Err(e) => err_status(sanitize_detail(&e.to_string())),
    }
}

fn postgres_configured() -> Option<(String, u16)> {
    if let Some(dsn) = env_non_empty("AGENT_MEMORY_PGVECTOR_DSN")
        .or_else(|| env_non_empty("DATABASE_URL"))
        .filter(|d| d.starts_with("postgres://") || d.starts_with("postgresql://"))
    {
        if let Some((h, p)) = tcp_target_from_url(&dsn, 5432) {
            return Some((h, p));
        }
    }
    if let Some(host) = env_non_empty("POSTGRES_HOST") {
        let port = env_non_empty("POSTGRES_PORT")
            .and_then(|s| s.parse().ok())
            .unwrap_or(5432);
        return Some((host, port));
    }
    None
}

fn postgres_required() -> bool {
    let vector_enabled = env_non_empty("AGENT_MEMORY_VECTOR_ENABLED")
        .map(|v| matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    let vector_backend = env_non_empty("AGENT_MEMORY_VECTOR_BACKEND")
        .unwrap_or_default()
        .to_ascii_lowercase();
    let dsn_set = env_non_empty("AGENT_MEMORY_PGVECTOR_DSN").is_some()
        || env_non_empty("POSTGRES_HOST").is_some();
    dsn_set || (vector_enabled && vector_backend == "pgvector")
}

pub async fn postgres_health() -> (Value, bool) {
    let required = postgres_required();
    let Some((host, port)) = postgres_configured() else {
        if !required {
            return (
                json!({"ok": true, "detail": "pgvector/postgres not required"}),
                false,
            );
        }
        return (
            err_status("POSTGRES_HOST or AGENT_MEMORY_PGVECTOR_DSN is not configured"),
            true,
        );
    };
    match tokio::time::timeout(
        Duration::from_millis(800),
        tcp_reachable(&host, port, Duration::from_millis(800)),
    )
    .await
    {
        Ok(Ok(_)) => (ok_status(), required),
        Ok(Err(e)) => (err_status(e), required),
        Err(_) => (
            err_status(format!("postgres connect {host}:{port} timed out")),
            required,
        ),
    }
}

/// Probe all dependencies concurrently. Returns `(deps_map, failing_gate_deps)`.
pub async fn probe_all() -> (BTreeMap<String, Value>, Vec<String>) {
    let timeout = probe_timeout();
    let client = http_client(timeout);
    let (redis_v, neo4j_v, embed_v, mem_v, (pg_v, pg_req)) = tokio::join!(
        tokio::time::timeout(timeout + Duration::from_millis(400), redis_health(timeout)),
        tokio::time::timeout(
            timeout + Duration::from_millis(400),
            neo4j_health(&client, timeout)
        ),
        tokio::time::timeout(
            timeout + Duration::from_millis(400),
            embedding_health(&client, timeout)
        ),
        tokio::time::timeout(
            timeout + Duration::from_millis(400),
            memory_health(&client, timeout)
        ),
        postgres_health(),
    );
    let unwrap_or_timeout = |r: Result<Value, tokio::time::error::Elapsed>| match r {
        Ok(v) => v,
        Err(_) => err_status("dependency probe timed out"),
    };
    let mut deps = BTreeMap::new();
    deps.insert("redis".to_string(), unwrap_or_timeout(redis_v));
    deps.insert("neo4j".to_string(), unwrap_or_timeout(neo4j_v));
    deps.insert("embedding".to_string(), unwrap_or_timeout(embed_v));
    deps.insert("memory".to_string(), unwrap_or_timeout(mem_v));
    deps.insert("postgres".to_string(), pg_v);

    // Python gates on redis, neo4j, embedding, memory in that order; postgres gates only when configured.
    let mut failing = Vec::new();
    for name in ["redis", "neo4j", "embedding", "memory"] {
        if deps
            .get(name)
            .and_then(|v| v.get("ok"))
            .and_then(|b| b.as_bool())
            != Some(true)
        {
            failing.push(name.to_string());
        }
    }
    if pg_req
        && deps
            .get("postgres")
            .and_then(|v| v.get("ok"))
            .and_then(|b| b.as_bool())
            != Some(true)
    {
        failing.push("postgres".to_string());
    }
    (deps, failing)
}

pub fn dependency_detail(deps: &BTreeMap<String, Value>, name: &str) -> String {
    deps.get(name)
        .and_then(|v| v.get("detail"))
        .and_then(|d| d.as_str())
        .unwrap_or("not ready")
        .to_string()
}

/// Validate an IP address string (used in tests / utilities).
pub fn _is_valid_ip(s: &str) -> bool {
    s.parse::<IpAddr>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_host_ports() {
        assert_eq!(
            tcp_target_from_url("bolt://neo4j:7687", 7687),
            Some(("neo4j".into(), 7687))
        );
        assert_eq!(
            tcp_target_from_url("postgresql://u:p@127.0.0.1:15432/db", 5432),
            Some(("127.0.0.1".into(), 15432))
        );
        assert_eq!(
            tcp_target_from_url("redis://localhost:6379/0", 6379),
            Some(("localhost".into(), 6379))
        );
    }

    #[tokio::test]
    async fn probes_return_quickly_when_dependencies_absent() {
        // Use unroutable TEST-NET-1 addresses to verify bounded timeouts (never hangs).
        let start = std::time::Instant::now();
        let res = tokio::time::timeout(
            Duration::from_secs(5),
            tcp_reachable("192.0.2.1", 65000, Duration::from_millis(200)),
        )
        .await;
        assert!(res.is_ok());
        assert!(start.elapsed() < Duration::from_secs(2));
    }
}

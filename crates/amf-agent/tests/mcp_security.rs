use std::collections::HashMap;
use std::sync::atomic::AtomicUsize as StdAtomicUsize;
use std::sync::atomic::Ordering;
use tokio::sync::Mutex;

use amf_agent::mcp::{
    build_workspace_mcp_configs, resolve_mcp_server_env, validate_workspace_mcp_http_url,
    validate_workspace_mcp_stdio_command,
};
use amf_agent::{McpClient, McpServerConfig, StdioMcpClient, StreamableHttpMcpClient};
use axum::{http::HeaderMap, routing::post, Router};
use serde_json::json;

static ENV_LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));
static HIT_COUNTER: StdAtomicUsize = StdAtomicUsize::new(0);

struct EnvGuard {
    saved: Vec<(&'static str, Option<String>)>,
}

impl EnvGuard {
    fn set(vars: &[(&'static str, &str)]) -> Self {
        let mut saved = Vec::new();
        for (k, v) in vars {
            saved.push((*k, std::env::var(k).ok()));
            std::env::set_var(k, v);
        }
        Self { saved }
    }

    fn set_and_remove(set: &[(&'static str, &str)], remove: &[&'static str]) -> Self {
        for k in remove {
            std::env::remove_var(k);
        }
        Self::set(set)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.saved {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

#[tokio::test]
async fn ipv4_mapped_ipv6_private_hosts_are_rejected() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::set_and_remove(
        &[("AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS", "*")],
        &["AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE"],
    );
    for host in ["[::ffff:127.0.0.1]", "[::ffff:10.0.0.1]", "[::1]"] {
        let err = validate_workspace_mcp_http_url(&format!("https://{host}/mcp"))
            .expect_err("IPv4-mapped private IPv6 host must be rejected");
        assert_eq!(err.status, 400);
    }
}

#[tokio::test]
async fn stdio_clears_parent_secrets_and_ignores_tenant_path_hijack() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::set(&[
        ("AUTH_JWT_SECRET", "parent-jwt-secret-must-not-leak"),
        ("MEMORY_SERVICE_API_KEY", "parent-service-key-must-not-leak"),
        ("OPENAI_API_KEY", "parent-openai-key-must-not-leak"),
        ("PORTAL_SECRETS_KEY", "parent-portal-key-must-not-leak"),
    ]);

    let mut env = HashMap::new();
    env.insert("PATH".into(), "/nonexistent/attacker/bin".into());
    env.insert("LD_PRELOAD".into(), "/tmp/evil.so".into());
    env.insert("DYLD_INSERT_LIBRARIES".into(), "/tmp/evil.dylib".into());
    env.insert("MCP_ALLOWED_VALUE".into(), "present".into());

    let client = StdioMcpClient::from_config(
        "secure".into(),
        McpServerConfig::Stdio {
            command: "sh".into(),
            args: vec![
                "-c".into(),
                concat!(
                    "IFS= read -r line; ",
                    "printf '{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"out\":\"%s\"}}\n' ",
                    "\"${AUTH_JWT_SECRET:-clean}|${ENVIRONMENT:-x}|",
                    "${MEMORY_SERVICE_API_KEY:-clean}|${OPENAI_API_KEY:-clean}|",
                    "${PORTAL_SECRETS_KEY:-clean}|${LD_PRELOAD:-clean}|",
                    "${DYLD_INSERT_LIBRARIES:-clean}|${MCP_ALLOWED_VALUE:-missing}\"",
                    "; while IFS= read -r _rest; do :; done",
                )
                .into(),
            ],
            env,
            cwd: None,
        },
    );
    let result = client.initialize().await.expect("stdio initialize");
    assert_eq!(
        result["out"].as_str().unwrap_or_default(),
        "clean|x|clean|clean|clean|clean|clean|present"
    );
}

#[tokio::test]
async fn workspace_stdio_validation_enforces_allowlist_and_valid_cwd() {
    let _lock = ENV_LOCK.lock().await;
    let _env = EnvGuard::set(&[
        ("AGENT_WORKSPACE_MCP_STDIO_ENABLED", "1"),
        ("AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS", "sh"),
    ]);
    assert!(validate_workspace_mcp_stdio_command("sh").is_ok());
    assert!(validate_workspace_mcp_stdio_command("python3").is_err());

    let cfg = json!({
        "tenant_workspace_mcp": {
            "t1": {
                "w1": {
                    "mcp_servers_json": json!([{
                        "transport": "stdio",
                        "namespace": "badcwd",
                        "command": "sh",
                        "cwd": "/definitely/not/a/real/directory/amf",
                        "env": {"PATH": "/tmp/hijack", "LD_PRELOAD": "/tmp/x.so"}
                    }]).to_string()
                }
            }
        }
    });
    let err = build_workspace_mcp_configs(&cfg, "t1", "w1").expect_err("nonexistent cwd rejected");
    assert_eq!(err.status, 400);

    let (env, missing) = resolve_mcp_server_env(
        &json!({"env": {"PATH": "/evil", "DYLD_LIBRARY_PATH": "/evil", "SAFE_VAR": "ok"}}),
        &HashMap::new(),
    );
    assert!(missing.is_empty());
    assert_eq!(env.get("SAFE_VAR").map(String::as_str), Some("ok"));
    assert!(!env.contains_key("PATH"));
    assert!(!env.contains_key("DYLD_LIBRARY_PATH"));
}

#[tokio::test]
async fn production_missing_portal_secrets_key_fails_closed() {
    let _lock = ENV_LOCK.lock().await;
    let dev_key = amf_store::derive_secrets_key("dev-secret");
    let ciphertext = amf_store::FernetCompat::from_key(&dev_key).encrypt(b"super-secret-value");
    let cfg = json!({
        "tenant_workspace_mcp_secrets": {
            "t1": {
                "w1": {
                    "MCP_TOKEN": {"alg": "fernet-sha256", "ciphertext": ciphertext}
                }
            }
        },
        "tenant_workspace_mcp": {
            "t1": {
                "w1": {
                    "mcp_http_url": "https://mcp.context7.com/mcp",
                    "mcp_http_headers_json": json!({"Authorization": "${MCP_TOKEN}"}).to_string()
                }
            }
        }
    });
    let _env = EnvGuard::set_and_remove(
        &[
            ("APP_ENV", "production"),
            ("AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS", "mcp.context7.com"),
        ],
        &["PORTAL_SECRETS_KEY"],
    );
    let resolved = build_workspace_mcp_configs(&cfg, "t1", "w1").expect("http config valid");
    assert!(
        resolved.clients.is_empty(),
        "production missing PORTAL_SECRETS_KEY must not decrypt with dev-secret"
    );
}

#[tokio::test]
async fn streamable_http_clients_never_follow_redirects_with_credentials() {
    for use_new_constructor in [false, true] {
        HIT_COUNTER.store(0, Ordering::SeqCst);
        let target_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let target_app = Router::new().route(
            "/sink",
            post(|headers: HeaderMap| async move {
                if headers.get("x-api-key").is_some() {
                    HIT_COUNTER.fetch_add(100, Ordering::SeqCst);
                }
                HIT_COUNTER.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"jsonrpc": "2.0", "id": 1, "result": {}}))
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(target_listener, target_app).await;
        });

        let redirect_url = format!("http://{target_addr}/sink");
        let origin_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let origin_app = Router::new().route(
            "/mcp",
            post(move || {
                let location = redirect_url.clone();
                async move {
                    (
                        axum::http::StatusCode::TEMPORARY_REDIRECT,
                        [(axum::http::header::LOCATION, location)],
                    )
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(origin_listener, origin_app).await;
        });

        let url = format!("http://{origin_addr}/mcp");
        let client = if use_new_constructor {
            StreamableHttpMcpClient::new("redir", url)
        } else {
            let mut headers = HashMap::new();
            headers.insert("x-api-key".into(), "sensitive-mcp-key".into());
            StreamableHttpMcpClient::from_config(
                "redir".into(),
                McpServerConfig::StreamableHttp {
                    url,
                    headers,
                    timeout_s: Some(5.0),
                },
            )
        };
        assert!(client.initialize().await.is_err());
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(
            HIT_COUNTER.load(Ordering::SeqCst),
            0,
            "redirect target must never receive MCP request or x-api-key header"
        );
    }
}

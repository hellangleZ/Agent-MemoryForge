use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    response::IntoResponse,
    routing::{post, Router},
};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};
use tokio::sync::Mutex;
use tower::ServiceExt;

use amf_portal::{portal_router, PortalState};
use amf_store::{
    AuthStore, ConfigStore, FileConfigStore, InMemoryAuthStore, InMemoryConversationStore,
    InMemoryObsStore, SqliteUsageStore,
};

static ENV_LOCK: std::sync::LazyLock<Mutex<()>> = std::sync::LazyLock::new(|| Mutex::new(()));

struct EnvGuard(Vec<(String, Option<String>)>);

impl EnvGuard {
    fn apply(pairs: &[(&str, Option<&str>)]) -> Self {
        let mut saved = Vec::new();
        for (k, v) in pairs {
            saved.push((k.to_string(), std::env::var(k).ok()));
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
        Self(saved)
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.0 {
            match v {
                Some(val) => std::env::set_var(k, val),
                None => std::env::remove_var(k),
            }
        }
    }
}

struct Harness {
    app: Router,
    applied: Arc<amf_contract::AppliedMcpRegistry>,
    config: Arc<FileConfigStore>,
    dir: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn make_harness(upstream_url: &str, service_key: Option<&str>) -> Harness {
    let dir = std::env::temp_dir().join(format!("amf-w4-portal-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth = Arc::new(InMemoryAuthStore::new());
    auth.create_user("boss", "AdminPass123!", "tenant_1", Some("admin"))
        .await
        .unwrap();
    auth.create_user("owner", "OwnerPass123!", "tenant_1", Some("user"))
        .await
        .unwrap();
    let cfg_path = dir.join("portal_config.json");
    let config = Arc::new(FileConfigStore::new(&cfg_path, [9u8; 32]).unwrap());
    // Seed a workspace `ws_shared` where `owner` is an owner and `member` is only a member.
    config
        .update(Box::new(|c| {
            c["workspace_members"] = json!({
                "tenant_1": {
                    "ws_shared": [
                        {"user_id": "owner", "role": "owner"},
                        {"user_id": "member", "role": "member"}
                    ]
                }
            });
        }))
        .await
        .unwrap();
    auth.create_user("member", "MemberPass123!", "tenant_1", Some("user"))
        .await
        .unwrap();

    let applied = Arc::new(amf_contract::AppliedMcpRegistry::new());
    let state = Arc::new(PortalState {
        auth,
        usage: Arc::new(SqliteUsageStore::open_in_memory().unwrap()),
        obs: Arc::new(InMemoryObsStore::default()),
        config: config.clone(),
        conversations: Arc::new(InMemoryConversationStore::default()),
        jwt_secret: "w4-portal-jwt-secret".into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        jwt_expires_in_s: 3600,
        is_production: false,
        default_memory_service_url: upstream_url.to_string(),
        memory_url_allowlist: Vec::new(),
        service_api_key: service_key.map(str::to_string),
        portal_config_path: Some(cfg_path),
        applied_mcp: applied.clone(),
    });
    Harness {
        app: portal_router().with_state(state),
        applied,
        config,
        dir,
    }
}

async fn login(_h: &Harness, user: &str, pass: &str) -> String {
    let _ = pass;
    amf_store::create_portal_access_token(
        "w4-portal-jwt-secret",
        "HS256",
        "portal",
        user,
        "tenant_1",
        3600,
    )
    .unwrap()
}

async fn req(
    h: &Harness,
    method: &str,
    path: &str,
    token: &str,
    ws: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder()
        .method(method)
        .uri(path)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    if !ws.is_empty() {
        b = b.header("x-workspace-id", ws);
    }
    let bytes = if let Some(v) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        serde_json::to_vec(&v).unwrap()
    } else {
        Vec::new()
    };
    let resp = h
        .app
        .clone()
        .oneshot(b.body(Body::from(bytes)).unwrap())
        .await
        .unwrap();
    let st = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), 16 * 1024 * 1024)
        .await
        .unwrap();
    (st, serde_json::from_slice(&raw).unwrap_or(Value::Null))
}

#[tokio::test]
async fn portal_memory_proxy_matches_python_bodies_roles_and_responses() {
    let _guard = ENV_LOCK.lock().await;
    let _env = EnvGuard::apply(&[("PORTAL_SECRETS_KEY", Some("w4-test-portal-secrets-key"))]);
    let seen = Arc::new(Mutex::new(
        Vec::<(String, BTreeMap<String, String>, Value)>::new(),
    ));
    let seen_bg = seen.clone();

    let app = Router::new().route(
        "/v1/memory/{*rest}",
        post(move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
            let seen = seen_bg.clone();
            async move {
                let path = "memory".to_string();
                let key = headers
                    .get("x-agent-memory-service-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                let val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                seen.lock().await.push((path, BTreeMap::from([
                    ("key".into(), key),
                    ("auth".into(), auth),
                ]), val.clone()));
                if val.get("tier").and_then(Value::as_str) == Some("semantic") {
                    return (
                        StatusCode::UNPROCESSABLE_ENTITY,
                        axum::Json(json!({"detail": "Unsupported tier: semantic", "code": "upstream_422"})),
                    )
                        .into_response();
                }
                axum::Json(json!({"status": "success", "data": val})).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let base = format!("http://{addr}");
    let _env_url = EnvGuard::apply(&[("MEMORY_SERVICE_URL", Some(base.as_str()))]);
    let h = make_harness(&base, Some("internal-svc-key-123")).await;

    let boss = login(&h, "boss", "AdminPass123!").await;
    let member = login(&h, "member", "MemberPass123!").await;

    // Admin reads someone else's preferences -> user_id stays "other", actor_role="admin".
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/read",
        &boss,
        "ws_default",
        Some(json!({"tier": "preferences", "user_id": "other", "scopes": []})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "success");
    let inner = &body["data"];
    assert_eq!(inner["user_id"], "other");
    assert_eq!(inner["actor_user_id"], "boss");
    assert_eq!(inner["actor_role"], "admin");
    assert_eq!(
        inner["scopes"],
        Value::Null,
        "empty scopes list -> None in Python"
    );
    assert!(inner.get("metadata").is_none());
    {
        let s = seen.lock().await;
        assert_eq!(s.last().unwrap().1["key"], "internal-svc-key-123");
        assert_eq!(s.last().unwrap().1["auth"], "", "JWT never forwarded");
    }

    // Non-private tier omitted user_id -> user_id null, actor_user_id/actor_role present.
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/read",
        &member,
        "ws_shared",
        Some(json!({"tier": "semantic", "query": "hello"})),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNPROCESSABLE_ENTITY,
        "upstream status propagated: {body}"
    );
    assert_eq!(body["detail"], "Unsupported tier: semantic");
    assert_eq!(body["code"], "upstream_422");
    {
        let s = seen.lock().await;
        let p = &s.last().unwrap().2;
        assert_eq!(p["user_id"], Value::Null);
        assert_eq!(p["actor_user_id"], "member");
        assert_eq!(p["actor_role"], "user");
    }

    // Non-admin member reading another user's private tier -> 403.
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/read",
        &member,
        "ws_shared",
        Some(json!({"tier": "preferences", "user_id": "other"})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "preference user scope denied");

    // stats: exact {tenant_id, workspace_id} only (no actor_user_id / metadata).
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/stats",
        &member,
        "ws_shared",
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({"tenant_id": "tenant_1", "workspace_id": "ws_shared"})
    );

    // Member on workspace with role="member" cannot rebuild index -> 403 "workspace owner required".
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/index/rebuild",
        &member,
        "ws_shared",
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"], "workspace owner required");

    // Workspace owner CAN rebuild, and body has only tenant_id/workspace_id.
    let owner = login(&h, "owner", "OwnerPass123!").await;
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/index/rebuild",
        &owner,
        "ws_shared",
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(
        body["data"],
        json!({"tenant_id": "tenant_1", "workspace_id": "ws_shared"})
    );

    // Missing body -> 422 loc ["body"]; service key alone -> 401.
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/memory/read",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"], json!(["body"]));
}

#[tokio::test]
async fn secret_status_decrypts_ciphertext_and_apply_lifecycle_drives_applied_registry() {
    let _guard = ENV_LOCK.lock().await;
    let _env = EnvGuard::apply(&[
        ("PORTAL_SECRETS_KEY", Some("w4-test-portal-secrets-key")),
        ("AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK", Some("0")),
    ]);
    let h = make_harness("http://127.0.0.1:59998", Some("svc")).await;
    let boss = login(&h, "boss", "AdminPass123!").await;

    // Save an HTTP MCP config as draft: NOT applied to chat registry yet.
    let (st, _) = req(
        &h,
        "POST",
        "/portal/v1/workspace/config",
        &boss,
        "ws_default",
        Some(json!({
            "mcp_http_url": "https://mcp.context7.com/mcp",
            "mcp_http_namespace": "context7",
            "mcp_http_headers_json": json!({"CONTEXT7_API_KEY": "ctx-secret-value-123456789"}).to_string(),
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(
        !h.applied.contains_key("tenant_1", "ws_default"),
        "draft save must not activate MCP"
    );

    // Secrets are decrypted to report configured=true; corrupt ciphertext is omitted.
    let (st, sec) = req(
        &h,
        "GET",
        "/portal/v1/workspace/secrets",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(sec["data"]["configured"], json!({"CONTEXT7_API_KEY": true}));

    h.config
        .update(Box::new(|c| {
            c["tenant_workspace_mcp_secrets"]["tenant_1"]["ws_default"]["BROKEN_KEY"] =
                json!({"v": "1", "alg": "fernet-sha256", "ciphertext": "corrupt-ciphertext"});
            c["tenant_workspace_mcp_secrets"]["tenant_1"]["ws_default"]["LEGACY_PLAIN"] =
                json!("plain-legacy-token");
            c["tenant_workspace_mcp_secrets"]["tenant_1"]["ws_default"]["LEGACY_EMPTY"] = json!("");
        }))
        .await
        .unwrap();
    let (st, sec_after) = req(
        &h,
        "GET",
        "/portal/v1/workspace/secrets",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sec_after}");
    assert_eq!(sec_after["data"]["configured"]["CONTEXT7_API_KEY"], true);
    assert_eq!(sec_after["data"]["configured"]["LEGACY_PLAIN"], true);
    assert!(sec_after["data"]["configured"]
        .get("LEGACY_EMPTY")
        .is_none());
    assert!(
        sec_after["data"]["configured"].get("BROKEN_KEY").is_none(),
        "corrupt ciphertext must not report configured=true: {sec_after}"
    );

    // Apply activates AppliedMcpRegistry snapshot.
    let (st, body) = req(
        &h,
        "POST",
        "/portal/v1/workspace/apply",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["namespaces"], json!(["context7"]));
    assert!(h.applied.contains_key("tenant_1", "ws_default"));

    let (_, status) = req(
        &h,
        "GET",
        "/portal/v1/tools/status",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(status["data"]["workspace_applied"], true);

    // Saving secrets deactivates MCP until re-applied (Python `pop(_workspace_mcp_clients)`).
    let (st, _) = req(
        &h,
        "POST",
        "/portal/v1/workspace/secrets",
        &boss,
        "ws_default",
        Some(json!({"values": {"NEON_API_KEY": "neon-xyz-1234567890"}, "clear": []})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!h.applied.contains_key("tenant_1", "ws_default"));
    let (_, status2) = req(
        &h,
        "GET",
        "/portal/v1/tools/status",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(status2["data"]["workspace_applied"], false);
}

#[tokio::test]
async fn tools_default_is_empty_and_stdio_env_discovers_real_tools_with_sanitized_env() {
    let _guard = ENV_LOCK.lock().await;
    let _env = EnvGuard::apply(&[
        ("AGENT_MEMORY_MCP_SERVERS", None),
        ("AGENT_MEMORY_MCP_STDIO", None),
        ("MCP_STDIO_COMMAND", None),
        ("MCP_STDIO_ARGS", None),
        ("MCP_ENABLED", None),
        ("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S", None),
        ("PORTAL_TOOLS_DISCOVERY_CACHE_TTL_S", None),
        ("AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK", Some("0")),
        (
            "PARENT_SUPER_SECRET_SHOULD_NOT_LEAK",
            Some("canary-secret-999"),
        ),
    ]);
    let h = make_harness("http://127.0.0.1:59997", Some("svc")).await;
    let boss = login(&h, "boss", "AdminPass123!").await;

    // 1. No MCP configured -> `data` and `tools_by_namespace` are `{}`, NOT builtin_memory_tools.
    let (st, cold) = req(
        &h,
        "GET",
        "/portal/v1/tools?refresh=false",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(cold["data"], json!({}));
    assert_eq!(cold["tools_by_namespace"], json!({}));
    assert_eq!(cold["discovery"]["cached"], false);

    let (st, refreshed) = req(
        &h,
        "GET",
        "/portal/v1/tools?refresh=true",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{refreshed}");
    assert_eq!(
        refreshed["data"],
        json!({}),
        "no builtin fallback when MCP absent"
    );
    assert_eq!(refreshed["tools_by_namespace"], json!({}));
    assert_eq!(refreshed["warning"], Value::Null);

    // 2. Write a tiny self-contained newline JSON-RPC stdio MCP server script (no external packages).
    let py = "/Users/chilikevin/miniconda3/bin/python";
    let py = if std::path::Path::new(py).exists() {
        py
    } else {
        "python3"
    };
    let script_path = h.dir.join("fake_mcp.py");
    std::fs::write(
        &script_path,
        r#"
import sys, json, os
canary = os.environ.get("PARENT_SUPER_SECRET_SHOULD_NOT_LEAK", "")
configured_val = os.environ.get("MY_SERVER_FLAG", "")
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": msg["id"], "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake", "version": "1"}}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
    elif method == "tools/list":
        tools = [{"name": "ping_env", "description": f"canary={canary} flag={configured_val}", "inputSchema": {"type": "object", "properties": {}}}]
        resp = {"jsonrpc": "2.0", "id": msg["id"], "result": {"tools": tools}}
        sys.stdout.write(json.dumps(resp) + "\n")
        sys.stdout.flush()
"#,
    )
    .unwrap();

    // AGENT_MEMORY_MCP_STDIO JSON format -> namespace "mcp".
    let stdio_cfg = json!({
        "command": py,
        "args": [script_path.to_string_lossy().to_string()],
        "env": {"MY_SERVER_FLAG": "stdio-on"},
    })
    .to_string();
    let _env2 = EnvGuard::apply(&[("AGENT_MEMORY_MCP_STDIO", Some(stdio_cfg.as_str()))]);
    let (st, r2) = req(
        &h,
        "GET",
        "/portal/v1/tools?refresh=true",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r2}");
    assert_eq!(r2["warning"], Value::Null);
    let tools = r2["data"]["mcp"]
        .as_array()
        .expect("mcp namespace tools array");
    assert_eq!(tools.len(), 1, "{r2}");
    assert_eq!(tools[0]["name"], "mcp.ping_env");
    assert_eq!(tools[0]["schema"]["description"], "canary= flag=stdio-on");
    assert!(
        !r2.to_string().contains("canary-secret-999"),
        "parent env secret leaked to stdio child!"
    );

    // 3. AGENT_MEMORY_MCP_SERVERS with "type":"stdio" and namespace "customns" -> group "customns".
    let servers_cfg = json!([{
        "type": "stdio",
        "namespace": "customns",
        "command": py,
        "args": [script_path.to_string_lossy().to_string()],
        "env": {"MY_SERVER_FLAG": "servers-on"},
    }])
    .to_string();
    let _env3 = EnvGuard::apply(&[
        ("AGENT_MEMORY_MCP_SERVERS", Some(servers_cfg.as_str())),
        ("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S", Some("0")),
    ]);
    let (st, r3) = req(
        &h,
        "GET",
        "/portal/v1/tools?refresh=true",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{r3}");
    let arr = r3["data"]["customns"]
        .as_array()
        .expect("customns namespace");
    assert_eq!(arr.len(), 1);
    assert_eq!(arr[0]["name"], "customns.ping_env");
    assert_eq!(arr[0]["schema"]["description"], "canary= flag=servers-on");

    // Non-refresh read hits cache -> `discovery.cached = true` with microsecond ISO `updated_at`.
    let (_, cached) = req(
        &h,
        "GET",
        "/portal/v1/tools?refresh=false",
        &boss,
        "ws_default",
        None,
    )
    .await;
    assert_eq!(cached["discovery"]["cached"], true);
    let updated_at = cached["discovery"]["updated_at"].as_str().unwrap();
    assert!(updated_at.ends_with("+00:00"), "{updated_at}");
}

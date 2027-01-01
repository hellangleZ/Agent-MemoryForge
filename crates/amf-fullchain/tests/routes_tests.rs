use amf_fullchain::{routes::FullChainState, FullChainConfig, FullChainManager};
use serde_json::{json, Value};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, OnceLock,
    },
    time::Duration,
};

struct TempDir(PathBuf);
impl TempDir {
    fn new() -> Self {
        static CNT: AtomicU64 = AtomicU64::new(0);
        let n = CNT.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("amf-fc-routes-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

static ENV_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
fn env_lock() -> &'static tokio::sync::Mutex<()> {
    ENV_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn clear_fc_env() {
    for k in [
        "AGENT_GATEWAY_API_KEY",
        "FULL_CHAIN_CONTROL_ENABLED",
        "FULL_CHAIN_CONTROL_ALLOWED_TENANTS",
        "FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES",
        "FULL_CHAIN_CONTROL_ALLOWED_ACTIONS",
        "PLATFORM_ADMIN_TENANTS",
        "PORTAL_PLATFORM_ADMIN_TENANTS",
    ] {
        unsafe { std::env::remove_var(k) };
    }
}

fn make_jwt(secret: &str, sub: &str, tenant: &str) -> String {
    amf_store::create_portal_access_token(secret, "HS256", "portal", sub, tenant, 3600).unwrap()
}

async fn spawn_server(root: &Path, secret: &str) -> (String, tokio::task::JoinHandle<()>) {
    let cfg = FullChainConfig::from_env(Some(root.to_path_buf()));
    let mgr = FullChainManager::new(cfg);
    let mut s = FullChainState::new(mgr);
    s.jwt_secret = secret.to_string();
    let state = Arc::new(s);
    let app = amf_fullchain::router(state.clone()).with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (format!("http://{addr}"), handle)
}

async fn call(
    client: &reqwest::Client,
    base: &str,
    method: reqwest::Method,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<Value>,
) -> (u16, reqwest::header::HeaderMap, Vec<u8>) {
    let mut req = client.request(method, format!("{base}{path}"));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status().as_u16();
    let hdrs = resp.headers().clone();
    let bytes = resp.bytes().await.unwrap().to_vec();
    (status, hdrs, bytes)
}

#[tokio::test]
async fn rbac_order_and_flags_match_python() {
    let _guard = env_lock().lock().await;
    clear_fc_env();
    let tmp = TempDir::new();
    let secret = "fc-test-secret";
    let (base, _h) = spawn_server(tmp.path(), secret).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let admin_tok = make_jwt(secret, "admin", "admin");
    let user_tok = make_jwt(secret, "u1", "t1");
    let bearer_admin = format!("Bearer {admin_tok}");
    let bearer_user = format!("Bearer {user_tok}");

    let (s, _, _) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &[],
        None,
    )
    .await;
    assert!(s == 401 || s == 403);

    unsafe { std::env::set_var("AGENT_GATEWAY_API_KEY", "k") };
    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ENABLED", "1") };
    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &[],
        None,
    )
    .await;
    assert_eq!(s, 401);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["detail"],
        "Unauthorized"
    );

    let (s, _, _) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &[("x-api-key", "k"), ("authorization", &bearer_admin)],
        None,
    )
    .await;
    assert_eq!(s, 400);

    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &[
            ("x-api-key", "k"),
            ("authorization", &bearer_user),
            ("x-workspace-id", "ws1"),
        ],
        None,
    )
    .await;
    assert_eq!(s, 403);
    assert!(serde_json::from_slice::<Value>(&b).unwrap()["detail"]
        .as_str()
        .unwrap()
        .contains("platform admin"));

    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ENABLED", "0") };
    let admin_hdrs = [
        ("x-api-key", "k"),
        ("authorization", bearer_admin.as_str()),
        ("x-workspace-id", "ws1"),
    ];
    for (method, path) in [
        (reqwest::Method::GET, "/v1/full-chain/dependencies"),
        (reqwest::Method::GET, "/v1/full-chain/status"),
        (reqwest::Method::GET, "/v1/full-chain/services"),
        (reqwest::Method::POST, "/v1/full-chain/stop"),
        (reqwest::Method::GET, "/v1/full-chain/logs?service=gateway"),
        (
            reqwest::Method::GET,
            "/v1/full-chain/logs/stream?service=gateway",
        ),
        (reqwest::Method::POST, "/v1/full-chain/start"),
        (reqwest::Method::POST, "/v1/full-chain/restart"),
    ] {
        let body = if method == reqwest::Method::POST {
            Some(json!({"restart": true}))
        } else {
            None
        };
        let (s, _, _) = call(&client, &base, method, path, &admin_hdrs, body).await;
        assert_eq!(s, 403, "path {path}");
    }

    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ENABLED", "1") };
    unsafe {
        std::env::set_var(
            "FULL_CHAIN_CONTROL_ALLOWED_ACTIONS",
            "status,services,logs,logs_stream",
        )
    };
    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::POST,
        "/v1/full-chain/start",
        &admin_hdrs,
        Some(json!({"restart": true})),
    )
    .await;
    assert_eq!(s, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["detail"],
        "action not allowed"
    );

    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &admin_hdrs,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["status"],
        "success"
    );

    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/services",
        &admin_hdrs,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["data"]["services"],
        json!(["memory_service", "gateway", "distill_worker"])
    );

    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ALLOWED_TENANTS", "other_tenant") };
    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &admin_hdrs,
        None,
    )
    .await;
    assert_eq!(s, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["detail"],
        "tenant not allowed"
    );
    unsafe { std::env::remove_var("FULL_CHAIN_CONTROL_ALLOWED_TENANTS") };

    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES", "other_ws") };
    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/status",
        &admin_hdrs,
        None,
    )
    .await;
    assert_eq!(s, 403);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["detail"],
        "workspace not allowed"
    );
    unsafe { std::env::remove_var("FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES") };

    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ALLOWED_ACTIONS", "start,restart") };
    let (s, _, _) = call(
        &client,
        &base,
        reqwest::Method::POST,
        "/v1/full-chain/start",
        &admin_hdrs,
        Some(json!({"memory_port": 1, "gateway_port": 2, "require_dependencies_healthy": false})),
    )
    .await;
    assert_eq!(s, 400);

    let (s, _, b) = call(&client, &base, reqwest::Method::GET, "/healthz", &[], None).await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap(),
        json!({"ok": true})
    );
    clear_fc_env();
}

#[tokio::test]
async fn scoped_logs_tail_and_sse_stream() {
    let _guard = env_lock().lock().await;
    clear_fc_env();
    let tmp = TempDir::new();
    let secret = "fc-log-secret";
    let logs_dir = tmp.path().join("logs/full_chain/t_admin__ws_ws1");
    std::fs::create_dir_all(&logs_dir).unwrap();
    std::fs::write(logs_dir.join("gateway.log"), "a\nb\nc\n").unwrap();

    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ENABLED", "1") };
    unsafe { std::env::set_var("FULL_CHAIN_CONTROL_ALLOWED_ACTIONS", "logs,logs_stream") };

    let (base, _h) = spawn_server(tmp.path(), secret).await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let token = make_jwt(secret, "platform_admin", "admin");
    let bearer = format!("Bearer {token}");
    let hdr_refs: Vec<(&str, &str)> = vec![
        ("authorization", bearer.as_str()),
        ("x-workspace-id", "ws1"),
    ];

    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/logs?service=gateway&tail=2",
        &hdr_refs,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["data"]["logs"],
        json!(["b", "c"])
    );

    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/logs?service=gateway&tail=0",
        &hdr_refs,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["data"]["logs"],
        json!(["c"])
    );

    // max_events=1: Python `if emitted >= max_events: return` fires before sleep -> fast return of "b" only.
    let start = std::time::Instant::now();
    let (s, hdr_map, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/logs/stream?service=gateway&tail=2&interval_s=5.0&max_events=1",
        &hdr_refs,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "SSE must not sleep after reaching max_events"
    );
    assert!(hdr_map[reqwest::header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .contains("text/event-stream"));
    let raw = String::from_utf8_lossy(&b);
    assert!(raw.contains("data: b"), "got: {raw}");
    assert!(!raw.contains("data: c"), "got: {raw}");
    assert!(!raw.contains("data: a"), "got: {raw}");

    // tail=2, max_events=2, interval_s=0.2: sleeps once between "b" and "c".
    let start = std::time::Instant::now();
    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/logs/stream?service=gateway&tail=2&interval_s=0.2&max_events=2",
        &hdr_refs,
        None,
    )
    .await;
    assert_eq!(s, 200);
    assert!(start.elapsed() >= Duration::from_millis(180));
    assert!(start.elapsed() < Duration::from_secs(2));
    let raw = String::from_utf8_lossy(&b);
    assert!(
        raw.contains("data: b") && raw.contains("data: c"),
        "got: {raw}"
    );

    let (s, _, b) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/logs?service=nonexistent_xyz",
        &hdr_refs,
        None,
    )
    .await;
    assert_eq!(s, 404);
    assert_eq!(
        serde_json::from_slice::<Value>(&b).unwrap()["detail"],
        "log not found"
    );

    let hdr2 = [
        ("authorization", bearer.as_str()),
        ("x-workspace-id", "ws2"),
    ];
    let (s, _, _) = call(
        &client,
        &base,
        reqwest::Method::GET,
        "/v1/full-chain/logs?service=gateway",
        &hdr2,
        None,
    )
    .await;
    assert_eq!(s, 404);

    clear_fc_env();
}

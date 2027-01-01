use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

fn amf_bin() -> &'static str {
    env!("CARGO_BIN_EXE_amf")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct ServerProc {
    child: Child,
    base_url: String,
    _tmp: tempfile::TempDir,
    log_path: PathBuf,
}

impl Drop for ServerProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_server(
    extra_args: &[&str],
    envs: &[(&str, &str)],
    setup: Option<&dyn Fn(&Path) -> String>,
) -> ServerProc {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().join("cwd");
    std::fs::create_dir_all(cwd.join(".runtime")).unwrap();
    let root = tmp.path().join("workspaces");
    std::fs::create_dir_all(&root).unwrap();
    let log_path = tmp.path().join("server.log");
    let mut cmd = Command::new(amf_bin());
    cmd.arg("serve")
        .args(extra_args)
        .current_dir(&cwd)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", tmp.path())
        .env("AGENT_MEMORY_FILE_ROOT", &root)
        .env("PORTAL_AUTH_DB", cwd.join(".runtime/portal_auth.db"))
        .env("PORTAL_AUTH_DB_PATH", cwd.join(".runtime/portal_auth.db"))
        .env("USAGE_DB", cwd.join(".runtime/usage.db"))
        .env("AUTH_JWT_SECRET", "cli-test-jwt-secret-0123456789abcdef")
        .env("AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV", "0")
        .env("AGENT_MEMORY_VECTOR_ENABLED", "0")
        .env("CONTEXT_PLANNER_ENABLED", "0")
        .env("MEMORY_DISTILL_ENABLED", "0")
        .env("RUST_LOG", "info")
        .stdout(Stdio::from(std::fs::File::create(&log_path).unwrap()))
        .stderr(Stdio::from(
            std::fs::OpenOptions::new()
                .append(true)
                .open(&log_path)
                .unwrap(),
        ));
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(cb) = setup {
        cb(&cwd);
    }
    let child = cmd.spawn().expect("spawn amf serve");
    let port = extra_args
        .windows(2)
        .find(|w| w[0] == "--port")
        .map(|w| w[1].parse::<u16>().unwrap())
        .or_else(|| {
            envs.iter()
                .find(|(k, _)| *k == "AMF_PORT")
                .map(|(_, v)| v.parse().unwrap())
        })
        .or_else(|| {
            envs.iter()
                .find(|(k, _)| *k == "MEMORY_SERVICE_PORT")
                .map(|(_, v)| v.parse().unwrap())
        })
        .unwrap_or(8001);
    let base_url = format!("http://127.0.0.1:{port}");
    ServerProc {
        child,
        base_url,
        _tmp: tmp,
        log_path,
    }
}

fn http_get(base: &str, path: &str, headers: &[(&str, &str)]) -> (u16, String) {
    block_on_http(base, path, headers, None)
}

fn http_post(base: &str, path: &str, headers: &[(&str, &str)], body: &Value) -> (u16, String) {
    block_on_http(base, path, headers, Some(body))
}

fn block_on_http(
    base: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&Value>,
) -> (u16, String) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async {
        let url = format!("{base}{path}");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        // Retry ONLY transient transport/connect errors right after server startup;
        // any received HTTP response (2xx/4xx/5xx) is returned immediately so exact
        // status assertions never get retried away. Total retry budget: 5 seconds.
        let retry_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut req = match body {
                Some(b) => client.post(&url).json(b),
                None => client.get(&url),
            };
            for (k, v) in headers {
                req = req.header(*k, *v);
            }
            match req.send().await {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let text = resp.text().await.unwrap_or_default();
                    return (status, text);
                }
                Err(e)
                    if (e.is_connect() || e.is_timeout())
                        && tokio::time::Instant::now() < retry_deadline =>
                {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => panic!("http request after retries ({url}): {e}"),
            }
        }
    })
}

fn wait_listening(proc: &mut ServerProc) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(code) = proc.child.try_wait().unwrap() {
            let logs = std::fs::read_to_string(&proc.log_path).unwrap_or_default();
            panic!("server exited early ({code}):\n{logs}");
        }
        if std::net::TcpStream::connect_timeout(
            &proc.base_url.trim_start_matches("http://").parse().unwrap(),
            Duration::from_millis(200),
        )
        .is_ok()
        {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let logs = std::fs::read_to_string(&proc.log_path).unwrap_or_default();
    panic!("server did not listen on {}:\n{logs}", proc.base_url);
}

#[test]
fn help_lists_full_chain_subcommands_and_role_flag() {
    let out = Command::new(amf_bin()).arg("--help").output().unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for cmd in [
        "full-chain-status",
        "full-chain-stop",
        "full-chain-logs",
        "full-chain-logs-stream",
        "full-chain-deps",
        "full-chain-services",
        "full-chain-start",
    ] {
        assert!(
            stdout.contains(cmd),
            "missing {cmd} in amf --help:\n{stdout}"
        );
    }
    let out = Command::new(amf_bin())
        .args(["serve", "--help"])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("--role"), "{stdout}");
    assert!(stdout.contains("--upstream-url"), "{stdout}");
}

#[test]
fn role_memory_exposes_memory_routes_but_not_gateway_routes() {
    let port = free_port().to_string();
    let mut proc = spawn_server(
        &["--host", "127.0.0.1", "--port", &port, "--role", "memory"],
        &[("MEMORY_SERVICE_API_KEY", "role-mem-key")],
        None,
    );
    wait_listening(&mut proc);
    let key_hdr = [("x-agent-memory-service-key", "role-mem-key")];
    let (st, body) = http_get(&proc.base_url, "/health", &key_hdr);
    assert_eq!(st, 200, "health failed: {body}");
    let (st, body) = http_get(&proc.base_url, "/v1/memory/status", &key_hdr);
    assert_eq!(st, 200, "status failed: {body}");
    assert_eq!(
        http_get(&proc.base_url, "/v1/agents", &[]).0,
        404,
        "/v1/agents must be 404 on --role memory"
    );
    assert_eq!(
        http_get(&proc.base_url, "/portal/v1/me", &[]).0,
        404,
        "/portal/v1/me must be 404 on --role memory"
    );
    assert_eq!(
        http_post(
            &proc.base_url,
            "/v1/chat",
            &[],
            &json!({"messages": [{"role": "user", "content": "hi"}]}),
        )
        .0,
        404
    );
    // Without gateway route flags set, pure role still has local memory writes working.
    let (st, body) = http_post(
        &proc.base_url,
        "/v1/memory/write",
        &key_hdr,
        &json!({
            "tenant_id": "t_role", "workspace_id": "ws_role",
            "tier": "semantic", "scope": "project", "content": "memory role local write ok"
        }),
    );
    assert_eq!(st, 200, "write failed: {body}");
}

#[test]
fn role_gateway_keeps_gateway_routers_and_upstream_proxy() {
    // Spin up a tiny mock upstream memory HTTP server to verify AMF_GATEWAY_UPSTREAM works under --role gateway.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    std::thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_err() || line.is_empty() {
                        continue;
                    }
                    let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                    let mut cl = 0usize;
                    loop {
                        let mut hl = String::new();
                        if reader.read_line(&mut hl).is_err() || hl == "\r\n" || hl.is_empty() {
                            break;
                        }
                        if let Some(v) = hl.to_ascii_lowercase().strip_prefix("content-length:") {
                            cl = v.trim().parse().unwrap_or(0);
                        }
                    }
                    let mut buf = vec![0u8; cl];
                    let _ = reader.read_exact(&mut buf);
                    let body = if path == "/v1/memory/write" {
                        r#"{"status":"success","data":{"entry_id":"up1","path":"memory/2027-01-01.md","created_at":"2027-01-01T00:00:00+00:00","line_start":1}}"#
                    } else {
                        r#"{"status":"healthy"}"#
                    };
                    write_http_json(&mut stream, body);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    struct StopOnDrop(Arc<AtomicBool>);
    impl Drop for StopOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }
    let _stop = StopOnDrop(stop);
    let upstream_base = format!("http://{upstream_addr}");

    let port = free_port().to_string();
    let mut proc = spawn_server(
        &["--host", "127.0.0.1", "--port", &port, "--role", "gateway"],
        &[
            ("MEMORY_SERVICE_API_KEY", "gw-role-key"),
            ("AMF_GATEWAY_UPSTREAM", &upstream_base),
        ],
        None,
    );
    wait_listening(&mut proc);
    // Gateway routers are mounted (401/400/200, not 404).
    assert_ne!(
        http_get(&proc.base_url, "/portal/v1/me", &[]).0,
        404,
        "/portal/v1/me must be mounted under --role gateway"
    );
    assert_ne!(
        http_get(&proc.base_url, "/v1/agents", &[]).0,
        404,
        "/v1/agents must be mounted under --role gateway"
    );
    assert_eq!(http_get(&proc.base_url, "/healthz", &[]).0, 200);
    // Memory write is proxied to AMF_GATEWAY_UPSTREAM.
    let (st, body) = http_post(
        &proc.base_url,
        "/v1/memory/write",
        &[("x-agent-memory-service-key", "gw-role-key")],
        &json!({
            "tenant_id": "t_gw", "workspace_id": "ws_gw",
            "tier": "semantic", "scope": "project", "content": "proxied write"
        }),
    );
    assert_eq!(st, 200, "gateway upstream write failed: {body}");
    assert!(
        body.contains("up1"),
        "expected proxied upstream response: {body}"
    );
}

#[test]
fn dotenv_path_and_default_dotenv_load_without_overriding_process_env() {
    // 1. DOTENV_PATH explicit file supplies port and service key.
    let port = free_port();
    let dotenv_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(
        dotenv_file.path(),
        format!("AMF_PORT={port}\nMEMORY_SERVICE_API_KEY=dotenv-secret-key\nLOG_LEVEL=WARNING\n"),
    )
    .unwrap();
    let mut proc = spawn_server(
        &["--host", "127.0.0.1"],
        &[
            ("DOTENV_PATH", dotenv_file.path().to_str().unwrap()),
            ("MEMORY_SERVICE_API_KEY", "process-override-key"),
        ],
        None,
    );
    // Fix base_url port since AMF_PORT came from dotenv.
    proc.base_url = format!("http://127.0.0.1:{port}");
    wait_listening(&mut proc);
    // Process env must NOT be overridden by dotenv.
    let (st, _) = http_get(
        &proc.base_url,
        "/v1/memory/status",
        &[("x-agent-memory-service-key", "dotenv-secret-key")],
    );
    assert_eq!(st, 401, "process env must take precedence over dotenv");
    let (st, _) = http_get(
        &proc.base_url,
        "/v1/memory/status",
        &[("x-agent-memory-service-key", "process-override-key")],
    );
    assert_eq!(st, 200);
    drop(proc);

    // 2. Default `.env` in cwd is loaded when DOTENV_PATH unset.
    let port2 = free_port();
    let mut proc2 = spawn_server(
        &["--host", "127.0.0.1"],
        &[],
        Some(&|cwd: &Path| {
            std::fs::write(
                cwd.join(".env"),
                format!("MEMORY_SERVICE_PORT={port2}\nAGENT_MEMORY_SERVICE_API_KEY=default-dotenv-key\n"),
            )
            .unwrap();
            String::new()
        }),
    );
    proc2.base_url = format!("http://127.0.0.1:{port2}");
    wait_listening(&mut proc2);
    assert_eq!(
        http_get(
            &proc2.base_url,
            "/v1/memory/status",
            &[("x-agent-memory-service-key", "default-dotenv-key")],
        )
        .0,
        200
    );
}

#[test]
fn memory_service_port_and_host_fallbacks_and_amf_precedence() {
    let ms_port = free_port();
    let mut proc = spawn_server(
        &["--host", "127.0.0.1"],
        &[
            ("MEMORY_SERVICE_PORT", &ms_port.to_string()),
            ("MEMORY_SERVICE_API_KEY", "ms-port-key"),
        ],
        None,
    );
    proc.base_url = format!("http://127.0.0.1:{ms_port}");
    wait_listening(&mut proc);
    assert_eq!(
        http_get(
            &proc.base_url,
            "/v1/memory/status",
            &[("x-agent-memory-service-key", "ms-port-key")],
        )
        .0,
        200
    );
    drop(proc);

    // AMF_PORT takes precedence over MEMORY_SERVICE_PORT.
    let amf_port = free_port();
    let other_ms_port = free_port();
    let mut proc2 = spawn_server(
        &["--host", "127.0.0.1"],
        &[
            ("AMF_PORT", &amf_port.to_string()),
            ("MEMORY_SERVICE_PORT", &other_ms_port.to_string()),
            ("MEMORY_SERVICE_API_KEY", "port-precedence-key"),
        ],
        None,
    );
    proc2.base_url = format!("http://127.0.0.1:{amf_port}");
    wait_listening(&mut proc2);
    assert_eq!(
        http_get(
            &proc2.base_url,
            "/v1/memory/status",
            &[("x-agent-memory-service-key", "port-precedence-key")],
        )
        .0,
        200
    );
    assert!(TcpListener::bind(("127.0.0.1", other_ms_port)).is_ok());
}

#[test]
fn explicit_unauth_local_dev_opt_in_and_memory_service_url_not_upstream() {
    // 1a. Without explicit opt-in, missing service key is NOT silently unauthenticated (500).
    let port0 = free_port().to_string();
    let mut closed_srv = spawn_server(
        &[
            "--host",
            "127.0.0.1",
            "--port",
            &port0,
            "--auth-mode",
            "service",
        ],
        &[("APP_ENV", "development")],
        None,
    );
    wait_listening(&mut closed_srv);
    let (st0, body0) = http_get(
        &closed_srv.base_url,
        "/v1/memory/status",
        &[("x-agent-memory-service-key", "unconfigured-key")],
    );
    assert_eq!(
        st0, 500,
        "missing key without opt-in must return 500: {body0}"
    );
    assert!(body0.contains("AGENT_MEMORY_SERVICE_API_KEY"), "{body0}");
    drop(closed_srv);

    // 1b. Explicit opt-in + non-production passes allow_unauth_local_dev=true to ApiConfig
    // (avoiding the 500 "must be configured" error; principal fallback itself is amf-api's concern).
    let port = free_port().to_string();
    let mut open_srv = spawn_server(
        &["--host", "127.0.0.1", "--port", &port],
        &[
            (
                "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
                "yes",
            ),
            ("APP_ENV", "development"),
        ],
        None,
    );
    wait_listening(&mut open_srv);
    let (st_open, body_open) = http_get(
        &open_srv.base_url,
        "/v1/memory/status",
        &[("x-agent-memory-service-key", "unconfigured-key")],
    );
    assert_ne!(
        st_open, 500,
        "explicit local dev opt-in must not trigger 500 missing-key error: {body_open}"
    );
    drop(open_srv);

    // 2. MEMORY_SERVICE_URL must NOT turn on HTTP upstream proxy (only AMF_GATEWAY_UPSTREAM does).
    let port2 = free_port().to_string();
    let dead_port = free_port();
    let mut srv = spawn_server(
        &["--host", "127.0.0.1", "--port", &port2],
        &[
            ("MEMORY_SERVICE_API_KEY", "no-self-proxy-key"),
            (
                "MEMORY_SERVICE_URL",
                &format!("http://127.0.0.1:{dead_port}"),
            ),
        ],
        None,
    );
    wait_listening(&mut srv);
    let (st, body) = http_post(
        &srv.base_url,
        "/v1/memory/write",
        &[("x-agent-memory-service-key", "no-self-proxy-key")],
        &json!({
            "tenant_id": "t_local", "workspace_id": "ws_local",
            "tier": "semantic", "scope": "project", "content": "local write despite MEMORY_SERVICE_URL"
        }),
    );
    assert_eq!(
        st, 200,
        "MEMORY_SERVICE_URL must not proxy memory writes: {body}"
    );
    drop(srv);

    // 3. Self-pointing AMF_GATEWAY_UPSTREAM is disabled by post-bind self-proxy guard (no recursion).
    let port3 = free_port();
    let self_url = format!("http://127.0.0.1:{port3}");
    let mut srv3 = spawn_server(
        &[
            "--host",
            "127.0.0.1",
            "--port",
            &port3.to_string(),
            "--upstream-url",
            &self_url,
        ],
        &[("MEMORY_SERVICE_API_KEY", "self-guard-key")],
        None,
    );
    srv3.base_url = self_url;
    wait_listening(&mut srv3);
    let (st, body) = http_post(
        &srv3.base_url,
        "/v1/memory/write",
        &[("x-agent-memory-service-key", "self-guard-key")],
        &json!({
            "tenant_id": "t_guard", "workspace_id": "ws_guard",
            "tier": "semantic", "scope": "project", "content": "self proxy guard works"
        }),
    );
    assert_eq!(st, 200, "self upstream guard failed: {body}");
}

type RecordedHttpReq = (String, String, BTreeMap<String, String>, Value);

#[derive(Clone)]
struct FakeFcHttp {
    requests: Arc<Mutex<Vec<RecordedHttpReq>>>,
    stop: Arc<AtomicBool>,
}

fn spawn_fake_fc_server() -> (String, FakeFcHttp) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let reqs_clone = requests.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_clone = stop.clone();
    std::thread::spawn(move || {
        while !stop_clone.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).ok();
                    stream.set_read_timeout(Some(Duration::from_secs(2))).ok();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    if reader.read_line(&mut first).is_err() || first.is_empty() {
                        continue;
                    }
                    let mut parts = first.split_whitespace();
                    let method = parts.next().unwrap_or("").to_string();
                    let target = parts.next().unwrap_or("").to_string();
                    let mut headers = BTreeMap::new();
                    let mut content_len = 0usize;
                    loop {
                        let mut hl = String::new();
                        if reader.read_line(&mut hl).is_err() || hl == "\r\n" || hl.is_empty() {
                            break;
                        }
                        if let Some((k, v)) = hl.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                            headers.insert(k.trim().to_lowercase(), v.trim().to_string());
                        }
                    }
                    let mut body = vec![0u8; content_len];
                    let _ = reader.read_exact(&mut body);
                    let body_val: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                    let path_only = target.split('?').next().unwrap_or("").to_string();
                    reqs_clone.lock().unwrap().push((
                        method.clone(),
                        target.clone(),
                        headers.clone(),
                        body_val,
                    ));
                    if path_only == "/fail"
                        || headers.get("x-api-key").map(String::as_str) == Some("bad-key")
                    {
                        let b = r#"{"detail":"forbidden"}"#;
                        let resp = format!(
                            "HTTP/1.1 403 Forbidden\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            b.len(),
                            b
                        );
                        let _ = stream.write_all(resp.as_bytes());
                        continue;
                    }
                    match path_only.as_str() {
                        "/v1/full-chain/status" => {
                            let b = r#"{"status":"success","data":{"gateway":{"pid":1,"log_path":"/tmp/log"}}}"#;
                            write_http_json(&mut stream, b);
                        }
                        "/v1/full-chain/stop" => {
                            write_http_json(&mut stream, r#"{"status":"success"}"#);
                        }
                        "/v1/full-chain/logs" => {
                            let b = r#"{"status":"success","data":{"service":"gateway","logs":["line-a","line-b"]}}"#;
                            write_http_json(&mut stream, b);
                        }
                        "/v1/full-chain/logs/stream" => {
                            // Send 5 frames; client with --max-events 2 must exit after 2.
                            let payload =
                                "data: ev1\n\ndata: ev2\n\ndata: ev3\n\ndata: ev4\n\ndata: ev5\n\n";
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                payload.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(payload.as_bytes());
                        }
                        "/v1/full-chain/dependencies" => {
                            write_http_json(
                                &mut stream,
                                r#"{"status":"success","data":{"redis":{"ok":true},"memory":{"ok":false,"detail":"down"}}}"#,
                            );
                        }
                        "/v1/full-chain/services" => {
                            write_http_json(
                                &mut stream,
                                r#"{"status":"success","data":{"services":["memory_service","gateway","distill_worker"]}}"#,
                            );
                        }
                        "/v1/full-chain/start" => {
                            write_http_json(
                                &mut stream,
                                r#"{"status":"success","data":{"memory_service":{"pid":42,"log_path":"/tmp/m.log"}}}"#,
                            );
                        }
                        _ => {
                            write_http_json(&mut stream, r#"{"detail":"not found"}"#);
                        }
                    }
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });
    let fake = FakeFcHttp { requests, stop };
    (format!("http://{addr}"), fake)
}

fn write_http_json(stream: &mut std::net::TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
}

impl Drop for FakeFcHttp {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

fn run_amf_cli(args: &[&str], cwd: &Path, extra_env: &[(&str, &str)]) -> std::process::Output {
    let mut cmd = Command::new(amf_bin());
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run amf cli")
}

#[test]
fn full_chain_cli_remote_matches_python_output_and_http_calls() {
    let (base, fake) = spawn_fake_fc_server();
    let tmp = tempfile::tempdir().unwrap();

    // Flags after subcommand.
    let out = run_amf_cli(
        &[
            "full-chain-status",
            "--gateway-url",
            &base,
            "--api-key",
            "secret-key",
            "--auth-token",
            "tok-abc",
            "--workspace-id",
            "ws-7",
        ],
        tmp.path(),
        &[],
    );
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "gateway\tpid=1\tlog=/tmp/log\n"
    );

    // Flags before subcommand + env fallback.
    let out2 = run_amf_cli(
        &["--gateway-url", &base, "full-chain-status"],
        tmp.path(),
        &[
            ("AGENT_GATEWAY_API_KEY", "env-key"),
            ("AGENT_GATEWAY_WORKSPACE_ID", "ws-env"),
        ],
    );
    assert!(out2.status.success());

    let out3 = run_amf_cli(
        &["full-chain-stop", "--gateway-url", &base],
        tmp.path(),
        &[],
    );
    assert!(out3.status.success());
    assert_eq!(String::from_utf8_lossy(&out3.stdout), "stopped\n");

    let out4 = run_amf_cli(
        &[
            "full-chain-logs",
            "gateway",
            "--tail",
            "2",
            "--gateway-url",
            &base,
        ],
        tmp.path(),
        &[],
    );
    assert!(
        out4.status.success(),
        "{}",
        String::from_utf8_lossy(&out4.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out4.stdout), "line-a\nline-b\n");

    let out5 = run_amf_cli(
        &[
            "full-chain-logs-stream",
            "gateway",
            "--max-events",
            "2",
            "--tail",
            "5",
            "--interval-s",
            "0.1",
            "--gateway-url",
            &base,
        ],
        tmp.path(),
        &[],
    );
    assert!(out5.status.success());
    assert_eq!(String::from_utf8_lossy(&out5.stdout), "ev1\nev2\n");

    let out6 = run_amf_cli(
        &["full-chain-deps", "--gateway-url", &base],
        tmp.path(),
        &[],
    );
    assert!(out6.status.success());
    let deps_out = String::from_utf8_lossy(&out6.stdout);
    assert!(deps_out.contains("redis\tok=true"));
    assert!(deps_out.contains("memory\tok=false (down)"));

    let out7 = run_amf_cli(
        &["full-chain-services", "--gateway-url", &base],
        tmp.path(),
        &[],
    );
    assert!(out7.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out7.stdout),
        "memory_service\ngateway\ndistill_worker\n"
    );

    let out8 = run_amf_cli(
        &[
            "full-chain-start",
            "--memory-port",
            "8101",
            "--gateway-port",
            "8180",
            "--memory-url",
            "http://127.0.0.1:8101",
            "--start-distill-worker",
            "--verbose",
            "--restart",
            "--no-deps",
            "--gateway-url",
            &base,
        ],
        tmp.path(),
        &[],
    );
    assert!(out8.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out8.stdout),
        "memory_service\tpid=42\tlog=/tmp/m.log\n"
    );

    let reqs = fake.requests.lock().unwrap();
    assert_eq!(
        reqs[0].2.get("x-api-key").map(String::as_str),
        Some("secret-key")
    );
    assert_eq!(
        reqs[0].2.get("authorization").map(String::as_str),
        Some("Bearer tok-abc")
    );
    assert_eq!(
        reqs[0].2.get("x-workspace-id").map(String::as_str),
        Some("ws-7")
    );
    assert_eq!(
        reqs[1].2.get("x-api-key").map(String::as_str),
        Some("env-key")
    );
    assert!(reqs[3].1.contains("service=gateway") && reqs[3].1.contains("tail=2"));
    assert!(reqs[4].1.contains("max_events=2") && reqs[4].1.contains("interval_s=0.1"));
    assert_eq!(reqs[7].0, "POST");
    assert_eq!(
        reqs[7].3,
        json!({
            "memory_port": 8101,
            "gateway_port": 8180,
            "memory_url": "http://127.0.0.1:8101",
            "start_distill_worker": true,
            "verbose": true,
            "restart": true,
            "require_dependencies_healthy": false,
        })
    );
    drop(reqs);

    // Non-2xx -> non-zero exit and no leaked credentials on stderr.
    let bad = run_amf_cli(
        &[
            "full-chain-status",
            "--gateway-url",
            &base,
            "--api-key",
            "bad-key",
        ],
        tmp.path(),
        &[],
    );
    assert!(!bad.status.success());
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("403"));
    assert!(!stderr.contains("bad-key"));
}

#[test]
fn full_chain_cli_local_reads_pid_and_log_files() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path();

    let out = run_amf_cli(&["full-chain-status", "--local"], cwd, &[]);
    assert!(out.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "no running services\n"
    );

    std::fs::create_dir_all(cwd.join("logs/full_chain")).unwrap();
    std::fs::write(cwd.join("logs/full_chain/gateway.log"), "one\ntwo\nthree\n").unwrap();
    let out2 = run_amf_cli(
        &["full-chain-logs", "gateway", "--local", "--tail", "2"],
        cwd,
        &[],
    );
    assert!(out2.status.success());
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "two\nthree\n");

    let out3 = run_amf_cli(&["full-chain-services", "--local"], cwd, &[]);
    assert!(out3.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out3.stdout),
        "memory_service\ngateway\ndistill_worker\n"
    );

    // Live local child PID is reported by --local status and terminated by --local stop.
    let mut child = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn sleep");
    std::fs::create_dir_all(cwd.join(".runtime/full_chain")).unwrap();
    std::fs::write(
        cwd.join(".runtime/full_chain/gateway.pid"),
        child.id().to_string(),
    )
    .unwrap();
    let out4 = run_amf_cli(&["full-chain-status", "--local"], cwd, &[]);
    assert!(out4.status.success());
    assert!(String::from_utf8_lossy(&out4.stdout).contains(&format!("gateway\tpid={}", child.id())));

    let out5 = run_amf_cli(&["full-chain-stop", "--local"], cwd, &[]);
    assert!(out5.status.success());
    assert_eq!(String::from_utf8_lossy(&out5.stdout), "stopped\n");
    let _ = child.wait();
}

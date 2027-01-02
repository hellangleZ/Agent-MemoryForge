use axum::{extract::State, http::StatusCode, routing::any, Json, Router};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
};

#[derive(Debug, Clone)]
struct Recorded {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Value,
}

struct MockState {
    records: Mutex<Vec<Recorded>>,
}

async fn mock_gateway(
    State(state): State<Arc<MockState>>,
    req: axum::extract::Request,
) -> impl axum::response::IntoResponse {
    let method = req.method().to_string();
    let path = req.uri().path().to_string();
    let headers: HashMap<String, String> = req
        .headers()
        .iter()
        .map(|(k, v)| {
            (
                k.as_str().to_lowercase(),
                v.to_str().unwrap_or("").to_string(),
            )
        })
        .collect();
    let bytes = axum::body::to_bytes(req.into_body(), 1 << 20)
        .await
        .unwrap_or_default();
    let body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    state.records.lock().unwrap().push(Recorded {
        method: method.clone(),
        path: path.clone(),
        headers,
        body: body.clone(),
    });

    if path == "/v1/memory/write"
        && body.get("content").and_then(Value::as_str) == Some("FAIL_UPSTREAM")
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({"detail": [{"loc": ["body", "content"], "msg": "rejected upstream", "type": "value_error"}], "code": "invalid_memory"})),
        )
            .into_response_with_json();
    }
    if path == "/v1/memory/context" && body.get("query") == Some(&json!("theme")) {
        return (
            StatusCode::OK,
            Json(json!({
                "status": "success",
                "data": {
                    "messages": [{"role": "system", "content": "You like dark mode."}],
                    "content": "You like dark mode.",
                    "backend_calls": 2,
                    "prefix_stable": true,
                    "prompt_chars": 21,
                    "degraded": false
                }
            })),
        )
            .into_response_with_json();
    }
    (
        StatusCode::OK,
        axum::Json(
            json!({"status": "success", "data": {"path": path, "method": method, "echo": body}}),
        ),
    )
        .into_response_with_json()
}

trait IntoJsonResp {
    fn into_response_with_json(self) -> axum::response::Response;
}

impl<T: serde::Serialize> IntoJsonResp for (StatusCode, Json<T>) {
    fn into_response_with_json(self) -> axum::response::Response {
        axum::response::IntoResponse::into_response(self)
    }
}

async fn spawn_mock_gateway() -> (String, Arc<MockState>) {
    let state = Arc::new(MockState {
        records: Mutex::new(Vec::new()),
    });
    let app = Router::new()
        .route("/v1/memory/{*rest}", any(mock_gateway))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

struct McpProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpProcess {
    async fn spawn(gateway_url: &str, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_amf"));
        cmd.arg("mcp")
            .arg("--gateway-url")
            .arg(gateway_url)
            .env_clear()
            .env("PATH", std::env::var("PATH").unwrap_or_default())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn amf mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        }
    }

    async fn send_raw(&mut self, line: &str) {
        self.stdin.write_all(line.as_bytes()).await.unwrap();
        self.stdin.write_all(b"\n").await.unwrap();
        self.stdin.flush().await.unwrap();
    }

    async fn request(&mut self, method: &str, params: Option<Value>) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.send_raw(&msg.to_string()).await;
        let mut line = String::new();
        let read = tokio::time::timeout(Duration::from_secs(10), self.stdout.read_line(&mut line))
            .await
            .expect("timed out waiting for MCP response")
            .expect("stdout read error");
        assert!(read > 0, "MCP server closed stdout unexpectedly");
        let reply: Value = serde_json::from_str(line.trim()).expect("valid JSON-RPC reply");
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], id);
        reply
    }

    async fn call_tool(&mut self, name: &str, arguments: Value) -> Value {
        let reply = self
            .request(
                "tools/call",
                Some(json!({"name": name, "arguments": arguments})),
            )
            .await;
        assert!(
            reply.get("error").is_none(),
            "unexpected rpc error: {reply}"
        );
        reply["result"].clone()
    }

    async fn close(mut self) {
        drop(self.stdin);
        let status = tokio::time::timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("child did not exit after stdin EOF")
            .unwrap();
        assert!(status.success(), "amf mcp exited with {status}");
    }
}

fn tool_text_json(result: &Value) -> Value {
    assert_eq!(
        result["isError"],
        Value::Bool(false),
        "tool failed: {result}"
    );
    serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
}

#[tokio::test]
async fn stdio_initialize_ping_tools_list_and_all_eight_tools_with_service_key_and_env_injection() {
    let (gateway, mock) = spawn_mock_gateway().await;
    let mut mcp = McpProcess::spawn(
        &gateway,
        &[
            ("MEMORY_SERVICE_API_KEY", "test-service-secret"),
            ("MEMORY_CONVERSATION_ID", "conv-env-1"),
            ("MEMORY_USER_ID", "user-env-1"),
            ("MEMORY_WORKSPACE_ID", "ws-env-1"),
        ],
    )
    .await;

    let init = mcp
        .request(
            "initialize",
            Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "test-client", "version": "0.1"}
            })),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
    assert_eq!(init["result"]["serverInfo"]["name"], "amf-memory");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let pong = mcp.request("ping", None).await;
    assert_eq!(pong["result"], json!({}));

    // Initialized notification produces no reply.
    mcp.send_raw(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}).to_string())
        .await;

    let list = mcp.request("tools/list", None).await;
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        vec![
            "memory_context",
            "memory_write",
            "memory_search",
            "memory_read",
            "memory_get",
            "memory_delete",
            "memory_stats",
            "memory_status",
        ]
    );
    let write_schema = &tools[1]["inputSchema"]["properties"];
    assert_eq!(
        write_schema["tier"]["enum"],
        json!(["preferences", "semantic", "stm"])
    );
    assert_eq!(
        tools[1]["inputSchema"]["required"],
        json!(["tier", "content"])
    );

    let cases = vec![
        (
            "memory_context",
            "/v1/memory/context",
            json!({"query": "q", "max_chars": 500}),
        ),
        (
            "memory_write",
            "/v1/memory/write",
            json!({"tier": "preferences", "content": "dark mode", "scope": "user", "key": "theme", "value": {"mode": "dark"}, "metadata": {"source": "test"}}),
        ),
        (
            "memory_search",
            "/v1/memory/search",
            json!({"query": "theme", "top_k": 3, "tiers": ["preferences", "semantic"], "scopes": ["user"], "memory_kinds": ["fact"], "path_prefixes": ["mem/"]}),
        ),
        (
            "memory_read",
            "/v1/memory/read",
            json!({"tier": "stm", "conversation_id": "explicit-conv", "limit": 7, "scopes": ["user"]}),
        ),
        (
            "memory_get",
            "/v1/memory/get",
            json!({"path": "preferences/u.md", "start_line": 1, "max_lines": 20, "user_id": "explicit-user"}),
        ),
        (
            "memory_delete",
            "/v1/memory/delete",
            json!({"entry_id": "entry-123", "path": ""}),
        ),
        ("memory_stats", "/v1/memory/stats", json!({})),
        ("memory_status", "/v1/memory/status", json!({})),
    ];
    for (tool, expected_path, args) in &cases {
        let result = mcp.call_tool(tool, args.clone()).await;
        let body = tool_text_json(&result);
        assert_eq!(
            body["data"]["path"], *expected_path,
            "wrong path for {tool}"
        );
    }

    {
        let records = mock.records.lock().unwrap();
        assert_eq!(records.len(), 8);
        for r in records.iter() {
            assert_eq!(
                r.headers
                    .get("x-agent-memory-service-key")
                    .map(String::as_str),
                Some("test-service-secret")
            );
            assert_eq!(
                r.headers.get("x-workspace-id").map(String::as_str),
                Some("ws-env-1")
            );
            assert!(!r.headers.contains_key("authorization"));
            // Env identity fields are injected on POST payloads and never override explicit args.
            if r.method == "POST" {
                assert_eq!(r.body["workspace_id"], "ws-env-1");
                if r.path == "/v1/memory/read" {
                    assert_eq!(r.body["conversation_id"], "explicit-conv");
                } else {
                    assert_eq!(r.body["conversation_id"], "conv-env-1");
                }
            } else {
                assert_eq!(r.method, "GET");
            }
        }
        // Wire field names must stay exact and unrenamed.
        assert_eq!(records[2].body["path_prefixes"], json!(["mem/"]));
        assert_eq!(records[2].body["memory_kinds"], json!(["fact"]));
        assert_eq!(records[4].body["start_line"], 1);
        assert_eq!(records[4].body["max_lines"], 20);
        assert_eq!(records[0].body["user_id"], "user-env-1");
        assert_eq!(records[1].body["user_id"], "user-env-1");
        assert_eq!(records[1].body["value"], json!({"mode": "dark"}));
        assert_eq!(records[1].body["metadata"], json!({"source": "test"}));
        assert_eq!(records[3].body["limit"], 7);
        assert_eq!(records[4].body["user_id"], "explicit-user");
        assert_eq!(records[5].body["entry_id"], "entry-123");
        assert_eq!(records[5].body["path"], "");
    }

    let ctx = mcp
        .call_tool("memory_context", json!({"query": "theme"}))
        .await;
    assert_eq!(ctx["isError"], false);
    assert_eq!(
        ctx["structuredContent"],
        json!({
            "status": "success",
            "data": {
                "messages": [{"role": "system", "content": "You like dark mode."}],
                "content": "You like dark mode.",
                "backend_calls": 2,
                "prefix_stable": true,
                "prompt_chars": 21,
                "degraded": false
            }
        })
    );
    assert!(ctx["structuredContent"].get("context").is_none());
    assert_eq!(
        ctx["content"][0]["text"],
        serde_json::to_string(&ctx["structuredContent"]).unwrap()
    );

    // Unknown tool and unknown method surface cleanly.
    let bad_tool = mcp.call_tool("does_not_exist", json!({})).await;
    assert_eq!(bad_tool["isError"], true);
    let bad_method = mcp.request("resources/list", None).await;
    assert_eq!(bad_method["error"]["code"], -32601);

    // Parse error returns -32700 with null id.
    mcp.send_raw("{not json").await;
    let mut line = String::new();
    mcp.stdout.read_line(&mut line).await.unwrap();
    let parse_err: Value = serde_json::from_str(line.trim()).unwrap();
    assert_eq!(parse_err["error"]["code"], -32700);
    assert_eq!(parse_err["id"], Value::Null);

    mcp.close().await;
}

#[tokio::test]
async fn stdio_jwt_auth_validation_errors_and_upstream_json_errors() {
    let (gateway, mock) = spawn_mock_gateway().await;
    let mut mcp = McpProcess::spawn(
        &gateway,
        &[
            ("MEMORY_JWT_TOKEN", "jwt-access-token"),
            ("MEMORY_WORKSPACE_ID", "ws-jwt"),
        ],
    )
    .await;

    // Invalid tier enum and missing required fields are rejected before calling gateway.
    for args in [
        json!({"tier": "longterm", "content": "x"}),
        json!({"content": "missing tier"}),
    ] {
        let result = mcp.call_tool("memory_write", args).await;
        assert_eq!(result["isError"], true);
        assert!(result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("tier"));
    }
    let bad_tiers = mcp
        .call_tool(
            "memory_search",
            json!({"query": "q", "tiers": ["bad_tier"]}),
        )
        .await;
    assert_eq!(bad_tiers["isError"], true);
    let bad_type = mcp
        .call_tool("memory_search", json!({"query": "q", "top_k": "five"}))
        .await;
    assert_eq!(bad_type["isError"], true);
    let bad_path = mcp.call_tool("memory_get", json!({})).await;
    assert_eq!(bad_path["isError"], true);
    let non_object_args = mcp
        .request(
            "tools/call",
            Some(json!({"name": "memory_get", "arguments": [1, 2]})),
        )
        .await;
    assert_eq!(non_object_args["result"]["isError"], true);
    assert_eq!(mock.records.lock().unwrap().len(), 0);

    for bad_args in [
        json!({"entry_id": 123}),
        json!({"entry_id": "e1", "path": 1}),
    ] {
        let bad_delete = mcp.call_tool("memory_delete", bad_args.clone()).await;
        assert_eq!(bad_delete["isError"], true, "should reject {bad_args}");
    }
    for bad_args in [
        json!({"tier": "stm", "limit": "ten"}),
        json!({"tier": "stm", "limit": -1}),
    ] {
        let bad_read = mcp.call_tool("memory_read", bad_args).await;
        assert_eq!(bad_read["isError"], true);
    }
    assert_eq!(mock.records.lock().unwrap().len(), 0);

    // Upstream JSON error is faithfully preserved in tool result.
    let upstream_err = mcp
        .call_tool(
            "memory_write",
            json!({"tier": "semantic", "content": "FAIL_UPSTREAM"}),
        )
        .await;
    assert_eq!(upstream_err["isError"], true);
    assert_eq!(upstream_err["structuredContent"]["http_status"], 422);
    assert_eq!(
        upstream_err["structuredContent"]["error"]["code"],
        "invalid_memory"
    );
    let echoed_text: Value =
        serde_json::from_str(upstream_err["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(echoed_text["code"], "invalid_memory");

    // Valid call forwards Bearer token and x-workspace-id.
    mcp.call_tool("memory_search", json!({"query": "hello"}))
        .await;
    {
        let records = mock.records.lock().unwrap();
        assert_eq!(records.len(), 2);
        for r in records.iter() {
            assert_eq!(
                r.headers.get("authorization").map(String::as_str),
                Some("Bearer jwt-access-token")
            );
            assert_eq!(
                r.headers.get("x-workspace-id").map(String::as_str),
                Some("ws-jwt")
            );
            assert!(!r.headers.contains_key("x-agent-memory-service-key"));
        }
    }

    mcp.close().await;
}

#[tokio::test]
async fn streamable_http_shares_tool_handler_and_schemas() {
    use amf_server::{streamable_http_router, McpCredentials, McpIdentity, McpServer};

    let (gateway, mock) = spawn_mock_gateway().await;
    let server = Arc::new(
        McpServer::with_identity_and_credentials(
            gateway,
            McpIdentity {
                conversation_id: Some("http-conv".into()),
                user_id: Some("http-user".into()),
                workspace_id: Some("http-ws".into()),
                tenant_id: None,
            },
            McpCredentials {
                service_key: Some("http-svc-key".into()),
                jwt: None,
                workspace_id: Some("http-ws".into()),
            },
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, streamable_http_router(server))
            .await
            .unwrap();
    });

    let client = reqwest::Client::new();
    let unauth = client
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        unauth.status(),
        401,
        "unauthenticated /mcp must be rejected"
    );
    let wrong = client
        .post(format!("{base}/mcp"))
        .header("x-agent-memory-service-key", "wrong-key")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        wrong.status(),
        401,
        "invalid /mcp credentials must be rejected"
    );
    assert_eq!(
        client
            .get(format!("{base}/health"))
            .send()
            .await
            .unwrap()
            .status(),
        401,
        "MCP HTTP listener must not expose unauthenticated health"
    );
    let init: Value = client
        .post(format!("{base}/mcp"))
        .header("x-agent-memory-service-key", "http-svc-key")
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(init["result"]["protocolVersion"], "2024-11-05");

    let list: Value = client
        .post(format!("{base}/mcp"))
        .header("x-agent-memory-service-key", "http-svc-key")
        .json(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 8);

    let call: Value = client
        .post(format!("{base}/mcp"))
        .header("x-agent-memory-service-key", "http-svc-key")
        .json(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "memory_context", "arguments": {"query": "via http", "task_id": "task-http-wm"}}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(call["result"]["isError"], false);

    // Notifications are accepted with 202 and no body.
    let notify = client
        .post(format!("{base}/mcp"))
        .header("x-agent-memory-service-key", "http-svc-key")
        .json(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
        .send()
        .await
        .unwrap();
    assert_eq!(notify.status(), reqwest::StatusCode::ACCEPTED);

    let records = mock.records.lock().unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].path, "/v1/memory/context");
    assert_eq!(records[0].body["conversation_id"], "http-conv");
    assert_eq!(records[0].body["task_id"], "task-http-wm");
    assert_eq!(
        records[0]
            .headers
            .get("x-agent-memory-service-key")
            .map(String::as_str),
        Some("http-svc-key")
    );
}

#[tokio::test]
async fn streamable_http_router_refuses_unconfigured_credentials() {
    use amf_server::{streamable_http_router, McpCredentials, McpIdentity, McpServer};

    let server = Arc::new(
        McpServer::with_identity_and_credentials(
            "http://127.0.0.1:1".into(),
            McpIdentity::default(),
            McpCredentials::default(),
        )
        .unwrap(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, streamable_http_router(server))
            .await
            .unwrap();
    });
    let status = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"}))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn mcp_exposes_only_eight_memory_tools_and_never_calls_muse_or_query() {
    let (gateway, mock) = spawn_mock_gateway().await;
    // Trap server that must receive zero requests from MCP.
    let trap_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let th = trap_hits.clone();
    let trap_app = Router::new().fallback(move || {
        let th = th.clone();
        async move {
            th.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Json(json!({"ok": true}))
        }
    });
    let trap_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trap_url = format!("http://{}", trap_listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(trap_listener, trap_app).await.unwrap();
    });

    let mut mcp = McpProcess::spawn(
        &gateway,
        &[
            ("MUSE_BASE_URL", &trap_url),
            ("MUSE_API_KEY", "fake-muse-key"),
            ("MUSE_ENABLED", "true"),
            ("OPENAI_BASE_URL", &trap_url),
            ("DECISION_API_URL", &trap_url),
            ("CONTEXT_PLANNER_ENABLED", "true"),
            ("MEMORY_MCP_ENABLE_QUERY", "true"),
        ],
    )
    .await;

    let list = mcp.request("tools/list", None).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec![
            "memory_context",
            "memory_write",
            "memory_search",
            "memory_read",
            "memory_get",
            "memory_delete",
            "memory_stats",
            "memory_status",
        ]
    );
    let by_name: HashMap<&str, &Value> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| (t["name"].as_str().unwrap(), t))
        .collect();

    let props = |name: &str| {
        by_name[name]["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .clone()
    };
    let required = |name: &str| {
        by_name[name]["inputSchema"]["required"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .map(|v| v.as_str().unwrap().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };

    let write = props("memory_write");
    assert_eq!(write["metadata"]["type"], "object");
    assert!(
        write["value"].is_object(),
        "value schema is an object description"
    );
    assert!(!write.contains_key("actor_user_id") && !write.contains_key("actor_role"));
    assert_eq!(required("memory_write"), vec!["tier", "content"]);

    let context_props = props("memory_context");
    assert!(context_props.contains_key("task_id"));
    assert!(
        !context_props.contains_key("actor_user_id") && !context_props.contains_key("actor_role")
    );

    let read = props("memory_read");
    assert_eq!(read["limit"]["type"], "integer");
    assert!(read.contains_key("scopes") && !read.contains_key("actor_user_id"));

    let get = props("memory_get");
    assert_eq!(get["user_id"]["type"], "string");
    assert!(!get.contains_key("actor_user_id") && !get.contains_key("actor_role"));
    assert_eq!(required("memory_get"), vec!["path"]);

    let delete = props("memory_delete");
    assert_eq!(delete["entry_id"]["type"], "string");
    assert!(delete.contains_key("path") && delete.contains_key("key"));
    assert_eq!(required("memory_delete"), Vec::<String>::new());

    let stats = props("memory_stats");
    assert_eq!(stats.len(), 2);
    for k in ["tenant_id", "workspace_id"] {
        assert!(stats.contains_key(k), "missing {k}");
    }
    assert_eq!(required("memory_stats"), Vec::<String>::new());

    assert_eq!(props("memory_status").len(), 0);
    assert_eq!(required("memory_status"), Vec::<String>::new());

    for forbidden in ["query", "memory_query", "ask", "answer", "chat", "muse"] {
        let r = mcp
            .call_tool(forbidden, json!({"query": "who are you"}))
            .await;
        assert_eq!(r["isError"], true, "forbidden tool {forbidden} must fail");
    }
    for args in [
        json!({"query": "ctx"}),
        json!({"tier": "preferences", "content": "c", "value": [1, 2], "metadata": {"tag": "x"}}),
        json!({"query": "s"}),
        json!({"tier": "stm", "limit": 3, "scopes": ["user"]}),
        json!({"path": "p.md", "user_id": "u1"}),
        json!({"entry_id": "entry-xyz", "path": ""}),
        json!({}),
        json!({}),
    ]
    .into_iter()
    .zip([
        "memory_context",
        "memory_write",
        "memory_search",
        "memory_read",
        "memory_get",
        "memory_delete",
        "memory_stats",
        "memory_status",
    ])
    .collect::<Vec<_>>()
    {
        let r = mcp.call_tool(args.1, args.0).await;
        assert_eq!(r["isError"], false, "tool {} failed: {r}", args.1);
    }
    mcp.close().await;

    assert_eq!(
        trap_hits.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "MCP must never call Muse/LLM/Decision trap endpoints"
    );
    let allowed: HashMap<&str, bool> = HashMap::from([
        ("/v1/memory/context", true),
        ("/v1/memory/write", true),
        ("/v1/memory/search", true),
        ("/v1/memory/read", true),
        ("/v1/memory/get", true),
        ("/v1/memory/delete", true),
        ("/v1/memory/stats", true),
        ("/v1/memory/status", true),
    ]);
    let records = mock.records.lock().unwrap();
    assert_eq!(records.len(), 8);
    for r in records.iter() {
        assert!(
            allowed.get(r.path.as_str()).copied().unwrap_or(false),
            "unexpected path {}",
            r.path
        );
        assert!(!r.path.contains("/api/query"));
    }
}

#[tokio::test]
async fn stdio_memory_delete_entry_id_only_against_simple_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(
        amf_memory_core::LocalFileBackend::new(amf_memory_core::LocalConfig {
            file_root: dir.path().to_path_buf(),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let config = amf_api::ApiConfig {
        auth_mode: amf_api::AuthMode::ServiceKeyOnly,
        jwt: amf_api::JwtConfig {
            secret: "test-only-jwt-secret-0123456789".into(),
            algorithm: "HS256".into(),
            audience: "portal".into(),
        },
        service_api_key: Some("test-only-service-key".into()),
        allow_unauth_local_dev: false,
        allow_privileged_service_actor: false,
        is_production: false,
        portal_config_path: None,
        strict_workspace_rbac: true,
        default_memory_service_url: "http://127.0.0.1:8001".into(),
        memory_url_allowlist: vec![],
        request_timeout: Duration::from_secs(5),
        max_body_bytes: 4 * 1024 * 1024,
        max_concurrency: 16,
        gateway_parity: amf_api::GatewayParityConfig {
            enable_portal: false,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    };
    let state =
        amf_api::AppState::new(amf_memory_core::MemoryBackendHandle::Local(backend), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, amf_api::build_router(state))
            .await
            .unwrap();
    });

    let mut mcp = McpProcess::spawn(
        &format!("http://{addr}"),
        &[
            ("MEMORY_SERVICE_API_KEY", "test-only-service-key"),
            ("MEMORY_TENANT_ID", "t1"),
            ("MEMORY_WORKSPACE_ID", "w1"),
        ],
    )
    .await;

    let write = mcp
        .call_tool(
            "memory_write",
            json!({"tier": "semantic", "content": "ephemeral fact to delete"}),
        )
        .await;
    let written = tool_text_json(&write);
    let entry_id = written["data"]["entry_id"].as_str().unwrap().to_string();

    // Omitted path: only entry_id is sent over MCP.
    let del = mcp
        .call_tool("memory_delete", json!({"entry_id": entry_id}))
        .await;
    let deleted = tool_text_json(&del);
    assert_eq!(deleted["data"]["deleted"], true, "{deleted}");

    // Explicit empty path + entry_id.
    let write2 = mcp
        .call_tool(
            "memory_write",
            json!({"tier": "semantic", "content": "second entry for empty path delete"}),
        )
        .await;
    let written2 = tool_text_json(&write2);
    let entry_id2 = written2["data"]["entry_id"].as_str().unwrap().to_string();
    let del2 = mcp
        .call_tool("memory_delete", json!({"path": "", "entry_id": entry_id2}))
        .await;
    assert_eq!(del2["isError"], false, "{del2}");

    // Without path or entry_id the tool surfaces the 400 rejection cleanly.
    let bad = mcp.call_tool("memory_delete", json!({})).await;
    assert_eq!(bad["isError"], true);
    assert!(matches!(
        bad["structuredContent"]["http_status"].as_u64(),
        Some(400) | Some(422)
    ));

    mcp.close().await;
}

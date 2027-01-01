//! Tests for DecisionClient default-URL gating and Qdrant/Neo4j URL path behavior.

use amf_clients::{
    DecisionClient, DecisionTuning, GraphEdge, Neo4jClient, QdrantClient, QdrantPoint,
    DEFAULT_DECISION_URL,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    target: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json_body(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

struct MockServer {
    origin: String,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
}

async fn spawn_mock_server(responses: Vec<(u16, &'static str)>) -> MockServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let requests: Arc<Mutex<Vec<CapturedRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let reqs = requests.clone();
    let mut queue: VecDeque<(u16, &'static str)> = responses.into();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };
            let reqs = reqs.clone();
            let next_resp = queue.pop_front().unwrap_or((200, "{}"));
            tokio::spawn(async move {
                handle_conn(stream, next_resp, reqs).await;
            });
        }
    });

    MockServer {
        origin: format!("http://{addr}"),
        requests,
    }
}

async fn handle_conn(
    mut stream: TcpStream,
    (status, body): (u16, &'static str),
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
) {
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        let mut buf = Vec::with_capacity(4096);
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                return;
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let header_text = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = header_text.split("\r\n");
        let req_line = lines.next().unwrap_or("");
        let mut parts = req_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let target = parts.next().unwrap_or("").to_string();
        let mut headers = Vec::new();
        let mut content_length = 0usize;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim().to_string();
                let v = v.trim().to_string();
                if k.eq_ignore_ascii_case("content-length") {
                    content_length = v.parse().unwrap_or(0);
                }
                headers.push((k, v));
            }
        }
        while buf.len() < header_end + content_length {
            let n = stream.read(&mut tmp).await.unwrap_or(0);
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
        }
        let body_bytes = buf[header_end..buf.len().min(header_end + content_length)].to_vec();
        requests.lock().unwrap().push(CapturedRequest {
            method,
            target,
            headers,
            body: body_bytes,
        });

        let reason = match status {
            200 => "OK",
            201 => "Created",
            204 => "No Content",
            301 => "Moved Permanently",
            302 => "Found",
            400 => "Bad Request",
            404 => "Not Found",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            _ => "Status",
        };
        let resp = format!(
            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.shutdown().await;
    })
    .await;
}

struct EnvSnapshot {
    vars: Vec<(&'static str, Option<String>)>,
}

impl EnvSnapshot {
    fn capture(keys: &[&'static str]) -> Self {
        Self {
            vars: keys.iter().map(|k| (*k, std::env::var(k).ok())).collect(),
        }
    }

    fn clear_all(&self) {
        for (k, _) in &self.vars {
            std::env::remove_var(k);
        }
    }
}

impl Drop for EnvSnapshot {
    fn drop(&mut self) {
        for (k, prev) in self.vars.drain(..) {
            match prev {
                Some(v) => std::env::set_var(k, v),
                None => std::env::remove_var(k),
            }
        }
    }
}

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn decision_from_env_is_unconfigured_without_explicit_url() {
    let _guard = ENV_LOCK.lock().await;
    let snap = EnvSnapshot::capture(&["DECISION_API_URL", "DECISION_API_KEY"]);
    snap.clear_all();

    assert_eq!(DEFAULT_DECISION_URL, "");
    let d = DecisionClient::from_env(reqwest::Client::new());
    assert!(!d.is_configured());
    assert!(d.url.is_empty());
    assert!(d.decide(json!({}), json!({})).await.is_none());
    assert!(d.decide_nonblocking(json!({}), json!({})).await.is_none());

    std::env::set_var("DECISION_API_URL", "");
    assert!(!DecisionClient::from_env(reqwest::Client::new()).is_configured());
    std::env::set_var("DECISION_API_URL", "   ");
    assert!(!DecisionClient::from_env(reqwest::Client::new()).is_configured());

    // Explicit URL works (with `/decide` suffix normalization).
    std::env::set_var("DECISION_API_URL", "http://127.0.0.1:18031");
    let d = DecisionClient::from_env(reqwest::Client::new());
    assert!(d.is_configured());
    assert_eq!(d.url, "http://127.0.0.1:18031/decide");
}

#[tokio::test]
async fn decision_explicit_with_url_tuning_prompt_and_redirect_policy() {
    // 1) `with_url` + `with_tuning` + `route_query` against a mock decision server.
    let mock = spawn_mock_server(vec![(
        200,
        r#"{"answers":{"need_graph":{"choice":"yes"},"need_bm25":{"choice":"no"},"need_rerank":{"choice":"yes"}}}"#,
    )])
    .await;
    let tuning = DecisionTuning {
        timeout_budget: Duration::from_secs(2),
        max_retries: 0,
        retry_base_delay: Duration::from_millis(10),
    };
    let d = DecisionClient::with_url(
        amf_clients::build_http_client(5, 4),
        format!("{}/decide", mock.origin),
        Some("decision-key".into()),
    )
    .with_tuning(tuning);
    assert!(d.is_configured());
    let question = "q".repeat(2000);
    let routed = d
        .route_query(&question)
        .await
        .expect("route_query should succeed");
    assert_eq!(routed["use_graph"], true);
    assert_eq!(routed["use_bm25"], false);
    assert_eq!(routed["use_rerank"], true);
    assert_eq!(routed["attempts"], 1);

    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].target, "/decide");
        assert_eq!(reqs[0].header("authorization"), Some("Bearer decision-key"));
        let body = reqs[0].json_body();
        let state = body["state"].as_str().unwrap();
        assert!(state.starts_with("User query: "));
        assert_eq!(state.chars().count(), "User query: ".chars().count() + 1500);
    }

    // 2) Redirect following is not enabled by callers using `build_http_client`
    //    (DecisionClient itself never follows redirect bodies on 3xx — 3xx is not success).
    let redirect_mock = spawn_mock_server(vec![(302, "{}"), (200, r#"{"answers":{}}"#)]).await;
    let dr = DecisionClient::with_url(
        amf_clients::build_http_client(5, 4),
        format!("{}/decide", redirect_mock.origin),
        Some("secret-token".into()),
    )
    .with_tuning(tuning);
    assert!(dr.decide(json!({"a": 1}), json!({})).await.is_none());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        redirect_mock.requests.lock().unwrap().len(),
        1,
        "redirect target must not receive credentials/request"
    );

    // 3) 429 retry respects tuning budget (bounded retries).
    let rl_mock =
        spawn_mock_server(vec![(429, "{}"), (429, "{}"), (200, r#"{"answers":{}}"#)]).await;
    let drl = DecisionClient::with_url(
        amf_clients::build_http_client(5, 4),
        format!("{}/decide", rl_mock.origin),
        None,
    )
    .with_tuning(DecisionTuning {
        timeout_budget: Duration::from_secs(3),
        max_retries: 2,
        retry_base_delay: Duration::from_millis(10),
    });
    let outcome = drl
        .decide(json!({}), json!({}))
        .await
        .expect("retries then success");
    assert_eq!(outcome.attempts, 3);
    assert_eq!(rl_mock.requests.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn qdrant_from_env_standard_paths_and_with_url_legacy_paths() {
    let _guard = ENV_LOCK.lock().await;
    let snap = EnvSnapshot::capture(&[
        "QDRANT_BASE_URL",
        "QDRANT_URL",
        "QDRANT_COLLECTION",
        "QDRANT_API_KEY",
        "QDRANT_USE_PROXY_SUBPATH",
    ]);
    snap.clear_all();

    // 1) `from_env` with bare `QDRANT_BASE_URL` -> standard `/collections/...` paths.
    let mock = spawn_mock_server(vec![
        (200, r#"{"status":"ok"}"#),
        (200, r#"{"status":"ok"}"#),
        (200, r#"{"result":[{"id":"p1","score":0.9}]}"#),
        (200, r#"{"status":"ok"}"#),
    ])
    .await;
    std::env::set_var("QDRANT_BASE_URL", &mock.origin);
    std::env::set_var("QDRANT_COLLECTION", "byrag_amf_memory");
    std::env::set_var("QDRANT_API_KEY", "qdrant-secret");
    let q = QdrantClient::from_env(amf_clients::build_http_client(5, 4));
    q.ensure_collection(2).await.unwrap();
    q.upsert(&[QdrantPoint {
        id: "p1".into(),
        vector: vec![0.6, 0.8],
        payload: json!({"tenant_id": "t1"}),
    }])
    .await
    .unwrap();
    let res = q.search(&[0.6, 0.8], 3, None).await.unwrap();
    assert_eq!(res[0]["id"], "p1");
    q.delete_filter(json!({"must": []})).await.unwrap();

    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 4);
        assert_eq!(reqs[0].method, "PUT");
        assert_eq!(reqs[0].target, "/collections/byrag_amf_memory");
        assert_eq!(reqs[1].method, "PUT");
        assert_eq!(
            reqs[1].target,
            "/collections/byrag_amf_memory/points?wait=true"
        );
        assert_eq!(reqs[2].method, "POST");
        assert_eq!(
            reqs[2].target,
            "/collections/byrag_amf_memory/points/search"
        );
        assert_eq!(reqs[3].method, "POST");
        assert_eq!(
            reqs[3].target,
            "/collections/byrag_amf_memory/points/delete?wait=true"
        );
        assert_eq!(reqs[2].header("api-key"), Some("qdrant-secret"));
        assert_eq!(reqs[2].header("content-type"), Some("application/json"));
    }

    // 2) `from_env` with explicit `/qdrant` suffix in `QDRANT_BASE_URL` does not double-append.
    let mock2 = spawn_mock_server(vec![(200, r#"{"result":[]}"#)]).await;
    std::env::set_var("QDRANT_BASE_URL", format!("{}/qdrant", mock2.origin));
    let q2 = QdrantClient::from_env(reqwest::Client::new());
    q2.search(&[1.0], 1, None).await.unwrap();
    assert_eq!(
        mock2.requests.lock().unwrap()[0].target,
        "/qdrant/collections/byrag_amf_memory/points/search"
    );

    // 3) `from_env` with `QDRANT_USE_PROXY_SUBPATH=1` uses `/qdrant` prefix once.
    let mock3 = spawn_mock_server(vec![(200, r#"{"result":[]}"#)]).await;
    std::env::set_var("QDRANT_BASE_URL", &mock3.origin);
    std::env::set_var("QDRANT_USE_PROXY_SUBPATH", "1");
    let q3 = QdrantClient::from_env(reqwest::Client::new());
    q3.search(&[1.0], 1, None).await.unwrap();
    assert_eq!(
        mock3.requests.lock().unwrap()[0].target,
        "/qdrant/collections/byrag_amf_memory/points/search"
    );
    std::env::remove_var("QDRANT_USE_PROXY_SUBPATH");

    // 4) Backwards compat: `with_url` on a bare origin keeps `/qdrant` prefix
    //    (matches `crates/amf-memory-core/tests/byrag_and_clients.rs` mock routes),
    //    and does not double-append if `/qdrant` is already present.
    let mock4 = spawn_mock_server(vec![
        (200, r#"{"status":"ok"}"#),
        (200, r#"{"result":[]}"#),
        (200, r#"{"result":[]}"#),
    ])
    .await;
    let ql = QdrantClient::with_url(
        reqwest::Client::new(),
        mock4.origin.clone(),
        "byrag_amf_memory".into(),
        None,
    );
    ql.upsert(&[QdrantPoint {
        id: "p1".into(),
        vector: vec![1.0],
        payload: json!({}),
    }])
    .await
    .unwrap();
    ql.search(&[1.0], 1, None).await.unwrap();
    let ql_explicit = QdrantClient::with_url(
        reqwest::Client::new(),
        format!("{}/qdrant", mock4.origin),
        "byrag_amf_memory".into(),
        None,
    );
    ql_explicit.search(&[1.0], 1, None).await.unwrap();
    {
        let reqs = mock4.requests.lock().unwrap();
        assert_eq!(
            reqs[0].target,
            "/qdrant/collections/byrag_amf_memory/points?wait=true"
        );
        assert_eq!(
            reqs[1].target,
            "/qdrant/collections/byrag_amf_memory/points/search"
        );
        assert_eq!(
            reqs[2].target,
            "/qdrant/collections/byrag_amf_memory/points/search"
        );
    }

    // 5) New `with_base_url` and `with_base_path` constructors.
    let mock5 = spawn_mock_server(vec![(200, r#"{"result":[]}"#), (200, r#"{"result":[]}"#)]).await;
    let qb = QdrantClient::with_base_url(
        reqwest::Client::new(),
        mock5.origin.clone(),
        "byrag_amf_memory".into(),
        None,
    );
    qb.search(&[1.0], 1, None).await.unwrap();
    qb.with_base_path("custom-proxy")
        .search(&[1.0], 1, None)
        .await
        .unwrap();
    let reqs = mock5.requests.lock().unwrap();
    assert_eq!(
        reqs[0].target,
        "/collections/byrag_amf_memory/points/search"
    );
    assert_eq!(
        reqs[1].target,
        "/custom-proxy/collections/byrag_amf_memory/points/search"
    );
}

#[tokio::test]
async fn neo4j_from_env_standard_paths_auth_headers_and_url_variants() {
    let _guard = ENV_LOCK.lock().await;
    let snap = EnvSnapshot::capture(&[
        "NEO4J_HTTP_TX_URL",
        "NEO4J_HTTP_BASE_URL",
        "A102_NEO4J_URL",
        "NEO4J_USER",
        "NEO4J_PASSWORD",
        "NEO4J_USE_PROXY_SUBPATH",
    ]);
    snap.clear_all();

    let edge = GraphEdge {
        subject: "A".into(),
        relation: "R".into(),
        obj: "B".into(),
        tenant_id: "t".into(),
        workspace_id: "w".into(),
        scope: "project".into(),
        entry_id: "e".into(),
        source_path: "p".into(),
    };

    // 1) `from_env` with `NEO4J_HTTP_BASE_URL` bare origin -> `/db/neo4j/tx/commit`.
    let mock = spawn_mock_server(vec![
        (200, r#"{"results":[],"errors":[]}"#),
        (200, r#"{"results":[],"errors":[]}"#),
    ])
    .await;
    std::env::set_var("NEO4J_HTTP_BASE_URL", &mock.origin);
    std::env::set_var("NEO4J_USER", "neo4j");
    std::env::set_var("NEO4J_PASSWORD", "s3cret");
    let n = Neo4jClient::from_env(reqwest::Client::new());
    assert_eq!(n.tx_url, format!("{}/db/neo4j/tx/commit", mock.origin));
    n.upsert_edge(&edge).await.unwrap();
    n.delete_by_path("t", "w", "p").await.unwrap();
    {
        let reqs = mock.requests.lock().unwrap();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "POST");
        assert_eq!(reqs[0].target, "/db/neo4j/tx/commit");
        assert_eq!(reqs[0].header("content-type"), Some("application/json"));
        assert_eq!(
            reqs[0].header("authorization"),
            Some("Basic bmVvNGo6czNjcmV0")
        );
        assert!(reqs[0].json_body().get("statements").is_some());
    }

    // 2) `NEO4J_HTTP_TX_URL` explicit override has highest priority (verbatim).
    let override_url = format!("{}/custom/tx/commit", mock.origin);
    std::env::set_var("NEO4J_HTTP_TX_URL", &override_url);
    std::env::set_var("A102_NEO4J_URL", "http://127.0.0.1:1");
    let n_override = Neo4jClient::from_env(reqwest::Client::new());
    assert_eq!(n_override.tx_url, override_url);
    std::env::remove_var("NEO4J_HTTP_TX_URL");
    std::env::remove_var("A102_NEO4J_URL");

    // 3) `NEO4J_USE_PROXY_SUBPATH=1` restores `/neo4j/db/neo4j/tx/commit`.
    std::env::set_var("NEO4J_USE_PROXY_SUBPATH", "1");
    let n_proxy = Neo4jClient::from_env(reqwest::Client::new());
    assert_eq!(
        n_proxy.tx_url,
        format!("{}/neo4j/db/neo4j/tx/commit", mock.origin)
    );
    std::env::remove_var("NEO4J_USE_PROXY_SUBPATH");

    // 4) `from_env` without auth user/password omits Authorization header and does not
    //    panic on non-JSON 2xx responses (returns Err via serde parse).
    std::env::remove_var("NEO4J_USER");
    std::env::remove_var("NEO4J_PASSWORD");
    let bad_json_mock = spawn_mock_server(vec![(200, "not-json-at-all")]).await;
    std::env::set_var("NEO4J_HTTP_BASE_URL", &bad_json_mock.origin);
    let n_bad = Neo4jClient::from_env(reqwest::Client::new());
    assert!(n_bad
        .run(&[json!({"statement": "RETURN 1"})])
        .await
        .is_err());
    assert!(bad_json_mock.requests.lock().unwrap()[0]
        .header("authorization")
        .is_none());
    std::env::remove_var("NEO4J_HTTP_BASE_URL");

    // 5) `from_env` falls back to `A102_NEO4J_URL` when `NEO4J_HTTP_BASE_URL` is unset
    //    or empty, still using the standard tx path unless proxy flag is set.
    std::env::set_var("NEO4J_HTTP_BASE_URL", "   ");
    std::env::set_var("A102_NEO4J_URL", format!("{}/a102", mock.origin));
    let n_a102 = Neo4jClient::from_env(reqwest::Client::new());
    assert_eq!(
        n_a102.tx_url,
        format!("{}/a102/db/neo4j/tx/commit", mock.origin)
    );
    std::env::remove_var("A102_NEO4J_URL");

    // 6) Legacy `with_url` keeps `/neo4j/db/neo4j/tx/commit` for bare origins and never
    //    double-appends when given a full endpoint URL.
    let legacy_mock = spawn_mock_server(vec![
        (200, r#"{"results":[],"errors":[]}"#),
        (200, r#"{"results":[],"errors":[]}"#),
        (200, r#"{"results":[],"errors":[]}"#),
        (200, r#"{"results":[],"errors":[]}"#),
    ])
    .await;
    let l1 = Neo4jClient::with_url(reqwest::Client::new(), &legacy_mock.origin, None, None);
    assert_eq!(
        l1.tx_url,
        format!("{}/neo4j/db/neo4j/tx/commit", legacy_mock.origin)
    );
    l1.upsert_edge(&edge).await.unwrap();

    let full = format!("{}/neo4j/db/neo4j/tx/commit", legacy_mock.origin);
    let l2 = Neo4jClient::with_url(reqwest::Client::new(), &full, Some(""), Some(""));
    assert_eq!(l2.tx_url, full);
    l2.upsert_edge(&edge).await.unwrap();

    let std_full = format!("{}/db/neo4j/tx/commit", legacy_mock.origin);
    let l3 = Neo4jClient::with_url(reqwest::Client::new(), &std_full, None, None);
    assert_eq!(l3.tx_url, std_full);
    l3.upsert_edge(&edge).await.unwrap();

    let l4 = Neo4jClient::with_http_base_url(
        reqwest::Client::new(),
        &legacy_mock.origin,
        Some("neo4j"),
        Some("pw"),
    );
    assert_eq!(l4.tx_url, std_full);
    l4.upsert_edge(&edge).await.unwrap();

    let reqs = legacy_mock.requests.lock().unwrap();
    assert_eq!(reqs[0].target, "/neo4j/db/neo4j/tx/commit");
    assert!(
        reqs[1].header("authorization").is_none(),
        "empty user/password must not set auth"
    );
    assert_eq!(reqs[2].target, "/db/neo4j/tx/commit");
    assert_eq!(reqs[3].target, "/db/neo4j/tx/commit");
    assert!(reqs[3].header("authorization").is_some());
}

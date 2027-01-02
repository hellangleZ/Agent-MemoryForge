use amf_sdk::{ChatMessage, MemoryClient, SearchParams, WriteParams};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Captured {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Value,
}

async fn spawn_server(
    responses: Vec<(u16, String, String)>,
) -> (
    String,
    Arc<Mutex<Vec<Captured>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let cap_c = captured.clone();
    let handle = tokio::spawn(async move {
        for (status, ctype, body) in responses.into_iter() {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            let content_len: usize = loop {
                let n = match sock.read(&mut tmp).await {
                    Ok(0) | Err(_) => break 0,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&tmp[..n]);
                if let Some(he) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    let hdrs = String::from_utf8_lossy(&buf[..he]).to_string();
                    let cl = hdrs
                        .lines()
                        .filter_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            if k.eq_ignore_ascii_case("content-length") {
                                v.trim().parse::<usize>().ok()
                            } else {
                                None
                            }
                        })
                        .next()
                        .unwrap_or(0);
                    if buf.len() >= he + 4 + cl {
                        break cl;
                    }
                }
            };
            let text = String::from_utf8_lossy(&buf).to_string();
            let (first, rest) = text.split_once("\r\n").unwrap_or((&text, ""));
            let mut parts = first.split_whitespace();
            let method = parts.next().unwrap_or("").to_string();
            let path = parts.next().unwrap().to_string();
            let mut headers = Vec::new();
            for l in rest.lines() {
                if let Some((k, v)) = l.split_once(':') {
                    headers.push((k.trim().to_lowercase(), v.trim().to_string()));
                }
            }
            let body_val =
                serde_json::from_slice::<Value>(&buf[buf.len().saturating_sub(content_len)..])
                    .unwrap_or(Value::Null);
            cap_c.lock().unwrap().push(Captured {
                method,
                path,
                headers,
                body: body_val,
            });

            let resp = format!(
                "HTTP/1.1 {status} X\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(resp.as_bytes()).await;
        }
    });
    (format!("http://{addr}"), captured, handle)
}

fn hdr<'a>(rows: &'a [Captured], k: &str) -> Option<&'a str> {
    rows.first().and_then(|r| {
        r.headers
            .iter()
            .find(|(name, _)| name == k)
            .map(|(_, v)| v.as_str())
    })
}

#[tokio::test]
async fn sdk_crud_scope_headers_and_retry() {
    let (url, captured, handle) = spawn_server(vec![
        (503, "application/json".to_string(), "{\"status\":\"error\"}".into()),
        (200, "application/json".to_string(), "{\"status\":\"success\",\"data\":{\"entry_id\":\"e1\",\"path\":\"memory/2026-01-01.md\"}}".into()),
        (400, "application/json".to_string(), "{\"detail\":\"bad tier\"}".into()),
        (200, "application/json".to_string(), "{\"status\":\"success\",\"data\":{\"hits\":[]}}".into()),
    ])
    .await;

    let client = MemoryClient::builder()
        .with_url(&url)
        .with_service_key("sk_test_secret")
        .with_scope("t1", "ws1")
        .with_retries(3)
        .build()
        .unwrap();

    // First call hits 503 then succeeds on retry (2 requests captured).
    let res = client
        .memory_search(SearchParams::new("hello"))
        .await
        .unwrap();
    assert_eq!(res["status"], "success");

    // Non-idempotent write returning 400 is never retried and surfaces 400.
    let err = client
        .memory_write(WriteParams::new("bad", "project", "x"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), Some(400));

    client
        .memory_write(WriteParams::new("semantic", "project", "hi"))
        .await
        .unwrap();

    let rows = captured.lock().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(
        hdr(&rows[0..1], "x-agent-memory-service-key"),
        Some("sk_test_secret")
    );
    assert_eq!(hdr(&rows[0..1], "x-workspace-id"), Some("ws1"));
    assert_eq!(rows[0].method, "POST");
    assert_eq!(rows[0].path, "/v1/memory/search");
    assert_eq!(rows[0].body["tenant_id"], "t1");
    handle.abort();
}

#[tokio::test]
async fn server_context_is_scoped_and_evidence_keeps_documents_separate() {
    let result = |data: Value| {
        (
            200,
            "application/json".into(),
            json!({"status":"success","data":data}).to_string(),
        )
    };
    let messages = json!([{"role":"system","content":"15 minutes"}]);
    let (url, captured, handle) = spawn_server(vec![
        result(json!({"messages":messages})),
        result(
            json!({"messages":messages,"trace_id":"q1","document_state":"complete",
                       "documents":{"items":[{"text":"freeze"}]}}),
        ),
        result(json!({"delivery":"reported"})),
        (
            403,
            "application/json".into(),
            json!({"detail":"Access denied"}).to_string(),
        ),
        (
            504,
            "application/json".into(),
            json!({"detail":"Deadline exceeded"}).to_string(),
        ),
    ])
    .await;
    let client = MemoryClient::builder()
        .with_url(&url)
        .with_scope("team", "order")
        .with_actor("lin", "user")
        .with_retries(1)
        .build()
        .unwrap();
    let mut opts = amf_sdk::BuildContextOptions::new("our decision and manual");
    opts.max_chars = 1200;
    opts.include_graph = true;
    assert_eq!(
        json!(client.build_context(opts.clone()).await.unwrap()),
        messages
    );
    let envelope = client.evidence(&opts, "auto", true).await.unwrap();
    assert_eq!(envelope["data"]["documents"]["items"][0]["text"], "freeze");
    assert_eq!(envelope["data"]["messages"], messages);
    assert_eq!(
        client.receipt("q1", &["e1".into()]).await.unwrap()["data"]["delivery"],
        "reported"
    );
    assert_eq!(
        client
            .build_context(opts.clone())
            .await
            .unwrap_err()
            .status_code(),
        Some(403)
    );
    let fallback = client.build_context(opts).await.unwrap();
    assert_eq!(fallback[0]["content"], amf_sdk::SDK_MEMORY_CONTEXT_RULES);
    let rows = captured.lock().unwrap();
    assert_eq!(rows.len(), 5);
    for r in rows.iter() {
        assert_eq!(r.body["workspace_id"], "order");
        assert_eq!(r.body["actor_user_id"], "lin");
    }
    assert_eq!(rows[0].path, "/v1/memory/build_context");
    assert_eq!(rows[0].body["source"], "memory");
    assert_eq!(rows[0].body["max_chars"], 1200);
    assert_eq!(rows[0].body["include_graph"], false);
    assert_eq!(rows[1].body["source"], "auto");
    assert_eq!(rows[1].body["require_documents"], true);
    assert_eq!(rows[2].path, "/v1/memory/receipt");
    assert_eq!(rows[2].body["sent_entry_ids"], json!(["e1"]));
    handle.abort();
}

#[tokio::test]
async fn sdk_sse_stream_context_and_actor() {
    let sse = "event: meta\ndata: {\"conversation_id\":\"c1\"}\n\nevent: token\ndata: {\"token\":\"Hello\"}\n\nevent: token\ndata: {\"token\":\" world\"}\n\nevent: done\ndata: {\"status\":\"success\"}\n\n";
    let (url, _captured, handle) = spawn_server(vec![
        (200, "text/event-stream".to_string(), sse.into()),
        (200, "application/json".to_string(), "{\"status\":\"success\",\"data\":{\"lang\":\"en\"}}".into()),
        (200, "application/json".to_string(), "{\"status\":\"success\",\"data\":[{\"final_answer\":\"stm text\"}]}".into()),
        (200, "application/json".to_string(), "{\"status\":\"success\",\"data\":{\"hits\":[{\"snippet\":\"fact_a\",\"path\":\"memory/a.md\",\"line\":3}]}}".into()),
        (200, "application/json".to_string(), "{\"status\":\"success\",\"data\":{\"hits\":[]}}".into()),
    ])
    .await;

    let client = MemoryClient::new(&url)
        .unwrap()
        .with_actor("alice", "user")
        .with_scope("tenant_a", "ws_a");

    use futures::StreamExt;
    let stream = client.chat_stream(
        vec![ChatMessage {
            role: "user".into(),
            content: "hi".into(),
        }],
        Some("c1".into()),
        None,
    );
    let events: Vec<_> = stream.collect().await;
    assert_eq!(events.len(), 4);
    assert_eq!(
        events[1].as_ref().unwrap().text_delta().as_deref(),
        Some("Hello")
    );
    assert_eq!(
        events[2].as_ref().unwrap().text_delta().as_deref(),
        Some(" world")
    );

    let ctx = client
        .build_context_locally(amf_sdk::BuildContextOptions {
            query: "fact_a".into(),
            user_id: Some("alice".into()),
            conversation_id: Some("c1".into()),
            ..amf_sdk::BuildContextOptions::new("fact_a")
        })
        .await
        .unwrap();
    let content = ctx[0]["content"].as_str().unwrap();
    assert!(
        content.contains("## User Preferences") && content.contains("lang"),
        "{content}"
    );
    assert!(
        content.contains("## Recent Conversation Memory") && content.contains("stm text"),
        "{content}"
    );
    assert!(content.contains("fact_a"), "{content}");
    handle.abort();
}

#[tokio::test]
async fn sdk_three_tier_helpers_keep_native_values_and_send_canonical_params() {
    let ok = "{\"status\":\"success\",\"data\":{}}".to_string();
    let (url, captured, handle) = spawn_server(vec![
        (200, "application/json".to_string(), ok.clone()), // store_preference number
        (200, "application/json".to_string(), ok.clone()), // store_preference string
        (
            200,
            "application/json".to_string(),
            "{\"status\":\"success\",\"data\":{\"count\":7}}".to_string(),
        ), // read_preference
        (
            200,
            "application/json".to_string(),
            "{\"status\":\"success\",\"data\":[]}".to_string(),
        ), // read_stm
        (200, "application/json".to_string(), ok.clone()), // write_semantic
        (200, "application/json".to_string(), ok.clone()), // memory_write with supersedes/auto_supersede/data
        (
            200,
            "application/json".to_string(),
            "{\"status\":\"success\",\"data\":{\"hits\":[]}}".to_string(),
        ), // memory_search extended filters
        (
            200,
            "application/json".to_string(),
            "{\"status\":\"success\",\"data\":{}}".to_string(),
        ), // memory_read extended filters
    ])
    .await;

    let client = MemoryClient::builder()
        .with_url(&url)
        .with_actor("alice", "user")
        .build()
        .unwrap();

    client
        .store_preference("alice", "max_tokens", Value::from(15))
        .await
        .unwrap();
    client
        .store_preference("alice", "pin", Value::from("123"))
        .await
        .unwrap();
    let pref = client.read_preference("alice", "pin").await.unwrap();
    assert_eq!(pref["data"]["count"], 7);
    let stm = client
        .read_stm("alice", "conv_1", Some(10), Some(5))
        .await
        .unwrap();
    assert_eq!(stm["status"], "success");

    client
        .write_semantic(
            "备份保留35天",
            Some(
                json!({"occurred_at": "2027-01-01T10:00:00Z", "category": "constraint"})
                    .as_object()
                    .cloned()
                    .unwrap(),
            ),
        )
        .await
        .unwrap();

    let mut meta = serde_json::Map::new();
    meta.insert("source".into(), json!("sdk-test"));
    client
        .memory_write(amf_sdk::WriteParams {
            tier: "semantic".into(),
            scope: "project".into(),
            content: "Cluster hosted in eu-west".into(),
            metadata: Some(meta),
            data: Some(json!({"text": "Cluster hosted in eu-west", "relationship": {"subject": "prod", "relation": "hosted_in", "object": "eu-west"}})),
            supersedes: Some(vec!["e_old".into()]),
            auto_supersede: Some(true),
            occurred_at: Some(json!("2027-01-01T00:00:00Z")),
            valid_from: Some(json!("2027-01-01T00:00:00Z")),
            valid_until: Some(json!("2027-02-01T00:00:00Z")),
            expires_at: None,
            ..Default::default()
        })
        .await
        .unwrap();

    let mut search = SearchParams::new("hosted");
    search.as_of = Some(json!("2027-01-01T00:00:00Z"));
    search.valid_at = Some(json!("2027-01-15T00:00:00Z"));
    search.entity = Some("prod".into());
    search.relation = Some("hosted_in".into());
    client.memory_search(search).await.unwrap();

    let mut read = amf_sdk::ReadParams::new("stm");
    read.conversation_id = Some("conv_1".into());
    read.exclude_recent_turns = Some(3);
    read.as_of = Some(json!("2027-01-01T00:00:00Z"));
    client.memory_read(read).await.unwrap();

    let rows = captured.lock().unwrap();
    assert_eq!(rows.len(), 8);

    // 0: number preference stays a JSON number in both top-level `value` and `data.value`.
    assert_eq!(rows[0].path, "/v1/memory/write");
    assert_eq!(rows[0].body["tier"], "preferences");
    assert_eq!(rows[0].body["target"], "preferences");
    assert_eq!(rows[0].body["value"], 15);
    assert!(rows[0].body["value"].is_number());
    assert_eq!(rows[0].body["data"]["value"], 15);
    assert_eq!(rows[0].body["key"], "max_tokens");
    assert_eq!(rows[0].body["data"]["key"], "max_tokens");
    assert_eq!(rows[0].body["user_id"], "alice");
    // No legacy wm/graph target anywhere.
    assert_ne!(rows[0].body["target"], "wm");
    assert_ne!(rows[0].body["target"], "graph");

    // 1: string preference stays a JSON string.
    assert_eq!(rows[1].body["tier"], "preferences");
    assert_eq!(rows[1].body["value"], "123");
    assert!(rows[1].body["value"].is_string());
    assert_eq!(rows[1].body["data"]["value"], "123");

    // 2: read_preference
    assert_eq!(rows[2].path, "/v1/memory/read");
    assert_eq!(rows[2].body["tier"], "preferences");
    assert_eq!(rows[2].body["key"], "pin");
    assert_eq!(rows[2].body["user_id"], "alice");

    // 3: read_stm sends exclude_recent_turns and limit; omits unset optional filters.
    assert_eq!(rows[3].path, "/v1/memory/read");
    assert_eq!(rows[3].body["tier"], "stm");
    assert_eq!(rows[3].body["conversation_id"], "conv_1");
    assert_eq!(rows[3].body["exclude_recent_turns"], 5);
    assert_eq!(rows[3].body["limit"], 10);
    assert_eq!(rows[3].body["user_id"], "alice");
    assert!(rows[3].body.get("as_of").is_none());
    assert!(rows[3].body.get("valid_at").is_none());

    // 4: write_semantic carries canonical data with text + extras, target daily.
    assert_eq!(rows[4].path, "/v1/memory/write");
    assert_eq!(rows[4].body["tier"], "semantic");
    assert_eq!(rows[4].body["target"], "daily");
    assert_eq!(rows[4].body["data"]["text"], "备份保留35天");
    assert_eq!(rows[4].body["data"]["category"], "constraint");
    assert_eq!(rows[4].body["data"]["occurred_at"], "2027-01-01T10:00:00Z");
    assert_eq!(rows[4].body["content"], "备份保留35天");

    // 5: extended write params
    assert_eq!(rows[5].path, "/v1/memory/write");
    assert_eq!(rows[5].body["data"]["text"], "Cluster hosted in eu-west");
    assert_eq!(rows[5].body["supersedes"], json!(["e_old"]));
    assert_eq!(rows[5].body["auto_supersede"], true);
    assert_eq!(rows[5].body["occurred_at"], "2027-01-01T00:00:00Z");
    assert_eq!(rows[5].body["valid_from"], "2027-01-01T00:00:00Z");
    assert_eq!(rows[5].body["valid_until"], "2027-02-01T00:00:00Z");
    assert!(rows[5].body.get("expires_at").is_none());

    // 6: search extended filters
    assert_eq!(rows[6].path, "/v1/memory/search");
    assert_eq!(rows[6].body["as_of"], "2027-01-01T00:00:00Z");
    assert_eq!(rows[6].body["valid_at"], "2027-01-15T00:00:00Z");
    assert_eq!(rows[6].body["entity"], "prod");
    assert_eq!(rows[6].body["relation"], "hosted_in");
    assert_eq!(rows[6].body["actor_user_id"], "alice");

    // 7: read extended filters
    assert_eq!(rows[7].path, "/v1/memory/read");
    assert_eq!(rows[7].body["exclude_recent_turns"], 3);
    assert_eq!(rows[7].body["as_of"], "2027-01-01T00:00:00Z");
    assert!(rows[7].body.get("valid_at").is_none());
    handle.abort();
}

#[tokio::test]
async fn sdk_build_context_never_requests_wm_or_graph_and_renders_summary_once() {
    let prefs =
        "{\"status\":\"success\",\"data\":{\"zeta\":\"last\",\"alpha\":\"first\",\"count\":15}}";
    let stm = json!({
        "status": "success",
        "data": [
            {
                "summary": "stm summary text",
                "content": "stm summary text",
                "covers_from_turn": 1,
                "covers_to_turn": 5
            },
            {
                "final_answer": "legacy final answer text",
                "content": "legacy final answer text"
            }
        ]
    })
    .to_string();
    let hits = "{\"status\":\"success\",\"data\":{\"hits\":[{\"snippet\":\"fact_a\",\"path\":\"semantic/a.md\",\"line\":3}]}}";
    let (url, captured, handle) = spawn_server(vec![
        (200, "application/json".to_string(), prefs.to_string()),
        (200, "application/json".to_string(), stm),
        (200, "application/json".to_string(), hits.to_string()),
    ])
    .await;

    let client = MemoryClient::builder()
        .with_url(&url)
        .with_actor("alice", "user")
        .build()
        .unwrap();

    let opts = amf_sdk::BuildContextOptions {
        query: "fact_a".into(),
        user_id: Some("alice".into()),
        conversation_id: Some("c1".into()),
        // Legacy options must be accepted and ignored.
        include_graph: true,
        include_wm: true,
        graph_top_k: Some(9),
        ..amf_sdk::BuildContextOptions::new("fact_a")
    };
    let ctx = client.build_context_locally(opts).await.unwrap();
    let content = ctx[0]["content"].as_str().unwrap();

    // Preferences sorted deterministically by key.
    let alpha_idx = content.find("- alpha: first").expect("alpha pref missing");
    let zeta_idx = content.find("- zeta: last").expect("zeta pref missing");
    assert!(alpha_idx < zeta_idx, "preferences not sorted: {content}");
    assert!(content.contains("- count: 15"), "{content}");

    // STM summary rendered exactly once, even though summary and content match.
    assert_eq!(content.matches("stm summary text").count(), 1, "{content}");
    assert_eq!(
        content.matches("legacy final answer text").count(),
        1,
        "{content}"
    );

    // Semantic facts present; no graph/wm sections.
    assert!(content.contains("## Relevant Semantic Facts"), "{content}");
    assert!(content.contains("fact_a"), "{content}");
    assert!(!content.contains("Knowledge Graph"), "{content}");
    assert!(!content.contains("Working Memory"), "{content}");

    let rows = captured.lock().unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows.iter() {
        let body = format!("{}", row.body);
        let tiers = row.body.get("tiers").cloned().unwrap_or(Value::Null);
        if let Some(arr) = tiers.as_array() {
            for t in arr {
                let tv = t.as_str().unwrap_or("");
                assert_ne!(tv, "wm", "wm tier requested: {body}");
                assert_ne!(tv, "graph", "graph tier requested: {body}");
            }
        }
        assert_ne!(row.body["tier"], "wm", "wm tier requested: {body}");
        assert_ne!(row.body["tier"], "graph", "graph tier requested: {body}");
        assert!(
            !row.path.contains("graph") && !row.path.contains("wm"),
            "{body}"
        );
    }
    let search_tiers: Vec<&str> = rows[2]
        .body
        .get("tiers")
        .and_then(|t| t.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_str()).collect())
        .unwrap_or_default();
    assert_eq!(search_tiers, vec!["semantic"]);
    handle.abort();
}

#[tokio::test]
async fn sdk_legacy_wm_tier_is_passed_through_and_surfaces_server_422() {
    let (url, captured, handle) = spawn_server(vec![
        (
            422,
            "application/json".to_string(),
            "{\"detail\":\"Unsupported tier: wm\"}".to_string(),
        ),
        (
            422,
            "application/json".to_string(),
            "{\"detail\":\"Unsupported tier: graph\"}".to_string(),
        ),
    ])
    .await;
    let client = MemoryClient::builder()
        .with_url(&url)
        .with_actor("alice", "user")
        .with_retries(1)
        .build()
        .unwrap();

    let err = client
        .memory_write(WriteParams::new("wm", "user", "state"))
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), Some(422));
    let err = client
        .memory_search(SearchParams {
            tiers: Some(vec!["graph".into()]),
            ..SearchParams::new("x")
        })
        .await
        .unwrap_err();
    assert_eq!(err.status_code(), Some(422));

    let rows = captured.lock().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].body["tier"], "wm");
    assert_eq!(rows[1].body["tiers"], json!(["graph"]));
    handle.abort();
}

use amf_sdk::{ChatMessage, MemoryClient, SearchParams, WriteParams};
use serde_json::Value;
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
        .build_context(amf_sdk::BuildContextOptions {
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

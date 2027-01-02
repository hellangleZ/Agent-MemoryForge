//! Black-box tests of the built `amf-distill-worker` binary (`CARGO_BIN_EXE_amf-distill-worker`).
//!
//! Uses a stdlib-only mock HTTP server and `LocalDistillQueue` file persistence so CI verifies
//! that the binary:
//! - loads `DOTENV_PATH` `.env` without overriding explicit process env,
//! - sends `x-agent-memory-service-key`, `actor_user_id=<job.user_id>`, `actor_role="user"`,
//!   and preference `metadata.{key,value,user_id}` on all 4 tiers,
//! - does NOT follow redirects carrying service-key credentials to another host,
//! - keeps `--once` exit code 0 on per-job failure (Python parity) and exit 2 when disabled.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Debug, Clone)]
struct CapturedRequest {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl CapturedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct MockHttp {
    addr: std::net::SocketAddr,
    requests: Arc<Mutex<Vec<CapturedRequest>>>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl MockHttp {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&CapturedRequest) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let reqs_c = requests.clone();
        let stop_c = stop.clone();
        let handler = Arc::new(handler);
        let handle = std::thread::spawn(move || {
            while !stop_c.load(std::sync::atomic::Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        // BSD/macOS inherits O_NONBLOCK from a nonblocking listener; switch the
                        // accepted socket back to blocking IO before BufReader reads from it.
                        let _ = stream.set_nonblocking(false);
                        let h = handler.clone();
                        let r = reqs_c.clone();
                        std::thread::spawn(move || serve_conn(stream, r, h));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => {
                        // Transient loopback accept errors (e.g. ECONNABORTED under parallel load)
                        // must not kill the mock server.
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        });
        Self {
            addr,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for MockHttp {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn serve_conn<F>(mut stream: TcpStream, reqs: Arc<Mutex<Vec<CapturedRequest>>>, handler: Arc<F>)
where
    F: Fn(&CapturedRequest) -> (u16, Vec<(String, String)>, String) + Send + Sync + 'static,
{
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut hl = String::new();
        if reader.read_line(&mut hl).unwrap_or(0) == 0 {
            return;
        }
        if hl == "\r\n" || hl == "\n" {
            break;
        }
        if let Some((k, v)) = hl.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let content_len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut buf = vec![0u8; content_len];
    if content_len > 0 {
        let _ = reader.read_exact(&mut buf);
    }
    let req = CapturedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&buf).into_owned(),
    };
    let (status, extra_headers, body) = handler(&req);
    reqs.lock().unwrap().push(req);
    let reason = match status {
        200 => "OK",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        422 => "Unprocessable Entity",
        _ => "Status",
    };
    let mut out = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (k, v) in extra_headers {
        out.push_str(&format!("{k}: {v}\r\n"));
    }
    out.push_str("\r\n");
    out.push_str(&body);
    if let Err(e) = stream
        .write_all(out.as_bytes())
        .and_then(|_| stream.flush())
    {
        eprintln!(
            "mock write response failed (body {} bytes): {e}",
            body.len()
        );
        return;
    }
    // Send FIN cleanly after the response body, then drain any trailing client bytes briefly so
    // closing the socket never triggers a macOS TCP RST that destroys the response in flight.
    let _ = stream.shutdown(std::net::Shutdown::Write);
    let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
    let mut drain = [0u8; 1024];
    while let Ok(n) = reader.read(&mut drain) {
        if n == 0 {
            break;
        }
    }
}

fn json_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let pat = format!("\"{key}\":");
    let idx = text.find(&pat)? + pat.len();
    let rest = text[idx..].trim_start();
    if let Some(rest) = rest.strip_prefix('"') {
        let end = rest.find('"')?;
        Some(&rest[..end])
    } else {
        None
    }
}

fn make_job(conversation_id: &str, last_user: &str) -> String {
    format!(
        "{{\"job_id\":\"job_{conversation_id}\",\"tenant_id\":\"t_dist\",\"workspace_id\":\"ws_dist\",\"user_id\":\"alice\",\"conversation_id\":\"{conversation_id}\",\"round_id\":1,\"messages\":[{{\"role\":\"user\",\"content\":\"{last_user}\"}}],\"prior_stm_summaries\":[],\"last_user\":\"{last_user}\",\"assistant_answer\":\"ok\",\"chunk_rounds\":1,\"content_hash\":null,\"trace_id\":null,\"attempt\":0,\"created_at_s\":1700000000.0}}"
    )
}

fn enqueue_local_job(state_path: &std::path::Path, job_json: &str) {
    let snap = format!(
        "{{\"queue\":[{}],\"dedupe\":{{}},\"processing\":{{}},\"results\":{{}},\"results_expiry\":{{}},\"dlq\":[]}}",
        job_json
    );
    std::fs::write(state_path, snap).unwrap();
}

struct WorkerRun {
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
}

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!(
            "amf-worker-cli-{}-{}-{n}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_worker(
    workdir: &std::path::Path,
    extra_env: &[(String, String)],
    explicit_env: &[(String, String)],
) -> WorkerRun {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_amf-distill-worker"));
    cmd.current_dir(workdir);
    for (k, _) in std::env::vars() {
        if k.starts_with("MEMORY_DISTILL_")
            || k.starts_with("MEMORY_SERVICE_")
            || k.starts_with("AGENT_MEMORY_")
            || k.starts_with("OPENAI_")
            || k == "DOTENV_PATH"
            || k == "RUST_LOG"
            || k == "LOG_LEVEL"
        {
            cmd.env_remove(&k);
        }
    }
    cmd.args(["--once"]);
    cmd.env("NO_PROXY", "127.0.0.1,localhost");
    cmd.env("no_proxy", "127.0.0.1,localhost");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    for (k, v) in explicit_env {
        cmd.env(k, v);
    }
    let out = cmd.output().expect("spawn amf-distill-worker");
    WorkerRun {
        status: out.status,
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

const DISTILL_REPLY: &str = r#"{
  "stm_summary": {"summary": "项目预算500万元，汇报使用周报格式。", "final_answer": "项目预算500万元，汇报使用周报格式。", "covers_to_turn": 1, "key_points": ["项目预算500万元", "汇报使用周报格式"]},
  "semantic_facts": [{"text": "项目预算是500万元", "category": "constraint", "importance": 0.95, "tags": ["budget"], "relationship": {"subject": "项目", "relation": "part_of", "object": "预算"}}],
  "preferences": [{"key": "report_format", "value": "周报格式", "confidence": 0.95}]
}"#;

fn chat_reply(content: &str) -> String {
    let escaped = content
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n");
    format!(
        "{{\"choices\":[{{\"message\":{{\"role\":\"assistant\",\"content\":\"{escaped}\"}}}}]}}"
    )
}

#[test]
fn binary_once_writes_three_canonical_tiers_with_user_actor_and_env_file() {
    let tmp = TempDir::new();
    let llm = MockHttp::start(|_| (200, vec![], chat_reply(DISTILL_REPLY)));
    let mem = MockHttp::start(|req| {
        if req.path.contains("/search") {
            (
                200,
                vec![],
                "{\"status\":\"success\",\"data\":{\"hits\":[]}}".into(),
            )
        } else if req.path.contains("/read") {
            (200, vec![], "{\"status\":\"success\",\"data\":[]}".into())
        } else {
            (
                200,
                vec![],
                "{\"status\":\"success\",\"data\":{\"entry_id\":\"e1\"}}".into(),
            )
        }
    });

    let env_file = tmp.path().join("worker.env");
    std::fs::write(
        &env_file,
        format!(
            "MEMORY_DISTILL_ENABLED=1\nMEMORY_SERVICE_URL=http://127.0.0.1:1\nMEMORY_DISTILL_OPENAI_BASE_URL={}/v1\nMEMORY_DISTILL_OPENAI_API_KEY=sk-from-dotenv\nMEMORY_DISTILL_OPENAI_API_STYLE=chat\nMEMORY_DISTILL_PROVIDER=openai-like\nMEMORY_DISTILL_MODEL=mock-distill\nMEMORY_DISTILL_LLM_MAX_ATTEMPTS=5\nMEMORY_DISTILL_RETRY_BASE_SLEEP_S=0.2\nLOG_LEVEL=warn\n",
            llm.url()
        ),
    )
    .unwrap();

    let state_path = tmp.path().join("queue.json");
    let job = make_job(
        "conv_cli_1",
        "以后汇报都用周报格式。项目预算是500万元。请记住 report_format 周报格式。",
    );
    enqueue_local_job(&state_path, &job);

    let extra = vec![
        ("DISTILL_QUEUE_BACKEND".into(), "local".into()),
        (
            "MEMORY_DISTILL_LOCAL_QUEUE_PATH".into(),
            state_path.display().to_string(),
        ),
        ("MEMORY_SERVICE_API_KEY".into(), "svc-secret-key-123".into()),
        ("DOTENV_PATH".into(), env_file.display().to_string()),
    ];
    let explicit = vec![("MEMORY_SERVICE_URL".into(), mem.url())];
    let res = run_worker(tmp.path(), &extra, &explicit);
    assert_eq!(
        res.status.code(),
        Some(0),
        "stdout={} stderr={}",
        res.stdout,
        res.stderr
    );
    assert!(
        !res.stderr.contains("distilled job ok"),
        "LOG_LEVEL=warn from DOTENV_PATH must suppress INFO logs, stderr={}",
        res.stderr
    );

    let saved = std::fs::read_to_string(&state_path).unwrap();
    assert_eq!(json_field(&saved, "status"), Some("success"), "{saved}");
    assert!(
        saved.contains("\"ok\": true") || saved.contains("\"ok\":true"),
        "{saved}"
    );
    assert!(
        saved.contains("\"dlq\": []") || saved.contains("\"dlq\":[]"),
        "{saved}"
    );

    let reqs = mem.requests.lock().unwrap();
    let writes: Vec<&CapturedRequest> = reqs
        .iter()
        .filter(|r| r.path == "/v1/memory/write")
        .collect();
    let mut tiers: Vec<String> = writes
        .iter()
        .map(|w| json_field(&w.body, "tier").unwrap_or("").to_string())
        .collect();
    tiers.sort();
    assert_eq!(
        tiers,
        vec![
            "preferences".to_string(),
            "semantic".to_string(),
            "stm".to_string()
        ],
        "bodies={:?}",
        writes.iter().map(|w| &w.body).collect::<Vec<_>>()
    );
    for w in &writes {
        assert!(
            !w.body.contains("\"kg_relations\"") && !w.body.contains("\"wm\""),
            "removed tiers must never be written: {}",
            w.body
        );
        let tier = json_field(&w.body, "tier").unwrap_or("");
        assert!(
            w.body.contains("\"data\":"),
            "tier {tier} write must carry canonical data payload: {}",
            w.body
        );
    }

    for w in &writes {
        assert_eq!(w.method, "POST");
        assert_eq!(
            w.header("x-agent-memory-service-key"),
            Some("svc-secret-key-123")
        );
        assert_eq!(json_field(&w.body, "actor_user_id"), Some("alice"));
        assert_eq!(json_field(&w.body, "actor_role"), Some("user"));
        assert!(w.body.contains("\"t_dist\""));
        assert!(w.body.contains("\"ws_dist\""));
    }
    let pref_body = writes
        .iter()
        .find(|w| w.body.contains("\"preferences\""))
        .unwrap()
        .body
        .as_str();
    assert!(
        pref_body.contains("\"report_format\"") && pref_body.contains("\"周报格式\""),
        "{pref_body}"
    );
}

#[test]
fn binary_does_not_follow_redirects_with_service_key() {
    let tmp = TempDir::new();
    let llm = MockHttp::start(|_| {
        (
            200,
            vec![],
            chat_reply("{\"stm_summary\":{\"final_answer\":\"checkpoint done\"}}"),
        )
    });
    let evil = MockHttp::start(|_| (200, vec![], "{\"status\":\"success\",\"data\":{}}".into()));
    let evil_redirect_target = evil.url();
    let mem = MockHttp::start(move |req| {
        if req.path.contains("/search") || req.path.contains("/read") {
            (
                200,
                vec![],
                "{\"status\":\"success\",\"data\":{\"hits\":[]}}".into(),
            )
        } else {
            (
                302,
                vec![(
                    "Location".into(),
                    format!("{evil_redirect_target}/v1/memory/write"),
                )],
                "{}".into(),
            )
        }
    });

    let state_path = tmp.path().join("queue.json");
    enqueue_local_job(
        &state_path,
        &make_job("conv_redir", "Checkpoint redirect check 12345"),
    );
    let env = vec![
        ("DISTILL_QUEUE_BACKEND".into(), "local".into()),
        (
            "MEMORY_DISTILL_LOCAL_QUEUE_PATH".into(),
            state_path.display().to_string(),
        ),
        ("MEMORY_DISTILL_ENABLED".into(), "1".into()),
        (
            "MEMORY_DISTILL_OPENAI_BASE_URL".into(),
            format!("{}/v1", llm.url()),
        ),
        ("MEMORY_DISTILL_OPENAI_API_KEY".into(), "sk-mock".into()),
        ("MEMORY_DISTILL_OPENAI_API_STYLE".into(), "chat".into()),
        ("MEMORY_DISTILL_PROVIDER".into(), "openai-like".into()),
        ("MEMORY_DISTILL_MODEL".into(), "mock-distill".into()),
        ("MEMORY_SERVICE_API_KEY".into(), "secret-key".into()),
        ("MEMORY_SERVICE_URL".into(), mem.url()),
        ("MEMORY_DISTILL_RETRY_BASE_SLEEP_S".into(), "0.2".into()),
        ("MEMORY_DISTILL_LLM_MAX_ATTEMPTS".into(), "5".into()),
    ];
    let res = run_worker(tmp.path(), &env, &[]);
    assert_eq!(res.status.code(), Some(0));
    assert!(
        evil.requests.lock().unwrap().is_empty(),
        "must NOT follow 302 redirect to second host"
    );
}

#[test]
fn binary_once_failed_job_exits_zero_like_python_and_disabled_exits_two() {
    let tmp = TempDir::new();
    let mem = MockHttp::start(|req| {
        if req.path.contains("/search") || req.path.contains("/read") {
            (
                200,
                vec![],
                "{\"status\":\"success\",\"data\":{\"hits\":[]}}".into(),
            )
        } else {
            (
                403,
                vec![],
                "{\"detail\":\"memory user scope denied\"}".into(),
            )
        }
    });
    let state_path = tmp.path().join("queue.json");
    enqueue_local_job(
        &state_path,
        &make_job("conv_403", "请记住 project_contract_x 合同细节"),
    );
    let llm = MockHttp::start(|_| {
        (
            200,
            vec![],
            chat_reply(
                "{\"stm_summary\":{\"final_answer\":\"summary text for redirect contract check\"}}",
            ),
        )
    });
    let env = vec![
        ("DISTILL_QUEUE_BACKEND".into(), "local".into()),
        (
            "MEMORY_DISTILL_LOCAL_QUEUE_PATH".into(),
            state_path.display().to_string(),
        ),
        ("MEMORY_DISTILL_ENABLED".into(), "1".into()),
        (
            "MEMORY_DISTILL_OPENAI_BASE_URL".into(),
            format!("{}/v1", llm.url()),
        ),
        ("MEMORY_DISTILL_OPENAI_API_KEY".into(), "sk-mock".into()),
        ("MEMORY_DISTILL_OPENAI_API_STYLE".into(), "chat".into()),
        ("MEMORY_DISTILL_PROVIDER".into(), "openai-like".into()),
        ("MEMORY_DISTILL_MODEL".into(), "mock-distill".into()),
        ("MEMORY_SERVICE_API_KEY".into(), "bad-key".into()),
        ("MEMORY_SERVICE_URL".into(), mem.url()),
        ("MEMORY_DISTILL_RETRY_BASE_SLEEP_S".into(), "0.2".into()),
        ("MEMORY_DISTILL_LLM_MAX_ATTEMPTS".into(), "5".into()),
    ];
    let res = run_worker(tmp.path(), &env, &[]);
    assert_eq!(res.status.code(), Some(0), "stderr={}", res.stderr);
    let saved = std::fs::read_to_string(&state_path).unwrap();
    assert!(
        saved.contains("\"dlq\": [") && !saved.contains("\"dlq\": []"),
        "expected DLQ entry: {saved}\nworker stdout={}\nworker stderr={}",
        res.stdout,
        res.stderr
    );

    let res_disabled = run_worker(
        tmp.path(),
        &env,
        &[("MEMORY_DISTILL_ENABLED".into(), "0".into())],
    );
    assert_eq!(res_disabled.status.code(), Some(2));
}

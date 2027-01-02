use amf_api::{build_router, ApiConfig, AppState, AuthMode, GatewayParityConfig, JwtConfig};
use amf_memory_core::{LocalConfig, LocalFileBackend, MemoryBackendHandle};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HMAC_SECRET: &str = "test-jwt-secret-value-0123456789";
const SERVICE_KEY: &str = "service-key-123";
static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
    prev: Vec<(String, Option<String>)>,
}

impl EnvGuard {
    fn set(vars: &[(&str, Option<&str>)]) -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut prev = Vec::new();
        for (k, v) in vars {
            prev.push(((*k).to_string(), std::env::var(k).ok()));
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
        Self { _lock: lock, prev }
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (k, v) in &self.prev {
            unsafe {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

fn base_config() -> ApiConfig {
    ApiConfig {
        auth_mode: AuthMode::Unified,
        jwt: JwtConfig {
            secret: HMAC_SECRET.into(),
            algorithm: "HS256".into(),
            audience: "portal".into(),
        },
        service_api_key: Some(SERVICE_KEY.into()),
        allow_unauth_local_dev: false,
        allow_privileged_service_actor: false,
        is_production: false,
        portal_config_path: None,
        strict_workspace_rbac: false,
        default_memory_service_url: "http://127.0.0.1:8001".into(),
        memory_url_allowlist: vec![],
        request_timeout: Duration::from_secs(5),
        max_body_bytes: 4 * 1024 * 1024,
        max_concurrency: 128,
        gateway_parity: GatewayParityConfig {
            enable_portal: false,
            enable_chat: false,
            enable_full_chain: false,
            enable_portal_shell: false,
            runtime_dir: None,
        },
    }
}

async fn spawn_configured<F>(mut cfg: ApiConfig, configure: F) -> (String, tempfile::TempDir)
where
    F: FnOnce(&mut AppState),
{
    let dir = tempfile::tempdir().unwrap();
    let portal_cfg_path = dir.path().join("portal_config.json");
    std::fs::write(
        &portal_cfg_path,
        r#"{
        "workspaces": {
            "tenantA": {
                "w1": {"id":"w1","owner":"alice"},
                "w2": {"id":"w2","owner":"alice"},
                "ws_default": {"id":"ws_default","owner":"tenantA"}
            }
        },
        "workspace_members": {
            "tenantA": {
                "w1": [{"user_id":"alice","role":"owner"}],
                "w2": [{"user_id":"alice","role":"owner"}]
            }
        }
    }"#,
    )
    .unwrap();
    cfg.portal_config_path = Some(portal_cfg_path);
    let backend = Arc::new(
        LocalFileBackend::new(LocalConfig {
            file_root: dir.path().join("mem"),
            rebuild_enabled: true,
            neo4j_url: None,
        })
        .unwrap(),
    );
    let mut state = AppState::new(MemoryBackendHandle::Local(backend), cfg);
    configure(&mut state);
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), dir)
}

fn hs_token(sub: &str, tenant: &str, ws_claim: Option<&str>, secret: &str, alg: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let mut claims = json!({
        "sub": sub, "tenant_id": tenant, "aud": "portal",
        "iat": now, "exp": now + 3600, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    if let Some(w) = ws_claim {
        claims["workspace_id"] = json!(w);
    }
    let algorithm = match alg {
        "HS384" => jsonwebtoken::Algorithm::HS384,
        "HS512" => jsonwebtoken::Algorithm::HS512,
        _ => jsonwebtoken::Algorithm::HS256,
    };
    jsonwebtoken::encode(
        &jsonwebtoken::Header::new(algorithm),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(secret.as_bytes()),
    )
    .unwrap()
}

async fn post(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    key: Option<&str>,
    ws: Option<&str>,
    body: &Value,
) -> (u16, Value) {
    let mut r = client.post(url).json(body);
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    if let Some(k) = key {
        r = r.header("x-agent-memory-service-key", k);
    }
    if let Some(w) = ws {
        r = r.header("x-workspace-id", w);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    let v: Value = resp.json().await.unwrap_or(Value::Null);
    (status, v)
}

async fn get_status(client: &reqwest::Client, url: &str, token: Option<&str>) -> u16 {
    let mut r = client.get(format!("{url}/v1/memory/status"));
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    r.send().await.unwrap().status().as_u16()
}

#[tokio::test]
async fn max_body_bytes_honored_exactly_and_from_env_default() {
    {
        let _env = EnvGuard::set(&[("AMF_MAX_BODY_BYTES", None)]);
        assert_eq!(ApiConfig::from_env().max_body_bytes, 4 * 1024 * 1024);
    }
    {
        let _env = EnvGuard::set(&[("AMF_MAX_BODY_BYTES", Some("0"))]);
        assert_eq!(ApiConfig::from_env().max_body_bytes, 4 * 1024 * 1024);
    }
    {
        let _env = EnvGuard::set(&[("AMF_MAX_BODY_BYTES", Some("not-a-number"))]);
        assert_eq!(ApiConfig::from_env().max_body_bytes, 4 * 1024 * 1024);
    }
    {
        let _env = EnvGuard::set(&[("AMF_MAX_BODY_BYTES", Some("65536"))]);
        assert_eq!(ApiConfig::from_env().max_body_bytes, 65536);
    }

    // Router enforces configured max_body_bytes directly (no 8 MiB floor).
    let mut cfg = base_config();
    cfg.max_body_bytes = 2048;
    let (url, _dir) = spawn_configured(cfg, |_| {}).await;
    let c = reqwest::Client::new();
    let tok = hs_token("alice", "tenantA", None, HMAC_SECRET, "HS256");

    // ~8 KiB body must be rejected with HTTP 413 Payload Too Large.
    let big_pad = "a".repeat(8192);
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&tok),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": big_pad}),
    )
    .await;
    assert_eq!(
        s, 413,
        "expected 413 for 8 KiB body with 2048 max_body_bytes"
    );

    // Small body passes (200).
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&tok),
        None,
        Some("w1"),
        &json!({"tier": "semantic", "content": "short body under 2KB"}),
    )
    .await;
    assert_eq!(s, 200, "small body must pass: {body}");
}

fn gen_rsa_pair() -> (String, String) {
    let priv_out = std::process::Command::new("openssl")
        .args([
            "genpkey",
            "-algorithm",
            "RSA",
            "-pkeyopt",
            "rsa_keygen_bits:2048",
        ])
        .output()
        .expect("openssl genpkey rsa");
    assert!(priv_out.status.success());
    let priv_pem = String::from_utf8(priv_out.stdout).unwrap();
    let pub_pem = openssl_pipe(&["pkey", "-pubout"], priv_pem.as_bytes());
    (priv_pem, pub_pem)
}

fn openssl_pipe(args: &[&str], input: &[u8]) -> String {
    use std::io::Write;
    let mut child = std::process::Command::new("openssl")
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn openssl");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input)
        .expect("write openssl stdin");
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap()
}

fn gen_ec_pair() -> (String, String) {
    let sec1 = std::process::Command::new("openssl")
        .args(["ecparam", "-name", "prime256v1", "-genkey", "-noout"])
        .output()
        .expect("openssl ecparam");
    assert!(sec1.status.success());
    let priv_pem = openssl_pipe(&["pkcs8", "-topk8", "-nocrypt"], &sec1.stdout);
    let pub_pem = openssl_pipe(&["pkey", "-pubout"], priv_pem.as_bytes());
    (priv_pem, pub_pem)
}

fn sign_asym(alg: &str, pem: &str, sub: &str, tenant: &str) -> String {
    let now = chrono::Utc::now().timestamp();
    let claims = json!({
        "sub": sub, "tenant_id": tenant, "aud": "portal",
        "iat": now, "exp": now + 3600, "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    let (algorithm, key) = match alg {
        "RS256" => (
            jsonwebtoken::Algorithm::RS256,
            jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        ),
        "RS384" => (
            jsonwebtoken::Algorithm::RS384,
            jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        ),
        "RS512" => (
            jsonwebtoken::Algorithm::RS512,
            jsonwebtoken::EncodingKey::from_rsa_pem(pem.as_bytes()).unwrap(),
        ),
        "ES256" => (
            jsonwebtoken::Algorithm::ES256,
            jsonwebtoken::EncodingKey::from_ec_pem(pem.as_bytes()).unwrap(),
        ),
        _ => panic!("unsupported alg {alg}"),
    };
    jsonwebtoken::encode(&jsonwebtoken::Header::new(algorithm), &claims, &key).unwrap()
}

#[tokio::test]
async fn asymmetric_jwt_rs256_rs384_rs512_es256_verification() {
    let (rsa_priv, rsa_pub) = gen_rsa_pair();
    let (other_rsa_priv, _) = gen_rsa_pair();
    let (ec_priv, ec_pub) = gen_ec_pair();

    let key_dir = tempfile::tempdir().unwrap();
    let rsa_pub_path = key_dir.path().join("rsa_pub.pem");
    std::fs::write(&rsa_pub_path, &rsa_pub).unwrap();
    let ec_pub_path = key_dir.path().join("ec_pub.pem");
    std::fs::write(&ec_pub_path, &ec_pub).unwrap();

    let c = reqwest::Client::new();

    for alg in ["RS256", "RS384", "RS512"] {
        for secret in [
            rsa_pub.clone(),
            rsa_pub_path.to_string_lossy().to_string(),
            rsa_priv.clone(),
        ] {
            let mut cfg = base_config();
            cfg.jwt.algorithm = alg.into();
            cfg.jwt.secret = secret;
            let (url, _dir) = spawn_configured(cfg, |_| {}).await;
            let tok = sign_asym(alg, &rsa_priv, "alice", "tenantA");
            assert_eq!(
                get_status(&c, &url, Some(&tok)).await,
                200,
                "{alg} token with matching PEM key must be accepted"
            );

            // HS256-signed token under RS* config must be rejected (401).
            let hs = hs_token("alice", "tenantA", None, HMAC_SECRET, "HS256");
            assert_eq!(
                get_status(&c, &url, Some(&hs)).await,
                401,
                "{alg} server must reject HS256 token"
            );

            // Token signed by a different RSA key must be rejected.
            if alg == "RS256" {
                let wrong_tok = sign_asym("RS256", &other_rsa_priv, "alice", "tenantA");
                assert_eq!(
                    get_status(&c, &url, Some(&wrong_tok)).await,
                    401,
                    "token signed by another RSA key must be rejected"
                );
            }
        }
    }

    for secret in [
        ec_pub.clone(),
        ec_pub_path.to_string_lossy().to_string(),
        ec_priv.clone(),
    ] {
        let mut cfg = base_config();
        cfg.jwt.algorithm = "ES256".into();
        cfg.jwt.secret = secret;
        let (url, _dir) = spawn_configured(cfg, |_| {}).await;
        let tok = sign_asym("ES256", &ec_priv, "alice", "tenantA");
        assert_eq!(
            get_status(&c, &url, Some(&tok)).await,
            200,
            "ES256 token with matching PEM key must be accepted"
        );

        // HS256-signed token under ES256 config must be rejected.
        let hs = hs_token("alice", "tenantA", None, HMAC_SECRET, "HS256");
        assert_eq!(get_status(&c, &url, Some(&hs)).await, 401);

        // RS256 token under ES256 config must be rejected.
        let rs_tok = sign_asym("RS256", &rsa_priv, "alice", "tenantA");
        assert_eq!(get_status(&c, &url, Some(&rs_tok)).await, 401);
    }
}

#[tokio::test]
async fn jwt_body_workspace_ignored_header_wins_and_tier_case_normalized() {
    let (url, _dir) = spawn_configured(base_config(), |_| {}).await;
    let c = reqwest::Client::new();
    let alice = hs_token("alice", "tenantA", None, HMAC_SECRET, "HS256");

    // Seed secret semantic memory in alice's w2 workspace.
    let (s, _) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w2"),
        &json!({"tier":"semantic","content":"w2_only_secret_canary_7722"}),
    )
    .await;
    assert_eq!(s, 200);

    // 1. Header x-workspace-id: w1, body workspace_id: "w2" on write -> MUST write to w1 (and tenant from JWT).
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "tier":"semantic", "content":"w1 header scoped memory item",
            "workspace_id":"w2", "tenant_id":"evil_tenant"
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");

    // Search w2 (body claims w1 and evil_tenant) -> must NOT find it.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice),
        None,
        Some("w2"),
        &json!({"query":"header scoped memory", "workspace_id":"w1", "tenant_id":"evil_tenant"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(
        body["data"]["hits"].as_array().unwrap().len(),
        0,
        "header workspace w2 must win over body workspace_id w1: {body}"
    );

    // Search w1 (body says w2 and evil_tenant) -> MUST find it in w1/tenantA.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"query":"header scoped memory", "workspace_id":"w2", "tenant_id":"evil_tenant"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    let hits = body["data"]["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        1,
        "header w1 + tenantA must find written item: {body}"
    );
    assert_eq!(hits[0]["metadata"]["tenant_id"], json!("tenantA"));
    assert_eq!(hits[0]["metadata"]["workspace_id"], json!("w1"));

    // Header w1 search with body workspace_id="w2" must NOT return w2's secret content.
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({"query":"w2_only_secret_canary_7722", "workspace_id":"w2"}),
    )
    .await;
    assert_eq!(s, 200);
    assert_eq!(body["data"]["hits"].as_array().unwrap().len(), 0);

    // Token workspace claim when no header is present is also immune to body override.
    let alice_claim_w1 = hs_token("alice", "tenantA", Some("w1"), HMAC_SECRET, "HS256");
    let (s, body) = post(
        &c,
        &format!("{url}/v1/memory/search"),
        Some(&alice_claim_w1),
        None,
        None,
        &json!({"query":"w2_only_secret_canary_7722", "workspace_id":"w2"}),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert_eq!(body["data"]["hits"].as_array().unwrap().len(), 0);

    // 2. Private-tier case/whitespace normalization on read/write/retrieve.
    let (url2, dir2) = spawn_configured(base_config(), |_| {}).await;
    let cfg_path = dir2.path().join("portal_config.json");
    let mut pc: Value = serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
    pc["workspace_members"]["tenantA"]["w1"]
        .as_array_mut()
        .unwrap()
        .push(json!({"user_id":"bob","role":"member"}));
    std::fs::write(&cfg_path, serde_json::to_string(&pc).unwrap()).unwrap();

    let bob = hs_token("bob", "tenantA", None, HMAC_SECRET, "HS256");
    let (s, _) = post(
        &c,
        &format!("{url2}/v1/memory/write"),
        Some(&alice),
        None,
        Some("w1"),
        &json!({
            "tier":"stm", "scope":"user", "conversation_id":"conv_private_1",
            "content":"alice private stm secret",
            "metadata":{"stm_summary":{"final_answer":"ALICE_STM_SECRET_TEXT"}}
        }),
    )
    .await;
    assert_eq!(s, 200);

    for tier in ["Preferences", " preferences ", "STM", " stm "] {
        let (s, body) = post(
            &c,
            &format!("{url2}/v1/memory/read"),
            Some(&bob),
            None,
            Some("w1"),
            &json!({"tier": tier, "user_id":"alice"}),
        )
        .await;
        assert_eq!(
            s, 403,
            "read tier={tier:?} cross-user must return 403, got {s}: {body}"
        );
        assert_eq!(body["detail"], json!("preference user scope denied"));

        let mut wb = json!({"tier": tier, "scope":"user", "content":"spoof", "user_id":"alice"});
        if tier.to_lowercase().contains("stm") {
            wb["conversation_id"] = json!("conv_x");
        }
        let (s, body) = post(
            &c,
            &format!("{url2}/v1/memory/write"),
            Some(&bob),
            None,
            Some("w1"),
            &wb,
        )
        .await;
        assert_eq!(
            s, 403,
            "write tier={tier:?} cross-user must return 403, got {s}: {body}"
        );
        assert_eq!(body["detail"], json!("memory user scope denied"));
    }

    // The removed `wm`/`graph` memory tiers are rejected with 422 (case/whitespace normalized)
    // on read, write, search and retrieve for JWT callers as well.
    for tier in ["WM", " wm ", "Graph", " graph "] {
        let expected = format!("Unsupported tier: {}", tier.trim().to_lowercase());
        let (s, body) = post(
            &c,
            &format!("{url2}/v1/memory/read"),
            Some(&bob),
            None,
            Some("w1"),
            &json!({"tier": tier, "user_id":"alice"}),
        )
        .await;
        assert_eq!(s, 422, "read tier={tier:?} must be 422, got {s}: {body}");
        assert_eq!(body["detail"], json!(expected));
        let (s, body) = post(
            &c,
            &format!("{url2}/v1/memory/write"),
            Some(&bob),
            None,
            Some("w1"),
            &json!({"tier": tier, "scope":"user", "content":"spoof"}),
        )
        .await;
        assert_eq!(s, 422, "write tier={tier:?} must be 422, got {s}: {body}");
        assert_eq!(body["detail"], json!(expected));
        let (s, body) = post(
            &c,
            &format!("{url2}/v1/memory/search"),
            Some(&bob),
            None,
            Some("w1"),
            &json!({"query": "spoof", "tiers": [tier]}),
        )
        .await;
        assert_eq!(
            s, 422,
            "search tiers=[{tier:?}] must be 422, got {s}: {body}"
        );
        assert_eq!(body["detail"], json!(expected));
    }

    // Retrieve with queries[].tier = " STM " must overwrite user_id to caller (bob) and never return alice's STM.
    let (s, body) = post(
        &c,
        &format!("{url2}/v1/memory/retrieve"),
        Some(&bob),
        None,
        Some("w1"),
        &json!({
            "queries":[{
                "name":"q1", "kind":"read", "tier":" STM ",
                "user_id":"alice", "conversation_id":"conv_private_1"
            }]
        }),
    )
    .await;
    assert_eq!(s, 200, "{body}");
    assert!(
        !body.to_string().contains("ALICE_STM_SECRET_TEXT"),
        "retrieve leaked alice STM via mixed-case tier: {body}"
    );
}

#[tokio::test]
async fn retrieve_timeout_ms_cap_is_15000_matching_byrag_max_retrieve_timeout() {
    let (url, _dir) = spawn_configured(base_config(), |_| {}).await;
    let c = reqwest::Client::new();
    // 15000 is accepted by schema validation (matches BY_RAG MAX_RETRIEVE_TIMEOUT_MS=15000).
    let (s_ok, b_ok) = post(
        &c,
        &format!("{url}/v1/memory/retrieve"),
        None,
        Some(SERVICE_KEY),
        Some("w1"),
        &json!({
            "tenant_id": "t1", "workspace_id": "w1",
            "timeout_ms": 15000,
            "queries": [{"name": "q1", "kind": "search", "query": "nonexistent_keyword_zz", "top_k": 1}]
        }),
    )
    .await;
    assert_eq!(s_ok, 200, "timeout_ms=15000 must not 422: {b_ok}");

    // 15001 and 0 exceed the allowed 1..=15000 range -> 422.
    for bad in [0u64, 15_001] {
        let (s_bad, _) = post(
            &c,
            &format!("{url}/v1/memory/retrieve"),
            None,
            Some(SERVICE_KEY),
            Some("w1"),
            &json!({
                "tenant_id": "t1", "workspace_id": "w1",
                "timeout_ms": bad,
                "queries": [{"name": "q1", "kind": "search", "query": "x", "top_k": 1}]
            }),
        )
        .await;
        assert_eq!(s_bad, 422, "timeout_ms={bad} must be rejected with 422");
    }
}

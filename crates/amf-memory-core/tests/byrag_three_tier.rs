//! Comprehensive 3-tier + bitemporal contract tests for the `profile=byrag` HTTP backend.
//!
//! Every test runs against a hermetic local `axum` mock of `byrag-mem` bound to an
//! ephemeral `127.0.0.1:0` port. The mock records every inbound request body so tests can
//! assert the exact outbound JSON contract, and returns controlled responses.

use amf_contract::{
    MemoryBackend, ReadRequest, RetrieveQuery, RetrieveRequest, SearchRequest, WriteRequest,
};
use amf_memory_core::canonical::{PREFERENCES_DATA_KEYS, SEMANTIC_DATA_KEYS, STM_DATA_KEYS};
use amf_memory_core::ByragHttpBackend;
use axum::{
    extract::State,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn iso(epoch: i64) -> String {
    chrono::DateTime::from_timestamp(epoch, 0)
        .unwrap()
        .format("%Y-%m-%dT%H:%M:%SZ")
        .to_string()
}

#[derive(Clone)]
struct MockState {
    /// (path, body) recorded for every inbound call.
    calls: Arc<Mutex<Vec<(String, Value)>>>,
    /// Optional fixed HTTP status + JSON body returned for every POST.
    forced: Arc<Mutex<Option<(u16, Value)>>>,
    /// Programmable responder: receives (path, body) and returns (status, body).
    responder: Arc<Mutex<Option<ResponderFn>>>,
}

type ResponderFn = Arc<dyn Fn(&str, &Value) -> (u16, Value) + Send + Sync>;

impl Default for MockState {
    fn default() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            forced: Arc::new(Mutex::new(None)),
            responder: Arc::new(Mutex::new(None)),
        }
    }
}

impl MockState {
    fn set_responder(&self, f: impl Fn(&str, &Value) -> (u16, Value) + Send + Sync + 'static) {
        *self.responder.lock().unwrap() = Some(Arc::new(f));
    }
    fn set_forced(&self, status: u16, body: Value) {
        *self.forced.lock().unwrap() = Some((status, body));
    }
    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
    fn last_body(&self) -> Value {
        self.calls
            .lock()
            .unwrap()
            .last()
            .expect("at least one upstream call")
            .1
            .clone()
    }
    fn bodies_for(&self, path: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, b)| b.clone())
            .collect()
    }
}

async fn mock_dispatch(
    State(s): State<MockState>,
    uri: axum::http::Uri,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let path = uri.path().to_string();
    s.calls.lock().unwrap().push((path.clone(), body.clone()));
    if let Some((status, resp)) = s.forced.lock().unwrap().clone() {
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(resp),
        );
    }
    let responder = s.responder.lock().unwrap().clone();
    if let Some(f) = responder {
        let (status, resp) = f(&path, &body);
        return (
            StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
            Json(resp),
        );
    }
    // Default healthy mock behavior.
    let data = match path.as_str() {
        "/v1/memory/write" => json!({
            "entry_id": "upstream-e1",
            "path": "memory/2027-01-02.md",
            "line_start": 3,
            "created_at": "2027-01-02T00:00:00+00:00"
        }),
        "/v1/memory/search" => json!({"hits": []}),
        "/v1/memory/read" => Value::Null,
        "/v1/memory/retrieve" => json!({"results": []}),
        "/v1/memory/stats" => json!({"entries": 0, "by_tier": {}}),
        _ => json!({}),
    };
    (
        StatusCode::OK,
        Json(json!({"status": "success", "data": data})),
    )
}

async fn spawn_mock(state: MockState) -> String {
    let app = Router::new()
        .route("/v1/memory/write", post(mock_dispatch))
        .route("/v1/memory/search", post(mock_dispatch))
        .route("/v1/memory/read", post(mock_dispatch))
        .route("/v1/memory/retrieve", post(mock_dispatch))
        .route("/v1/memory/stats", post(mock_dispatch))
        .route(
            "/v1/memory/status",
            get(|| async { Json(json!({"status": "success", "data": {"backend": "mock"}})) }),
        )
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

fn backend(url: &str, fail_open_read: bool, fail_open_search: bool) -> ByragHttpBackend {
    ByragHttpBackend::new(
        reqwest::Client::builder()
            .pool_max_idle_per_host(4)
            .build()
            .unwrap(),
        url.to_string(),
        Some("test-service-key".into()),
        Duration::from_millis(800),
        1,
        fail_open_read,
        fail_open_search,
    )
    .unwrap()
}

fn write_req(tier: &str, content: &str) -> WriteRequest {
    WriteRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: tier.into(),
        scope: "project".into(),
        content: content.into(),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    }
}

fn semantic_write() -> WriteRequest {
    let mut req = write_req("semantic", "Postgres is the primary database");
    req.data = Some(json!({
        "text": "Postgres is the primary database",
        "category": "decision",
        "tags": ["db", "postgres"],
        "importance": 0.9,
        "source": "chat",
        "occurred_at": "2027-01-01T10:00:00Z",
        "valid_from": "2026-12-01T00:00:00Z",
        "valid_until": "2026-12-31T00:00:00Z",
        "relationship": {"subject": "orders", "relation": "depends on", "object": "postgres"}
    }));
    req.supersedes = Some(vec!["old-entry-1".into()]);
    req.auto_supersede = Some(true);
    req.actor_role = Some("service".into());
    req.user_id = Some("alice".into());
    req
}

fn key_set(v: &Value) -> Vec<String> {
    let mut keys: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    keys
}

fn assert_data_keys(data: &Value, expected: &[&str]) {
    let obj = data.as_object().expect("data must be an object");
    let mut want: Vec<String> = expected.iter().map(|s| s.to_string()).collect();
    want.sort();
    assert_eq!(
        obj.len(),
        expected.len(),
        "data must have exactly {} keys, got {:?}",
        expected.len(),
        key_set(data)
    );
    assert_eq!(key_set(data), want);
}

// ---------------------------------------------------------------------------
// 1. Tier allowlist & 422 parity (no upstream call, never fail-open)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn write_rejects_wm_and_graph_tiers_locally_without_upstream_call() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    for tier in ["wm", "graph"] {
        let err = b.write(write_req(tier, "x")).await.unwrap_err();
        assert_eq!(err.status, 422, "tier {tier} must be 422");
        assert!(err.detail.contains("Unsupported tier"), "{}", err.detail);
    }
    // target: "wm" / "graph" on a canonical tier -> 422 too.
    let mut req = write_req("semantic", "hello");
    req.target = Some("wm".into());
    let err = b.write(req).await.unwrap_err();
    assert_eq!(err.status, 422);
    let mut req = write_req("semantic", "hello");
    req.target = Some("graph".into());
    assert_eq!(b.write(req).await.unwrap_err().status, 422);

    // Blank semantic text -> 422 locally as well.
    let err = b.write(write_req("semantic", "   ")).await.unwrap_err();
    assert_eq!(err.status, 422);

    assert_eq!(
        state.call_count(),
        0,
        "rejected writes must never reach upstream byrag-mem"
    );
}

#[tokio::test]
async fn write_private_owner_cross_user_forbidden_locally_without_upstream_call() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    let mut req = write_req("preferences", "theme: dark");
    req.key = Some("theme".into());
    req.user_id = Some("bob".into());
    req.actor_user_id = Some("alice".into());
    let err = b.write(req).await.unwrap_err();
    assert_eq!(err.status, 403, "cross-user private write must be 403");
    assert_eq!(state.call_count(), 0);
}

#[tokio::test]
async fn read_rejects_wm_graph_and_bad_timestamps_even_with_fail_open() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    for tier in ["wm", "graph"] {
        let mut req = ReadRequest {
            tenant_id: "tenant1".into(),
            workspace_id: "ws1".into(),
            tier: tier.into(),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        };
        req.task_id = Some("task-1".into());
        let err = b.read(req).await.unwrap_err();
        assert_eq!(
            err.status, 422,
            "read tier={tier} must be 422 even with fail_open"
        );
    }
    let mut bad = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "semantic".into(),
        as_of: Some(json!("not-a-timestamp")),
        ..Default::default()
    };
    assert_eq!(b.read(bad.clone()).await.unwrap_err().status, 422);
    bad.as_of = None;
    bad.valid_at = Some(json!("also bad"));
    assert_eq!(b.read(bad).await.unwrap_err().status, 422);
    assert_eq!(state.call_count(), 0);
}

#[tokio::test]
async fn search_rejects_wm_graph_tiers_and_bad_timestamps_even_with_fail_open() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    for tiers in [
        vec!["wm".to_string()],
        vec!["graph".to_string()],
        vec!["semantic".into(), "wm".into()],
    ] {
        let req = SearchRequest {
            tenant_id: "tenant1".into(),
            workspace_id: "ws1".into(),
            query: "q".into(),
            top_k: 5,
            tiers: Some(tiers),
            ..Default::default()
        };
        let err = b.search(req).await.unwrap_err();
        assert_eq!(
            err.status, 422,
            "search tiers with wm/graph must be 422 even with fail_open"
        );
    }
    let bad = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "q".into(),
        top_k: 5,
        valid_at: Some(json!("nope")),
        ..Default::default()
    };
    assert_eq!(b.search(bad).await.unwrap_err().status, 422);
    assert_eq!(state.call_count(), 0);
}

// ---------------------------------------------------------------------------
// 2. Outbound /write body
// ---------------------------------------------------------------------------

#[tokio::test]
async fn write_sends_canonical_data_mirrored_metadata_and_top_level_fields() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let mut req = semantic_write();
    let mut meta = Map::new();
    meta.insert("id".into(), json!("caller-supplied-id"));
    meta.insert("business_tag".into(), json!("ticket-42"));
    req.metadata = meta;
    req.ttl_s = None;

    let resp = b.write(req).await.unwrap();
    let calls = state.bodies_for("/v1/memory/write");
    assert_eq!(calls.len(), 1);
    let body = &calls[0];

    assert_eq!(body["tenant_id"], "tenant1");
    assert_eq!(body["workspace_id"], "ws1");
    assert_eq!(body["tier"], "semantic");
    assert_eq!(body["scope"], "project");
    assert_eq!(body["content"], "Postgres is the primary database");
    assert_eq!(body["target"], "daily");
    assert_eq!(body["user_id"], "alice");
    assert_eq!(body["actor_user_id"], "alice");
    assert_eq!(body["actor_role"], "service");
    assert!(
        body.get("task_id").is_none(),
        "task_id must not be routed top-level"
    );

    // Outbound `data` and `metadata` carry caller RAW inputs so `byrag-mem` computes identical
    // canonical normalization and `format_repaired` audit as `simple` `normalize_write`.
    assert_eq!(body["data"]["text"], "Postgres is the primary database");
    assert_eq!(body["data"]["category"], "decision");
    assert_eq!(body["data"]["tags"], json!(["db", "postgres"]));
    assert_eq!(body["data"]["importance"], json!(0.9));
    assert_eq!(body["data"]["source"], "chat");
    assert_eq!(body["data"]["relationship"]["subject"], "orders");
    assert_eq!(body["data"]["relationship"]["object"], "postgres");
    assert_eq!(body["data"]["valid_from"], "2026-12-01T00:00:00Z");
    assert_eq!(body["data"]["valid_until"], "2026-12-31T00:00:00Z");
    assert_eq!(body["supersedes"], json!(["old-entry-1"]));

    // Entry-id isolation on outbound metadata.id, caller id preserved in client_id; business keys preserved.
    let m = &body["metadata"];
    assert_eq!(m["business_tag"], "ticket-42");
    let fresh_id = m["id"].as_str().unwrap();
    assert_ne!(fresh_id, "caller-supplied-id");
    assert_eq!(fresh_id.len(), 32, "fresh id is a simple UUID hex");
    assert_eq!(m["client_id"], "caller-supplied-id");

    assert_eq!(body["valid_from"], "2026-12-01T00:00:00Z");
    assert_eq!(body["valid_until"], "2026-12-31T00:00:00Z");
    assert_eq!(body["supersedes"], json!(["old-entry-1"]));
    assert_eq!(body["auto_supersede"], json!(true));

    // Write response enriched: upstream fields preserved, superseded normalized, canonical data.
    assert_eq!(resp["entry_id"], "upstream-e1");
    assert_eq!(resp["path"], "memory/2027-01-02.md");
    assert_eq!(resp["line_start"], 3);
    assert_eq!(resp["created_at"], "2027-01-02T00:00:00+00:00");
    assert_eq!(resp["superseded"], json!([]));
    assert_data_keys(&resp["data"], &SEMANTIC_DATA_KEYS);
    assert_eq!(resp["data"]["entry_id"], "upstream-e1");
    assert_eq!(resp["data"]["text"], "Postgres is the primary database");
    assert_eq!(
        resp["data"]["relationship"],
        json!({"subject": "orders", "relation": "depends_on", "object": "postgres"})
    );
    assert_eq!(
        resp["data"]["relationship"],
        json!({"subject": "orders", "relation": "depends_on", "object": "postgres"})
    );
}

#[tokio::test]
async fn write_auto_supersede_only_sent_when_true() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    // None -> omitted.
    let mut req = write_req("semantic", "fact one");
    req.auto_supersede = None;
    b.write(req).await.unwrap();
    assert!(state.last_body().get("auto_supersede").is_none());

    // Some(false) -> omitted.
    let mut req = write_req("semantic", "fact two");
    req.auto_supersede = Some(false);
    b.write(req).await.unwrap();
    assert!(state.last_body().get("auto_supersede").is_none());

    // Some(true) -> present.
    let mut req = write_req("semantic", "fact three");
    req.auto_supersede = Some(true);
    b.write(req).await.unwrap();
    assert_eq!(state.last_body()["auto_supersede"], json!(true));
}

#[tokio::test]
async fn write_preferences_and_stm_send_clean_canonical_shapes() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    // Preferences: numeric value stays a number; owner resolved from actor.
    let mut pref = write_req("preferences", "");
    pref.key = Some("page-size".into());
    pref.value = Some(json!(15));
    pref.actor_role = Some("user".into());
    let resp = b.write(pref).await.unwrap();
    let body = state.last_body();
    assert_eq!(body["tier"], "preferences");
    assert_eq!(body["target"], "preferences");
    assert_eq!(body["key"], "page_size");
    assert_eq!(body["user_id"], "alice");
    assert_eq!(body["value"], json!(15), "native number preserved");
    assert!(
        body.get("data").is_none(),
        "caller did not supply data object"
    );
    assert_data_keys(&resp["data"], &PREFERENCES_DATA_KEYS);
    assert_eq!(resp["data"]["value"], json!(15));
    assert_eq!(resp["data"]["entry_id"], "upstream-e1");

    // STM: metadata carries stm_summary + mirrored summary/content.
    let mut stm = write_req("stm", "we talked about launch");
    stm.conversation_id = Some("conv-1".into());
    stm.data = Some(json!({
        "summary": "we talked about launch",
        "covers_from_turn": 3,
        "covers_to_turn": 5,
        "round_id": "2",
        "key_points": ["launch moved to friday"]
    }));
    stm.actor_role = Some("user".into());
    let resp = b.write(stm).await.unwrap();
    let body = state.last_body();
    assert_eq!(body["tier"], "stm");
    assert_eq!(body["target"], "stm");
    assert_eq!(body["conversation_id"], "conv-1");
    assert_eq!(body["user_id"], "alice");
    assert_eq!(body["data"]["summary"], "we talked about launch");
    assert_eq!(body["data"]["covers_from_turn"], json!(3));
    assert_eq!(body["data"]["covers_to_turn"], json!(5));
    assert_eq!(body["conversation_id"], "conv-1");
    assert_data_keys(&resp["data"], &STM_DATA_KEYS);
    assert_eq!(resp["data"]["covers_to_turn"], json!(5));
}

#[tokio::test]
async fn write_response_maps_superseded_entry_ids_and_keeps_upstream_data() {
    let state = MockState::default();
    state.set_responder(|path, _body| {
        if path == "/v1/memory/write" {
            (
                200,
                json!({"status": "success", "data": {
                    "entry_id": "new-e2",
                    "path": "memory/2027-01-02.md",
                    "line_start": 9,
                    "created_at": "2027-01-02T01:02:03Z",
                    "superseded_entry_ids": ["old-a", "old-b"],
                    "data": {"text": "replacement fact", "category": "fact"}
                }}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let resp = b
        .write(write_req("semantic", "replacement fact"))
        .await
        .unwrap();
    assert_eq!(resp["entry_id"], "new-e2");
    assert_eq!(resp["line_start"], 9);
    assert_eq!(resp["superseded"], json!(["old-a", "old-b"]));
    assert_eq!(resp["superseded_entry_ids"], json!(["old-a", "old-b"]));
    assert_data_keys(&resp["data"], &SEMANTIC_DATA_KEYS);
    assert_eq!(resp["data"]["entry_id"], "new-e2");
    assert_eq!(resp["data"]["text"], "replacement fact");
}

#[tokio::test]
async fn write_403_supersedes_precheck_propagates_as_403_without_retry() {
    let state = MockState::default();
    state.set_forced(
        403,
        json!({"detail": "cannot supersede another user's entry"}),
    );
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    let mut req = write_req("semantic", "new fact");
    req.supersedes = Some(vec!["someone-elses-entry".into()]);
    let err = b.write(req).await.unwrap_err();
    assert_eq!(
        err.status, 403,
        "upstream 403 must propagate as 403 (not 502)"
    );
    assert_eq!(err.detail, "cannot supersede another user's entry");
    assert_eq!(
        state.call_count(),
        1,
        "writes are non-idempotent: a 403 must not be retried"
    );
}

// ---------------------------------------------------------------------------
// 3. Search normalization
// ---------------------------------------------------------------------------

fn mixed_search_hits() -> Vec<Value> {
    let now = now_epoch();
    vec![
        // canonical semantic, fresh
        json!({
            "score": 0.95, "snippet": "raw", "path": "memory/2027-01-02.md", "line": 4,
            "entry_id": "sem-1", "tier": "semantic", "scope": "project", "memory_kind": "semantic_fact",
            "created_at": "2027-01-02T00:00:00Z",
            "metadata": {
                "text": "Service A depends on Postgres", "category": "fact", "tags": ["arch"],
                "importance": 0.8, "source": "api", "user_id": "alice",
                "relationship": {"subject": "service A", "relation": "depends_on", "object": "postgres"},
                "recorded_at": iso(now - 100), "created_at": iso(now - 100),
                "expires_at": iso(now + 86400)
            }
        }),
        // legacy wm hit -> dropped
        json!({"score": 0.9, "snippet": "legacy wm", "tier": "wm", "entry_id": "wm-1", "metadata": {}}),
        // legacy graph hit -> dropped
        json!({"score": 0.85, "snippet": "legacy graph", "tier": "graph", "entry_id": "g-1", "metadata": {}}),
        // expired semantic -> dropped
        json!({
            "score": 0.8, "snippet": "expired", "tier": "semantic", "entry_id": "sem-exp",
            "metadata": {"text": "expired fact", "expires_at_s": now - 10}
        }),
        // superseded semantic -> dropped unless include_superseded
        json!({
            "score": 0.7, "snippet": "superseded", "tier": "semantic", "entry_id": "sem-old",
            "metadata": {"text": "old fact", "superseded_by": "sem-1"}
        }),
        // preferences hit, fresh, non-object value
        json!({
            "score": 0.6, "snippet": "raw", "path": "preferences/alice/theme.md", "line": 1,
            "entry_id": "pref-1", "tier": "preferences", "scope": "user",
            "metadata": {"key": "theme", "value": "dark", "type": "string", "user_id": "alice"}
        }),
        // stm hit, fresh
        json!({
            "score": 0.5, "snippet": "raw", "path": "stm/alice/conv-1.md", "line": 2,
            "entry_id": "stm-1", "tier": "stm", "scope": "project",
            "metadata": {"summary": "we agreed on friday launch", "covers_from_turn": 1, "covers_to_turn": 2,
                         "conversation_id": "conv-1", "user_id": "alice"}
        }),
    ]
}

#[tokio::test]
async fn search_defaults_to_canonical_tiers_overfetches_and_normalizes_hits() {
    let state = MockState::default();
    state.set_responder(|path, _b| {
        if path == "/v1/memory/search" {
            (
                200,
                json!({"status": "success", "data": {"hits": mixed_search_hits()}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "postgres".into(),
        top_k: 10,
        tiers: None,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();

    // Outbound body.
    let body = state.last_body();
    assert_eq!(
        body["tiers"],
        json!(["preferences", "semantic", "stm"]),
        "omitted tiers must be explicit canonical 3 to upstream"
    );
    assert_eq!(
        body["top_k"],
        json!(60),
        "over-fetch buffer max(10*5, 10+50)"
    );
    assert!(body.get("include_superseded").is_none());

    // Inbound: only canonical, fresh, non-superseded hits survive.
    let hits = out["hits"].as_array().unwrap();
    let ids: Vec<&str> = hits
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["sem-1", "pref-1", "stm-1"]);
    assert!(out.get("degraded").is_none());

    let sem = &hits[0];
    assert_eq!(sem["score"], json!(0.95));
    assert_eq!(sem["path"], "memory/2027-01-02.md");
    assert_eq!(sem["line"], json!(4));
    assert_eq!(sem["tier"], "semantic");
    assert_eq!(sem["scope"], "project");
    assert_eq!(sem["memory_kind"], "semantic_fact");
    assert_eq!(sem["created_at"], "2027-01-02T00:00:00Z");
    assert!(sem["metadata"].is_object());
    assert_eq!(
        sem["snippet"], "Service A depends on Postgres",
        "clean text, not raw JSON"
    );
    assert_data_keys(&sem["data"], &SEMANTIC_DATA_KEYS);
    assert_eq!(sem["data"]["entry_id"], "sem-1");
    assert_eq!(
        sem["data"]["relationship"],
        json!({"subject": "service A", "relation": "depends_on", "object": "postgres"})
    );
    assert_eq!(sem["metadata"]["relationship"], sem["data"]["relationship"]);

    let pref = &hits[1];
    assert_eq!(pref["tier"], "preferences");
    assert_data_keys(&pref["data"], &PREFERENCES_DATA_KEYS);
    assert_eq!(pref["data"]["key"], "theme");
    assert_eq!(pref["data"]["value"], "dark");
    assert_eq!(pref["snippet"], "theme: dark");

    let stm = &hits[2];
    assert_eq!(stm["tier"], "stm");
    assert_data_keys(&stm["data"], &STM_DATA_KEYS);
    assert_eq!(stm["snippet"], "we agreed on friday launch");
    assert_eq!(stm["data"]["covers_to_turn"], json!(2));
}

#[tokio::test]
async fn search_explicit_tiers_passed_through_and_results_truncated_to_top_k() {
    let state = MockState::default();
    let mut hits = mixed_search_hits();
    // add extra valid semantic hits so truncation is observable
    for i in 2..6 {
        hits.push(json!({
            "score": 0.5, "snippet": "raw", "tier": "semantic", "entry_id": format!("sem-extra-{i}"),
            "metadata": {"text": format!("extra fact {i}"), "recorded_at": iso(now_epoch() - 10)}
        }));
    }
    state.set_responder(move |path, _b| {
        if path == "/v1/memory/search" {
            (
                200,
                json!({"status": "success", "data": {"hits": hits.clone()}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "fact".into(),
        top_k: 2,
        tiers: Some(vec!["semantic".into()]),
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    assert_eq!(state.last_body()["tiers"], json!(["semantic"]));
    assert_eq!(state.last_body()["top_k"], json!(52), "max(2*5, 2+50)");
    let hits = out["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2, "truncated to requested top_k");
    assert!(hits.iter().all(|h| h["tier"] == "semantic"));
    for h in hits {
        assert_data_keys(&h["data"], &SEMANTIC_DATA_KEYS);
    }
}

#[tokio::test]
async fn search_accepts_bare_array_and_items_envelope() {
    let state = MockState::default();
    state.set_responder(|path, _b| {
        if path == "/v1/memory/search" {
            (
                200,
                json!({"status": "success", "data": [
                    {"score": 1.0, "snippet": "x", "tier": "semantic", "entry_id": "arr-1",
                     "metadata": {"text": "from array"}}
                ]}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "array".into(),
        top_k: 5,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let hits = out["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["data"]["text"], "from array");

    state.set_responder(|path, _b| {
        if path == "/v1/memory/search" {
            (
                200,
                json!({"status": "success", "data": {"items": [
                    {"score": 1.0, "snippet": "x", "tier": "preferences", "entry_id": "item-1",
                     "metadata": {"key": "lang", "value": "zh"}}
                ]}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "lang".into(),
        top_k: 5,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let hits = out["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["data"]["value"], "zh");
    assert_data_keys(&hits[0]["data"], &PREFERENCES_DATA_KEYS);
}

// ---------------------------------------------------------------------------
// 4. Bitemporal filters on search
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_as_of_valid_at_include_superseded_reach_upstream_and_apply_locally() {
    let t0 = 1_767_225_600i64; // 2026-01-01T00:00:00Z
    let t1 = t0 + 86_400; // 2026-01-02
    let t2 = t0 + 2 * 86_400; // 2026-01-03
    let hits = vec![
        json!({
            "score": 0.9, "tier": "semantic", "entry_id": "v1-old",
            "metadata": {"text": "version 1", "recorded_at": iso(t0), "valid_from": iso(t0), "valid_until": iso(t1)}
        }),
        json!({
            "score": 0.8, "tier": "semantic", "entry_id": "v2-new",
            "metadata": {"text": "version 2", "recorded_at": iso(t1), "valid_from": iso(t1), "superseded_by": "v3"}
        }),
        json!({
            "score": 0.7, "tier": "semantic", "entry_id": "v3-latest",
            "metadata": {"text": "version 3", "recorded_at": iso(t2), "valid_from": iso(t2)}
        }),
    ];
    let state = MockState::default();
    let hits_for_mock = hits.clone();
    state.set_responder(move |path, _b| {
        if path == "/v1/memory/search" {
            (
                200,
                json!({"status": "success", "data": {"hits": hits_for_mock.clone()}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    // as_of = t1 + 1h: only records recorded at/before that -> v1-old & v2-new; v2 is superseded -> dropped.
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "version".into(),
        top_k: 5,
        as_of: Some(json!(iso(t1 + 3600))),
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let body = state.last_body();
    assert_eq!(body["as_of"], iso(t1 + 3600), "as_of forwarded upstream");
    let ids: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["v1-old"],
        "v2-new is superseded, v3-latest recorded after as_of"
    );

    // include_superseded = true with as_of later -> all 3, superseded included.
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "version".into(),
        top_k: 5,
        include_superseded: true,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    assert_eq!(state.last_body()["include_superseded"], json!(true));
    assert_eq!(out["hits"].as_array().unwrap().len(), 3);

    // valid_at = t0 + 12h: inside v1's [valid_from, valid_until) window; v2/v3 not yet valid.
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "version".into(),
        top_k: 5,
        valid_at: Some(json!(iso(t0 + 43200))),
        include_superseded: true,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let body = state.last_body();
    assert_eq!(body["valid_at"], iso(t0 + 43200));
    let ids: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["v1-old"]);

    // valid_at = t1 + 1h: v1's valid_until has passed; v2 (valid_from t1) is valid; v3 not yet.
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "version".into(),
        top_k: 5,
        valid_at: Some(json!(iso(t1 + 3600))),
        include_superseded: true,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let ids: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["v2-new"], "v1 valid_until passed, v2 now valid");
}

// ---------------------------------------------------------------------------
// 5. entity / relation filters
// ---------------------------------------------------------------------------

#[tokio::test]
async fn search_entity_relation_forwarded_trimmed_and_applied_locally() {
    let hits = vec![
        json!({
            "score": 0.9, "tier": "semantic", "entry_id": "rel-a",
            "metadata": {"text": "service A calls the API", "relationship": {"subject": "service A", "relation": "calls", "object": "API"}}
        }),
        json!({
            "score": 0.8, "tier": "semantic", "entry_id": "rel-b",
            "metadata": {"text": "service A depends on Postgres", "relationship": {"subject": "service A", "relation": "depends_on", "object": "postgres"}}
        }),
        json!({
            "score": 0.7, "tier": "semantic", "entry_id": "rel-c",
            "metadata": {"text": "no relationship at all"}
        }),
    ];
    let state = MockState::default();
    let hits_for_mock = hits.clone();
    state.set_responder(move |path, _b| {
        if path == "/v1/memory/search" {
            (
                200,
                json!({"status": "success", "data": {"hits": hits_for_mock.clone()}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "service A".into(),
        top_k: 5,
        entity: Some("service a".into()),
        relation: Some("depends on".into()),
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let body = state.last_body();
    assert_eq!(body["entity"], "service a", "entity sent upstream");
    assert_eq!(
        body["relation"], "depends_on",
        "relation canonicalized before sending upstream"
    );
    let ids: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ids,
        vec!["rel-b"],
        "only matching relationship hits survive"
    );

    // Entity-only (case-insensitive) matches both rel-a and rel-b.
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "service A".into(),
        top_k: 5,
        entity: Some("SERVICE A".into()),
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let ids: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["rel-a", "rel-b"]);

    // Relation matching the object side.
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "postgres".into(),
        top_k: 5,
        relation: Some("depends_on".into()),
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    let ids: Vec<&str> = out["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["rel-b"]);
}

// ---------------------------------------------------------------------------
// 6. read: stm / preferences / semantic
// ---------------------------------------------------------------------------

#[tokio::test]
async fn read_stm_sends_filters_outbound_and_normalizes_all_item_shapes() {
    let t0 = 1_767_225_600i64;
    let raw_items = vec![
        // canonical byrag-mem style (out of order: turn 6..10 first)
        json!({
            "summary": "chunk two", "content": "chunk two", "covers_from_turn": 6, "covers_to_turn": 10,
            "round_id": "4", "conversation_id": "conv-1", "key_points": ["p2"],
            "recorded_at": iso(t0 + 200), "created_at": iso(t0 + 200), "metadata": {"tier": "stm"}
        }),
        // legacy stm_summary style
        json!({
            "metadata": {"tier": "stm", "covers_from_turn": 1, "covers_to_turn": 5, "conversation_id": "conv-1",
                         "recorded_at": iso(t0 + 100), "created_at": iso(t0 + 100),
                         "stm_summary": {"final_answer": "chunk one legacy", "covers_from_turn": 1, "covers_to_turn": 5}}
        }),
        // plain content
        json!({
            "content": "chunk zero plain", "metadata": {"tier": "stm", "recorded_at": iso(t0 + 50), "created_at": iso(t0 + 50)}
        }),
        // expired -> dropped
        json!({
            "summary": "expired chunk", "metadata": {"tier": "stm", "expires_at_s": t0}
        }),
        // superseded -> dropped
        json!({
            "summary": "superseded chunk", "metadata": {"tier": "stm", "superseded_by": "x", "recorded_at": iso(t0)}
        }),
    ];
    let state = MockState::default();
    let items_for_mock = raw_items.clone();
    state.set_responder(move |path, _b| {
        if path == "/v1/memory/read" {
            (
                200,
                json!({"status": "success", "data": items_for_mock.clone()}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "stm".into(),
        conversation_id: Some("conv-1".into()),
        user_id: Some("alice".into()),
        limit: Some(3),
        exclude_recent_turns: Some(5),
        as_of: Some(json!(iso(t0 + 500))),
        valid_at: Some(json!(iso(t0 + 500))),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    let out = b.read(req).await.unwrap();

    // Outbound body carries filters at top level for /read.
    let body = state.last_body();
    assert_eq!(body["tier"], "stm");
    assert_eq!(body["exclude_recent_turns"], json!(5));
    assert_eq!(body["as_of"], iso(t0 + 500));
    assert_eq!(body["valid_at"], iso(t0 + 500));
    assert_eq!(body["limit"], json!(53), "over-fetch: max(3*5, 3+50)");
    assert_eq!(body["conversation_id"], "conv-1");

    let arr = out.as_array().expect("stm read must return an array");
    assert_eq!(arr.len(), 3);
    for item in arr {
        assert_data_keys(item, &STM_DATA_KEYS);
    }
    // Canonical chronological order: turn-bearing chunks ascending by covers_from_turn,
    // items without turn metadata (plain content fallback) after them.
    assert_eq!(arr[0]["summary"], "chunk one legacy");
    assert_eq!(arr[1]["summary"], "chunk two");
    assert_eq!(arr[2]["summary"], "chunk zero plain");
    // summary == content always.
    for item in arr {
        assert_eq!(item["summary"], item["content"]);
    }
    assert_eq!(arr[1]["covers_from_turn"], json!(6));
    assert_eq!(arr[1]["covers_to_turn"], json!(10));
    assert_eq!(arr[1]["conversation_id"], "conv-1");
    assert_eq!(
        arr[0]["conversation_id"], "conv-1",
        "conversation_id lifted from stm_summary/metadata"
    );
}

#[tokio::test]
async fn read_stm_empty_and_null_responses_return_empty_array() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let mk = |limit: Option<i64>| ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "stm".into(),
        conversation_id: Some("conv-1".into()),
        user_id: Some("alice".into()),
        limit,
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    // default mock returns null data
    let out = b.read(mk(None)).await.unwrap();
    assert_eq!(
        out,
        json!([]),
        "null stm read must become empty array, never null"
    );

    state.set_responder(|path, _b| {
        if path == "/v1/memory/read" {
            (
                200,
                json!({"status": "success", "data": {"items": [
                    {"summary": "a", "metadata": {"recorded_at": "2026-01-01T00:00:00Z"}},
                    {"summary": "b", "metadata": {"recorded_at": "2026-01-02T00:00:00Z"}},
                    {"summary": "c", "metadata": {"recorded_at": "2026-01-03T00:00:00Z"}}
                ]}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let out = b.read(mk(Some(2))).await.unwrap();
    let arr = out.as_array().unwrap();
    assert_eq!(arr.len(), 2, "truncated to requested limit");
    // keeps newest 2 in chronological order
    assert_eq!(arr[0]["summary"], "b");
    assert_eq!(arr[1]["summary"], "c");
    assert_eq!(state.last_body()["limit"], json!(52));
}

#[tokio::test]
async fn read_preferences_preserves_native_value_types() {
    let state = MockState::default();
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let mk = |key: Option<&str>| ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "preferences".into(),
        user_id: Some("alice".into()),
        key: key.map(str::to_string),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };

    let cases: Vec<(Value, Value)> = vec![
        (json!(15), json!(15)),
        (json!("123"), json!("123")),
        (json!(true), json!(true)),
        (json!({"nested": [1, 2]}), json!({"nested": [1, 2]})),
        (Value::Null, Value::Null),
    ];
    for (upstream, expected) in cases {
        let resp_value = upstream.clone();
        state.set_responder(move |path, _b| {
            if path == "/v1/memory/read" {
                (
                    200,
                    json!({"status": "success", "data": resp_value.clone()}),
                )
            } else {
                (200, json!({"status": "success", "data": {}}))
            }
        });
        let out = b.read(mk(Some("page_size"))).await.unwrap();
        assert_eq!(out, expected, "native value must be preserved as-is");
    }

    // Without key -> map as-is.
    state.set_responder(|path, _b| {
        if path == "/v1/memory/read" {
            (
                200,
                json!({"status": "success", "data": {"theme": "dark", "page_size": 15}}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let out = b.read(mk(None)).await.unwrap();
    assert_eq!(out, json!({"theme": "dark", "page_size": 15}));
    assert_eq!(state.last_body()["limit"], json!(75), "max(15*5, 15+50)");

    // Null map -> {}.
    state.set_responder(|path, _b| {
        if path == "/v1/memory/read" {
            (200, json!({"status": "success", "data": null}))
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let out = b.read(mk(None)).await.unwrap();
    assert_eq!(out, json!({}));

    // Defensive: legacy list of {key, value} objects -> map.
    state.set_responder(|path, _b| {
        if path == "/v1/memory/read" {
            (
                200,
                json!({"status": "success", "data": [
                    {"key": "theme", "value": "dark"}, {"key": "page_size", "value": 15}
                ]}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let out = b.read(mk(None)).await.unwrap();
    assert_eq!(out, json!({"theme": "dark", "page_size": 15}));
}

#[tokio::test]
async fn read_semantic_propagates_422_even_with_fail_open_and_never_swallows_4xx() {
    let state = MockState::default();
    state.set_forced(
        422,
        json!({"detail": "semantic memories are read through search"}),
    );
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "semantic".into(),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    let err = b.read(req).await.unwrap_err();
    assert_eq!(err.status, 422);
    assert!(err.detail.contains("read through search"), "{}", err.detail);
    assert_eq!(state.call_count(), 1, "422 is not retried");

    // 403 from upstream is never swallowed by fail_open.
    state.set_forced(403, json!({"detail": "forbidden by upstream"}));
    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "preferences".into(),
        user_id: Some("alice".into()),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    let err = b.read(req).await.unwrap_err();
    assert_eq!(err.status, 403);

    // 400 from upstream is never swallowed by fail_open either.
    state.set_forced(400, json!({"detail": "bad request"}));
    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "stm".into(),
        conversation_id: Some("conv-1".into()),
        user_id: Some("alice".into()),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    assert_eq!(b.read(req).await.unwrap_err().status, 400);

    // Search likewise: 422 is propagated, 5xx (after retries) still fails open.
    state.set_forced(422, json!({"detail": "bad search"}));
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "q".into(),
        top_k: 5,
        ..Default::default()
    };
    assert_eq!(b.search(req).await.unwrap_err().status, 422);

    state.set_forced(500, json!({"detail": "boom"}));
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "q".into(),
        top_k: 5,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    assert_eq!(out, json!({"hits": [], "degraded": true}));

    // Read 5xx still fails open with tier-shaped defaults.
    state.set_forced(502, json!({"detail": "down"}));
    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "stm".into(),
        conversation_id: Some("conv-1".into()),
        user_id: Some("alice".into()),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    assert_eq!(b.read(req).await.unwrap(), json!([]));
}

// ---------------------------------------------------------------------------
// 7. retrieve: outbound queries[] items + inbound lane normalization
// ---------------------------------------------------------------------------

#[tokio::test]
async fn retrieve_places_filters_inside_each_query_item_and_normalizes_lanes() {
    let now = now_epoch();
    let state = MockState::default();
    state.set_responder(move |path, body| {
        if path != "/v1/memory/retrieve" {
            return (200, json!({"status": "success", "data": {}}));
        }
        let mut results = Vec::new();
        for q in body["queries"].as_array().unwrap() {
            let name = q["name"].as_str().unwrap();
            let data = match name {
                "preferences" => json!({"theme": "dark"}),
                "stm" => json!([
                    {"summary": "later chunk", "covers_from_turn": 6, "covers_to_turn": 10,
                     "metadata": {"recorded_at": iso(now - 10), "conversation_id": "conv-1"}},
                    {"summary": "expired chunk", "metadata": {"expires_at_s": now - 100}},
                    {"summary": "earlier chunk", "covers_from_turn": 1, "covers_to_turn": 5,
                     "metadata": {"recorded_at": iso(now - 200), "conversation_id": "conv-1"}}
                ]),
                "semantic" => json!({"hits": [
                    {"score": 0.9, "tier": "semantic", "entry_id": "sem-1",
                     "metadata": {"text": "fact one", "relationship": {"subject": "svc", "relation": "uses", "object": "db"}}},
                    {"score": 0.8, "tier": "wm", "entry_id": "wm-1", "metadata": {"text": "legacy wm"}},
                    {"score": 0.7, "tier": "graph", "entry_id": "g-1", "metadata": {"text": "legacy graph"}},
                    {"score": 0.6, "tier": "semantic", "entry_id": "sem-2",
                     "metadata": {"text": "fact two", "relationship": {"subject": "api", "relation": "calls", "object": "svc"}}}
                ]}),
                _ => Value::Null,
            };
            results.push(json!({"name": name, "ok": true, "data": data}));
        }
        (200, json!({"status": "success", "data": {"results": results, "backend_calls": 4}}))
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let mut pref_q = RetrieveQuery::new("preferences", "read");
    pref_q.tier = Some("preferences".into());
    pref_q.user_id = Some("alice".into());
    let mut stm_q = RetrieveQuery::new("stm", "read");
    stm_q.tier = Some("stm".into());
    stm_q.conversation_id = Some("conv-1".into());
    stm_q.limit = Some(50);
    stm_q.exclude_recent_turns = Some(5);
    stm_q.as_of = Some(json!(iso(now)));
    let mut sem_q = RetrieveQuery::new("semantic", "search");
    sem_q.tier = Some("semantic".into());
    sem_q.tiers = Some(vec!["semantic".into()]);
    sem_q.query = Some("fact".into());
    sem_q.top_k = Some(3);
    sem_q.valid_at = Some(json!(iso(now)));
    sem_q.entity = Some("svc".into());
    sem_q.relation = Some("uses".into());

    let req = RetrieveRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        queries: vec![pref_q, stm_q, sem_q],
        timeout_ms: None,
    };
    let data = b.retrieve(req).await.unwrap();
    assert_eq!(data.backend_calls, 1);

    // Outbound contract.
    let body = state.last_body();
    assert!(body.get("as_of").is_none(), "as_of must not be on envelope");
    assert!(
        body.get("valid_at").is_none(),
        "valid_at must not be on envelope"
    );
    assert!(
        body.get("exclude_recent_turns").is_none(),
        "exclude_recent_turns must not be on envelope"
    );
    let qs = body["queries"].as_array().unwrap();
    assert_eq!(qs[0]["name"], "preferences");
    assert_eq!(qs[0]["kind"], "read");
    assert_eq!(qs[1]["name"], "stm");
    assert_eq!(qs[1]["exclude_recent_turns"], json!(5));
    assert_eq!(qs[1]["as_of"], iso(now));
    assert!(qs[1].get("include_superseded").is_none());
    assert_eq!(qs[2]["name"], "semantic");
    assert_eq!(qs[2]["kind"], "search");
    assert_eq!(qs[2]["tiers"], json!(["semantic"]));
    assert_eq!(qs[2]["valid_at"], iso(now));
    assert_eq!(qs[2]["entity"], "svc");
    assert_eq!(qs[2]["relation"], "uses");
    assert_eq!(qs[2]["top_k"], json!(53), "over-fetch max(3*5, 3+50)");

    // Inbound lanes.
    let pref = data
        .results
        .iter()
        .find(|r| r.name == "preferences")
        .unwrap();
    assert_eq!(pref.data.as_ref().unwrap(), &json!({"theme": "dark"}));

    let stm = data.results.iter().find(|r| r.name == "stm").unwrap();
    let stm_items = stm.data.as_ref().unwrap().as_array().unwrap();
    assert_eq!(stm_items.len(), 2, "expired chunk dropped");
    for item in stm_items {
        assert_data_keys(item, &STM_DATA_KEYS);
    }
    assert_eq!(stm_items[0]["summary"], "earlier chunk");
    assert_eq!(stm_items[1]["summary"], "later chunk");

    let sem = data.results.iter().find(|r| r.name == "semantic").unwrap();
    let hits = sem.data.as_ref().unwrap()["hits"].as_array().unwrap();
    assert_eq!(
        hits.len(),
        1,
        "wm/graph hits dropped; entity filter keeps only svc hits"
    );
    assert_eq!(hits[0]["entry_id"], "sem-1");
    assert_data_keys(&hits[0]["data"], &SEMANTIC_DATA_KEYS);
    assert_eq!(hits[0]["data"]["text"], "fact one");
    assert_eq!(hits[0]["snippet"], "fact one");
}

#[tokio::test]
async fn retrieve_search_lane_without_tiers_defaults_to_canonical_and_strips_wm_graph() {
    let state = MockState::default();
    state.set_responder(|path, _b| {
        if path == "/v1/memory/retrieve" {
            (200, json!({"status": "success", "data": {"results": [
                {"name": "all", "ok": true, "data": {"hits": [
                    {"score": 1.0, "tier": "preferences", "entry_id": "p1", "metadata": {"key": "k", "value": "v"}},
                    {"score": 0.9, "tier": "wm", "entry_id": "w1", "metadata": {}},
                    {"score": 0.8, "tier": "stm", "entry_id": "s1", "metadata": {"summary": "hi"}}
                ]}}
            ]}}))
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let mut all_q = RetrieveQuery::new("all", "search");
    all_q.query = Some("anything".into());
    let mut legacy_q = RetrieveQuery::new("legacy", "search");
    legacy_q.query = Some("x".into());
    legacy_q.tiers = Some(vec!["wm".into(), "graph".into(), "semantic".into()]);
    let mut legacy_tier = RetrieveQuery::new("legacy-read", "search");
    legacy_tier.query = Some("x".into());
    legacy_tier.tier = Some("wm".into());

    let req = RetrieveRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        actor_user_id: None,
        actor_role: None,
        queries: vec![all_q, legacy_q, legacy_tier],
        timeout_ms: Some(1000),
    };
    let data = b.retrieve(req).await.unwrap();
    let body = state.last_body();
    let qs = body["queries"].as_array().unwrap();
    assert_eq!(qs[0]["tiers"], json!(["preferences", "semantic", "stm"]));
    assert_eq!(
        qs[0]["top_k"],
        json!(55),
        "default top_k=5 over-fetched to max(25, 55)"
    );
    assert_eq!(
        qs[1]["tiers"],
        json!(["semantic"]),
        "wm/graph stripped from explicit tiers"
    );
    assert!(
        qs[2].get("tiers").is_none(),
        "search lane whose only tier was legacy wm gets no tiers filter"
    );
    let lane = data.results.iter().find(|r| r.name == "all").unwrap();
    let ids: Vec<&str> = lane.data.as_ref().unwrap()["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["entry_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["p1", "s1"], "wm hit dropped from search lane");
}

// ---------------------------------------------------------------------------
// 8. stats
// ---------------------------------------------------------------------------

#[tokio::test]
async fn stats_exposes_only_canonical_tiers() {
    let state = MockState::default();
    state.set_responder(|path, _b| {
        if path == "/v1/memory/stats" {
            (
                200,
                json!({"status": "success", "data": {
                    "entries": 99,
                    "by_tier": {"preferences": 2, "semantic": 4, "stm": 3, "wm": 7, "graph": 5},
                    "wm": {"count": 7, "size_bytes": 10},
                    "knowledge_graph": {"nodes": 3, "edges": 5, "size_bytes": 1},
                    "graph_enabled": true,
                    "files": 6,
                    "index": {"vector_enabled": true}
                }}),
            )
        } else {
            (200, json!({"status": "success", "data": {}}))
        }
    });
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, false, false);

    let out = b.stats("tenant1", "ws1").await.unwrap();
    assert!(out.get("wm").is_none(), "wm removed: {out}");
    assert!(
        out.get("knowledge_graph").is_none(),
        "knowledge_graph removed: {out}"
    );
    assert!(
        out.get("graph_enabled").is_none(),
        "graph_enabled removed: {out}"
    );
    assert!(out.get("graph").is_none(), "graph removed: {out}");
    assert_eq!(
        out["by_tier"],
        json!({"preferences": 2, "semantic": 4, "stm": 3})
    );
    assert_eq!(out["preferences"], json!({"count": 2, "size_bytes": 0}));
    assert_eq!(out["semantic"], json!({"count": 4, "size_bytes": 0}));
    assert_eq!(out["stm"], json!({"count": 3, "size_bytes": 0}));
    assert_eq!(out["ltm"], json!({"count": 6, "size_bytes": 0}));
    assert_eq!(
        out["entries"],
        json!(9),
        "entries = preferences+semantic+stm"
    );
    assert_eq!(out["file_first"]["files"], json!(6));
    assert_eq!(out["file_first"]["size_bytes"], json!(0));
    assert_eq!(out["file_first"]["root"], json!(""));
    assert_eq!(out["index"], json!({"vector_enabled": true}));
    let serialized = out.to_string();
    assert!(
        !serialized.contains("\"wm\""),
        "no wm anywhere: {serialized}"
    );
    assert!(
        !serialized.contains("knowledge_graph"),
        "no knowledge_graph anywhere: {serialized}"
    );
}

// ---------------------------------------------------------------------------
// 9. fail_open read/search shapes & 401/403 propagation untouched
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fail_open_read_shapes_are_tier_shaped_and_401_403_propagate() {
    let state = MockState::default();
    state.set_forced(503, json!({"detail": "upstream busy"}));
    let url = spawn_mock(state.clone()).await;
    let b = backend(&url, true, true);

    // stm fail-open -> []
    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "stm".into(),
        conversation_id: Some("conv-1".into()),
        user_id: Some("alice".into()),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    assert_eq!(b.read(req).await.unwrap(), json!([]));

    // preferences without key -> {}
    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "preferences".into(),
        user_id: Some("alice".into()),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    assert_eq!(b.read(req).await.unwrap(), json!({}));

    // preferences with key -> null
    let req = ReadRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        tier: "preferences".into(),
        user_id: Some("alice".into()),
        key: Some("theme".into()),
        actor_user_id: Some("alice".into()),
        actor_role: Some("user".into()),
        ..Default::default()
    };
    assert_eq!(b.read(req).await.unwrap(), Value::Null);

    // search fail-open -> {"hits": [], "degraded": true}
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "q".into(),
        top_k: 5,
        ..Default::default()
    };
    assert_eq!(
        b.search(req).await.unwrap(),
        json!({"hits": [], "degraded": true})
    );

    // 401/403 never fail open.
    for code in [401u16, 403u16] {
        state.set_forced(code, json!({"detail": "denied"}));
        let req = SearchRequest {
            tenant_id: "tenant1".into(),
            workspace_id: "ws1".into(),
            query: "q".into(),
            top_k: 5,
            ..Default::default()
        };
        assert_eq!(b.search(req).await.unwrap_err().status, code);
        let req = ReadRequest {
            tenant_id: "tenant1".into(),
            workspace_id: "ws1".into(),
            tier: "preferences".into(),
            user_id: Some("alice".into()),
            actor_user_id: Some("alice".into()),
            actor_role: Some("user".into()),
            ..Default::default()
        };
        assert_eq!(b.read(req).await.unwrap_err().status, code);
    }
}

#[tokio::test]
async fn search_fail_open_on_transport_error_keeps_degraded_shape() {
    // Bind then drop a listener so the port refuses connections.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let b = backend(&format!("http://{addr}"), true, true);
    let req = SearchRequest {
        tenant_id: "tenant1".into(),
        workspace_id: "ws1".into(),
        query: "q".into(),
        top_k: 5,
        ..Default::default()
    };
    let out = b.search(req).await.unwrap();
    assert_eq!(out, json!({"hits": [], "degraded": true}));
}

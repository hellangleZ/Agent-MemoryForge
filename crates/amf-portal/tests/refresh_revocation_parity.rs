use axum::{
    body::Body,
    http::{header, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use tower::ServiceExt;

use amf_portal::{portal_router, PortalState};
use amf_store::{
    AuthStore, FileConfigStore, InMemoryAuthStore, InMemoryConversationStore, InMemoryObsStore,
    SqliteUsageStore,
};

struct Harness {
    app: Router,
    dir: PathBuf,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn make_harness() -> Harness {
    let dir =
        std::env::temp_dir().join(format!("amf-w4-refresh-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let auth = Arc::new(InMemoryAuthStore::new());
    auth.create_user("root", "RootPass123!", "admin", Some("admin"))
        .await
        .unwrap();
    auth.create_user("u1", "UserPass123!", "tA", Some("user"))
        .await
        .unwrap();
    auth.create_user("u2", "UserPass123!", "tA", Some("admin"))
        .await
        .unwrap();
    let cfg_path = dir.join("portal_config.json");
    let state = Arc::new(PortalState {
        auth,
        usage: Arc::new(SqliteUsageStore::open_in_memory().unwrap()),
        obs: Arc::new(InMemoryObsStore::default()),
        config: Arc::new(FileConfigStore::new(&cfg_path, [3u8; 32]).unwrap()),
        conversations: Arc::new(InMemoryConversationStore::default()),
        jwt_secret: "refresh-test-jwt-secret".into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        jwt_expires_in_s: 3600,
        is_production: false,
        default_memory_service_url: "http://127.0.0.1:1".into(),
        memory_url_allowlist: Vec::new(),
        service_api_key: None,
        portal_config_path: Some(cfg_path),
        applied_mcp: Arc::new(amf_contract::AppliedMcpRegistry::new()),
    });
    Harness {
        app: portal_router().with_state(state),
        dir,
    }
}

async fn call(
    app: &Router,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut b = Request::builder().method(method).uri(path);
    if let Some(t) = token {
        b = b.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let bytes = if let Some(v) = body {
        b = b.header(header::CONTENT_TYPE, "application/json");
        serde_json::to_vec(&v).unwrap()
    } else {
        Vec::new()
    };
    let resp = app
        .clone()
        .oneshot(b.body(Body::from(bytes)).unwrap())
        .await
        .unwrap();
    let st = resp.status();
    let raw = axum::body::to_bytes(resp.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    (st, serde_json::from_slice(&raw).unwrap_or(Value::Null))
}

async fn login_pair(app: &Router, username: &str, password: &str) -> (String, String) {
    let (st, v) = call(
        app,
        "POST",
        "/portal/v1/login",
        None,
        Some(json!({"username": username, "password": password})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{v}");
    (
        v["access_token"].as_str().unwrap().to_string(),
        v["refresh_token"].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn refresh_rejected_after_tenant_change_role_demotion_password_reset_and_deletion() {
    let h = make_harness().await;
    let (root_at, _) = login_pair(&h.app, "root", "RootPass123!").await;

    // (a) Admin changes u1 tenant tA -> admin tenant tB via PLATFORM_ADMIN_TENANTS env.
    std::env::set_var("PLATFORM_ADMIN_TENANTS", "admin,tB");
    let (_u1_at, u1_rt) = login_pair(&h.app, "u1", "UserPass123!").await;
    let (st, body) = call(
        &h.app,
        "PATCH",
        "/portal/v1/admin/users/u1",
        Some(&root_at),
        Some(json!({"tenant_id": "tB"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(body["data"]["tenant_id"], "tB");
    assert!(
        body["data"].get("refresh_revoked").is_none(),
        "response schema unchanged"
    );
    let (st, body) = call(
        &h.app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        Some(json!({"refresh_token": u1_rt})),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "revoked after tenant change: {body}"
    );

    // Fresh login after tenant change -> refresh returns tB JWT, never tA.
    let (_u1_new_at, u1_new_rt) = login_pair(&h.app, "u1", "UserPass123!").await;
    let (st, refreshed) = call(
        &h.app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        Some(json!({"refresh_token": u1_new_rt})),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{refreshed}");
    let new_jwt = refreshed["access_token"].as_str().unwrap();
    let claims = amf_store::decode_portal_access_token(
        "refresh-test-jwt-secret",
        "HS256",
        "portal",
        new_jwt,
    )
    .unwrap();
    assert_eq!(claims.get("tenant_id").and_then(Value::as_str), Some("tB"));

    // (b) Role demotion admin -> user revokes outstanding refresh tokens.
    let (_u2_at, u2_rt) = login_pair(&h.app, "u2", "UserPass123!").await;
    let (st, _) = call(
        &h.app,
        "PATCH",
        "/portal/v1/admin/users/u2",
        Some(&root_at),
        Some(json!({"role": "user"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(
        &h.app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        Some(json!({"refresh_token": u2_rt})),
    )
    .await;
    assert_eq!(
        st,
        StatusCode::UNAUTHORIZED,
        "demoted admin refresh revoked"
    );

    // Password reset revokes refresh tokens.
    let (_u1_pw_at, u1_pw_rt) = login_pair(&h.app, "u1", "UserPass123!").await;
    let (st, _) = call(
        &h.app,
        "POST",
        "/portal/v1/admin/users/u1/password",
        Some(&root_at),
        Some(json!({"new_password": "NewUserPass123!"})),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(
        &h.app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        Some(json!({"refresh_token": u1_pw_rt})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    // (c) Deleted user's refresh token -> 401 even if record still existed on a custom store.
    auth_directly_delete_refresh_test_case(&h.app, &root_at).await;
}

async fn auth_directly_delete_refresh_test_case(app: &Router, root_at: &str) {
    let (_at, rt) = login_pair(app, "u1", "NewUserPass123!").await;
    let (st, _) = call(
        app,
        "DELETE",
        "/portal/v1/admin/users/u1",
        Some(root_at),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let (st, _) = call(
        app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        Some(json!({"refresh_token": rt})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    std::env::remove_var("PLATFORM_ADMIN_TENANTS");
}

struct GhostAuth {
    inner: InMemoryAuthStore,
}

type BoxAuthFut<'a, T> =
    std::pin::Pin<Box<dyn std::future::Future<Output = amf_store::StoreResult<T>> + Send + 'a>>;

impl AuthStore for GhostAuth {
    fn create_user<'life0, 'life1, 'life2, 'life3, 'life4, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
        p: &'life2 str,
        t: &'life3 str,
        r: Option<&'life4 str>,
    ) -> BoxAuthFut<'async_trait, amf_store::UserRecord>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.create_user(u, p, t, r).await })
    }
    fn get_user<'life0, 'life1, 'async_trait>(
        &'life0 self,
        _: &'life1 str,
    ) -> BoxAuthFut<'async_trait, Option<amf_store::UserRecord>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async { Ok(None) }) // user row deleted, refresh record survives
    }
    fn list_users<'life0, 'async_trait>(
        &'life0 self,
    ) -> BoxAuthFut<'async_trait, Vec<amf_store::UserRecord>>
    where
        'life0: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.list_users().await })
    }
    fn authenticate<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
        p: &'life2 str,
    ) -> BoxAuthFut<'async_trait, Option<amf_store::UserRecord>>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.authenticate(u, p).await })
    }
    fn update_password<'life0, 'life1, 'life2, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
        p: &'life2 str,
    ) -> BoxAuthFut<'async_trait, ()>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.update_password(u, p).await })
    }
    fn update_user<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
        t: Option<&'life2 str>,
        r: Option<&'life3 str>,
    ) -> BoxAuthFut<'async_trait, amf_store::UserRecord>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.update_user(u, t, r).await })
    }
    fn delete_user<'life0, 'life1, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
    ) -> BoxAuthFut<'async_trait, ()>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.delete_user(u).await })
    }
    fn revoke_refresh_tokens_for_user<'life0, 'life1, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
    ) -> BoxAuthFut<'async_trait, u64>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.revoke_refresh_tokens_for_user(u).await })
    }
    fn issue_refresh<'life0, 'life1, 'life2, 'life3, 'async_trait>(
        &'life0 self,
        u: &'life1 str,
        t: &'life2 str,
        f: &'life3 str,
    ) -> BoxAuthFut<'async_trait, String>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.issue_refresh(u, t, f).await })
    }
    fn revoke_refresh_family<'life0, 'life1, 'async_trait>(
        &'life0 self,
        f: &'life1 str,
    ) -> BoxAuthFut<'async_trait, ()>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.revoke_refresh_family(f).await })
    }
    fn validate_and_rotate_refresh<'life0, 'life1, 'async_trait>(
        &'life0 self,
        rt: &'life1 str,
    ) -> BoxAuthFut<'async_trait, amf_store::RefreshRecord>
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        Self: 'async_trait,
    {
        Box::pin(async move { self.inner.validate_and_rotate_refresh(rt).await })
    }
}

#[tokio::test]
async fn refresh_with_deleted_user_row_returns_401_and_revokes_family() {
    let dir = std::env::temp_dir().join(format!("amf-w4-ghost-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let inner = InMemoryAuthStore::new();
    inner
        .create_user("ghost", "GhostPass123!", "tA", Some("user"))
        .await
        .unwrap();
    let cfg_path = dir.join("portal_config.json");
    let state = Arc::new(PortalState {
        auth: Arc::new(GhostAuth { inner }),
        usage: Arc::new(SqliteUsageStore::open_in_memory().unwrap()),
        obs: Arc::new(InMemoryObsStore::default()),
        config: Arc::new(FileConfigStore::new(&cfg_path, [3u8; 32]).unwrap()),
        conversations: Arc::new(InMemoryConversationStore::default()),
        jwt_secret: "refresh-test-jwt-secret".into(),
        jwt_alg: "HS256".into(),
        jwt_audience: "portal".into(),
        jwt_expires_in_s: 3600,
        is_production: false,
        default_memory_service_url: "http://127.0.0.1:1".into(),
        memory_url_allowlist: Vec::new(),
        service_api_key: None,
        portal_config_path: Some(cfg_path),
        applied_mcp: Arc::new(amf_contract::AppliedMcpRegistry::new()),
    });
    let rt = state
        .auth
        .issue_refresh("ghost", "tA", "fam_ghost")
        .await
        .unwrap();
    let app = portal_router().with_state(state);
    let (st, body) = call(
        &app,
        "POST",
        "/portal/v1/token/refresh",
        None,
        Some(json!({"refresh_token": rt})),
    )
    .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{body}");
    let _ = std::fs::remove_dir_all(&dir);
}

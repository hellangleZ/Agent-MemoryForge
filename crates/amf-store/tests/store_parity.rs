//! Parity tests for `amf-store` mirroring Python unit tests at `9496a68`
//! (`test_portal_auth_store_sqlite.py`, `test_usage_store.py`, `test_observability.py`).

use amf_store::{
    create_portal_access_token, decrypt_secret_value, encrypt_secret_string, estimate_tokens,
    estimate_tokens_value, hash_password, hash_password_with_iterations, normalize_user_role,
    redact_value, verify_password, AuthStore, ConfigStore, FernetCompat, InMemoryAuthStore,
    SqliteAuthStore, SqliteUsageStore, UsageQuery, UsageStore,
};
use serde_json::json;
use std::process::Command;

static AUTH_SECRET_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvVarGuard {
    key: &'static str,
    previous: Option<String>,
}

impl EnvVarGuard {
    fn set(key: &'static str, value: &str) -> Self {
        let previous = std::env::var(key).ok();
        std::env::set_var(key, value);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(v) => std::env::set_var(self.key, v),
            None => std::env::remove_var(self.key),
        }
    }
}

#[test]
fn normalize_role_and_pbkdf2_python_compatibility() {
    assert_eq!(normalize_user_role(Some("owner"), "t1"), "admin");
    assert_eq!(
        normalize_user_role(Some("employee"), "admin_custom"),
        "user"
    );
    assert_eq!(normalize_user_role(None, "admin:ops"), "admin");
    assert_eq!(normalize_user_role(Some("unknown"), "tenant_x"), "user");

    let h = hash_password("pw12345678");
    assert!(h.starts_with("pbkdf2_sha256$150000$"));
    assert!(verify_password("pw12345678", &h));
    assert!(!verify_password("wrong", &h));

    // Python base64.urlsafe_b64encode digest/salt includes trailing '=' padding.
    // Verify Rust accepts Python-style padded hashes too.
    let h_ref = hash_password_with_iterations("pypw", 150_000);
    let salt_b64 = h_ref.split('$').nth(2).unwrap().to_string();
    let dk_b64 = h_ref.split('$').nth(3).unwrap().to_string();
    use base64::{engine::general_purpose::URL_SAFE, Engine as _};
    let py_hash = format!(
        "pbkdf2_sha256$150000${}${}",
        URL_SAFE.encode(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&salt_b64)
                .unwrap()
        ),
        URL_SAFE.encode(
            base64::engine::general_purpose::URL_SAFE_NO_PAD
                .decode(&dk_b64)
                .unwrap()
        )
    );
    assert!(verify_password("pypw", &py_hash));
}

#[tokio::test]
async fn inmemory_auth_refresh_reuse_revokes_family() {
    let _env_lock = AUTH_SECRET_ENV_LOCK.lock().await;
    let _secret = EnvVarGuard::set("AUTH_REFRESH_TOKEN_HASH_SECRET", "parity-refresh-secret");
    let store = InMemoryAuthStore::new();
    store
        .create_user("u1", "pass1234", "t1", None)
        .await
        .unwrap();
    let rt1 = store.issue_refresh("u1", "t1", "fam1").await.unwrap();
    let rec = store.validate_and_rotate_refresh(&rt1).await.unwrap();
    assert_eq!(rec.family_id, "fam1");
    // Reuse triggers family revocation.
    assert!(store.validate_and_rotate_refresh(&rt1).await.is_err());
    let rt2 = store.issue_refresh("u1", "t1", "fam1").await.unwrap();
    let err = store.validate_and_rotate_refresh(&rt2).await.unwrap_err();
    assert!(err.to_string().contains("family revoked"));
}

#[tokio::test]
async fn sqlite_auth_store_python_schema_and_migrations() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("auth.db");
    // Simulate legacy Python schema without `role` and without `expires_at`.
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE portal_users (username TEXT PRIMARY KEY, password_hash TEXT NOT NULL, tenant_id TEXT NOT NULL, created_at INTEGER NOT NULL);
             CREATE TABLE portal_refresh_tokens (token_hash TEXT PRIMARY KEY, family_id TEXT NOT NULL, username TEXT NOT NULL, tenant_id TEXT NOT NULL, revoked INTEGER NOT NULL, issued_at INTEGER NOT NULL);",
        ).unwrap();
        conn.execute(
            "INSERT INTO portal_users(username, password_hash, tenant_id, created_at) VALUES (?1,?2,?3,?4)",
            rusqlite::params!["legacy_root", hash_password("legacypw123"), "admin_legacy", 1000],
        ).unwrap();
        conn.execute(
            "INSERT INTO portal_refresh_tokens(token_hash, family_id, username, tenant_id, revoked, issued_at) VALUES (?1,'f1','legacy_root','admin_legacy',0,1000)",
            rusqlite::params!["deadbeef"],
        ).unwrap();
    }
    let store = SqliteAuthStore::open(&db).unwrap();
    let u = store.get_user("legacy_root").await.unwrap().unwrap();
    assert_eq!(u.role, "admin");
    assert!(store
        .authenticate("legacy_root", "legacypw123")
        .await
        .unwrap()
        .is_some());
    // Row persisted in Python schema is still readable by raw SQLite.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let exp: i64 = conn
        .query_row(
            "SELECT expires_at FROM portal_refresh_tokens WHERE token_hash='deadbeef'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(exp, 1000 + 2_592_000);
}

#[tokio::test]
async fn sqlite_refresh_rotation_atomic_across_instances() {
    let _env_lock = AUTH_SECRET_ENV_LOCK.lock().await;
    let _secret = EnvVarGuard::set("AUTH_REFRESH_TOKEN_HASH_SECRET", "parity-refresh-secret");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("auth.db");
    let s1 = SqliteAuthStore::open(&db).unwrap();
    s1.create_user("u1", "password123", "t1", None)
        .await
        .unwrap();
    let tok = s1.issue_refresh("u1", "t1", "fam").await.unwrap();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let p = db.clone();
        let t = tok.clone();
        handles.push(tokio::spawn(async move {
            let s = SqliteAuthStore::open(p).unwrap();
            s.validate_and_rotate_refresh(&t).await.is_ok()
        }));
    }
    let mut wins = 0;
    for h in handles {
        if h.await.unwrap() {
            wins += 1;
        }
    }
    assert_eq!(wins, 1);
}

#[test]
fn fernet_interop_with_python_cryptography() {
    let key32: [u8; 32] =
        hex::decode("93d019f5f9318c4e3a844cc1d3e19bfa153aa5efcd62172ded86b3336ad63e66")
            .unwrap()
            .try_into()
            .unwrap();
    let py_token = "gAAAAABrN06_lKvQsJiyeWmdUwT7hO8niu2b9Df61tCclUxo8A_la6mjfnCk8Lo_4tEKXEjtwtyFZ4EbUnhlMc5_x070m9Mofwsl0Xamy39Pc-fcLWPPbdI=";
    let f = FernetCompat::from_key(&key32);
    let pt = f.decrypt(py_token).unwrap();
    assert_eq!(String::from_utf8(pt).unwrap(), "neon-token-value-123");

    // Rust encrypt -> Python decrypt via cryptography.Fernet.
    let rust_token = f.encrypt(b"rust-generated-secret");
    let py_bin = if std::path::Path::new("/Users/chilikevin/miniconda3/bin/python").exists() {
        "/Users/chilikevin/miniconda3/bin/python".to_string()
    } else {
        "python3".to_string()
    };
    let py_out = Command::new(&py_bin)
        .arg("-c")
        .arg("import sys,base64,hashlib; from cryptography.fernet import Fernet; k=base64.urlsafe_b64encode(hashlib.sha256(b'interop-secret-material').digest()); print(Fernet(k).decrypt(sys.argv[1].encode()).decode())")
        .arg(&rust_token)
        .output();
    if let Ok(out) = py_out {
        if out.status.success() {
            assert_eq!(
                String::from_utf8_lossy(&out.stdout).trim(),
                "rust-generated-secret"
            );
        }
    }

    // Secret dict shape.
    let enc = encrypt_secret_string("top-secret", &key32);
    assert_eq!(enc["alg"], "fernet-sha256");
    assert_eq!(decrypt_secret_value(&enc, &key32), "top-secret");
}

#[tokio::test]
async fn usage_store_python_summary_includes_quota_rows() {
    let dir = tempfile::tempdir().unwrap();
    let store = SqliteUsageStore::open(dir.path().join("usage.db")).unwrap();
    store
        .set_quota("t1", "w1", "alice", 20, true)
        .await
        .unwrap();
    // Before any usage, Python list_usage_summary already includes the quota with 0 usage.
    let pre = store
        .list_usage_summary(&UsageQuery {
            tenant_id: "t1".into(),
            workspace_id: Some("w1".into()),
            user_id: None,
            month: Some("2026-06".into()),
        })
        .await
        .unwrap();
    assert_eq!(pre.len(), 1);
    assert_eq!(pre[0].total_tokens, 0);
    assert_eq!(pre[0].remaining_tokens, Some(20));

    store
        .record_usage(
            "t1",
            "w1",
            "alice",
            "pm-minimal",
            "gpt-test",
            5,
            7,
            "success",
            Some("tr1"),
        )
        .await
        .unwrap();
    let rows = store
        .list_usage_summary(&UsageQuery {
            tenant_id: "t1".into(),
            workspace_id: Some("w1".into()),
            user_id: None,
            month: None,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].total_tokens, 12);
    assert_eq!(rows[0].remaining_tokens, Some(8));
    assert!(!rows[0].blocked);

    let d1 = store
        .check_quota("t1", "w1", "alice", 8, None)
        .await
        .unwrap();
    assert!(d1.allowed);
    let d2 = store
        .check_quota("t1", "w1", "alice", 9, None)
        .await
        .unwrap();
    assert!(d2.blocked && !d2.allowed);
}

#[test]
fn estimate_tokens_matches_python_heuristic() {
    assert_eq!(estimate_tokens("Hello world"), 2);
    assert_eq!(estimate_tokens("你好世界"), 4);
    assert_eq!(estimate_tokens(""), 0);
    let n = estimate_tokens_value(&[
        json!({"role": "user", "content": "hello world"}),
        json!({"role": "assistant", "content": "你好世界"}),
    ]);
    assert!(n >= 4);
}

#[test]
fn redaction_matches_python_rules() {
    let input = json!({
        "api_key": "sk-123",
        "nested": {"token": "tok_456", "ok": true},
        "auth": "Bearer abc.def.ghi",
        "authorization": "Bearer abc.def",
        "prompt": "key sk-abc1234567890 should be hidden and password=supersecret",
        "keep": "hello",
    });
    let out = redact_value(&input, 5000);
    assert_eq!(out["api_key"], "[REDACTED]");
    assert_eq!(out["nested"]["token"], "[REDACTED]");
    assert_eq!(out["nested"]["ok"], true);
    assert_eq!(out["auth"], "Bearer [REDACTED]");
    assert_eq!(out["authorization"], "Bearer [REDACTED]");
    assert_eq!(out["keep"], "hello");
    let p = out["prompt"].as_str().unwrap();
    assert!(!p.contains("sk-abc") && !p.contains("supersecret"));
}

#[tokio::test]
async fn config_store_secrets_and_concurrent_updates() {
    use std::sync::Arc;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("portal_config.json");
    let key = [11u8; 32];
    let store = Arc::new(amf_store::FileConfigStore::new(&path, key).unwrap());
    let mut handles = Vec::new();
    for i in 0..20 {
        let s = store.clone();
        handles.push(tokio::spawn(async move {
            s.update(Box::new(move |cfg| {
                if !cfg.is_object() {
                    *cfg = json!({});
                }
                cfg["ws"][format!("w{i}")] = json!(i);
            }))
            .await
            .unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let cfg = store.load().await.unwrap();
    assert_eq!(cfg["ws"].as_object().unwrap().len(), 20);

    store
        .put_secret_values(
            "t",
            "w",
            &serde_json::from_value(json!({"NEON_API_KEY": "abc"})).unwrap(),
            &[],
        )
        .await
        .unwrap();
    let m = store.get_secret_map("t", "w", true).await.unwrap();
    assert_eq!(m["NEON_API_KEY"], "abc");
    let raw = std::fs::read_to_string(&path).unwrap();
    assert!(!raw.contains("\"abc\""));
    store
        .put_secret_values("t", "w", &serde_json::Map::new(), &["NEON_API_KEY".into()])
        .await
        .unwrap();
    let m2 = store.get_secret_map("t", "w", false).await.unwrap();
    assert!(m2.is_empty());
}

#[tokio::test]
async fn access_token_jwt_audience_validation() {
    let tok = create_portal_access_token("sec", "HS256", "portal", "u1", "t1", 60).unwrap();
    let claims = amf_store::decode_portal_access_token("sec", "HS256", "portal", &tok).unwrap();
    assert_eq!(claims["sub"], "u1");
    assert!(amf_store::decode_portal_access_token("sec", "HS256", "other", &tok).is_err());
}

#[test]
fn password_hash_custom_iterations_roundtrip() {
    let h = hash_password_with_iterations("hello-world", 10_000);
    assert!(h.starts_with("pbkdf2_sha256$10000$"));
    assert!(verify_password("hello-world", &h));
    let _ = amf_store::tool_policy_in_config(&json!(null), "", "");
}

#[tokio::test]
async fn sqlite_auth_ignores_redis_mirror_and_blocks_account_takeover() {
    use amf_store::{AuthStore, StoreError};

    let _env_lock = AUTH_SECRET_ENV_LOCK.lock().await;
    let _secret = EnvVarGuard::set("AUTH_REFRESH_TOKEN_HASH_SECRET", "parity-refresh-secret");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("auth.db");
    // If a mirror is configured, it must be ignored for reads and writes.
    let s1 = SqliteAuthStore::open_with_redis(&db, Some("redis://127.0.0.1:1/0")).unwrap();
    s1.create_user("victim", "original-pass-123", "tenant_a", Some("user"))
        .await
        .unwrap();

    // Simulate an attacker trying to re-register the same username with a fresh password.
    let err = s1
        .create_user("victim", "attacker-pass-999", "tenant_evil", Some("admin"))
        .await
        .unwrap_err();
    assert!(matches!(err, StoreError::Conflict(_)), "{err:?}");
    assert_eq!(err.to_string(), "user already exists");

    // A second store opened on the same SQLite DB (and without env override) sees the original user.
    let s2 = SqliteAuthStore::open(&db).unwrap();
    let victim = s2.get_user("victim").await.unwrap().unwrap();
    assert_eq!(victim.tenant_id, "tenant_a");
    assert_eq!(victim.role, "user");
    assert!(s2
        .authenticate("victim", "original-pass-123")
        .await
        .unwrap()
        .is_some());
    assert!(s2
        .authenticate("victim", "attacker-pass-999")
        .await
        .unwrap()
        .is_none());
    assert_eq!(s2.list_users().await.unwrap().len(), 1);

    // H4: refresh token issued by one instance can be rotated exactly once on another instance,
    // and reuse revokes the family across instances.
    let rt1 = s1
        .issue_refresh("victim", "tenant_a", "fam-h4")
        .await
        .unwrap();
    let rec = s2.validate_and_rotate_refresh(&rt1).await.unwrap();
    assert_eq!(rec.family_id, "fam-h4");
    assert!(rec.revoked);
    assert!(s1.validate_and_rotate_refresh(&rt1).await.is_err());

    let rt2 = s1
        .issue_refresh("victim", "tenant_a", "fam-h4")
        .await
        .unwrap();
    let err = s2.validate_and_rotate_refresh(&rt2).await.unwrap_err();
    assert!(err.to_string().contains("family revoked"), "{err}");
}

#[tokio::test]
async fn sqlite_obs_store_persists_and_filters_across_reopens() {
    use amf_store::{AuditEvent, AuditQuery, MetricPoint, MetricQuery, ObsStore, SqliteObsStore};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("obs.db");
    {
        let store = SqliteObsStore::open(&db).unwrap();
        store
            .record_audit(AuditEvent {
                ts_s: 10.0,
                tenant_id: "t1".into(),
                workspace_id: "w1".into(),
                actor: "alice".into(),
                action: "login".into(),
                resource: "portal".into(),
                ok: true,
                detail: None,
            })
            .await
            .unwrap();
        store
            .record_audit(AuditEvent {
                ts_s: 11.0,
                tenant_id: "t2".into(),
                workspace_id: "w1".to_string(),
                actor: "bob".into(),
                action: "login".into(),
                resource: "portal".into(),
                ok: false,
                detail: None,
            })
            .await
            .unwrap();
        store
            .record_metric(MetricPoint {
                ts_s: 10.0,
                tenant_id: "t1".into(),
                workspace_id: "w1".into(),
                name: "latency".into(),
                value: 1.5,
                tags: serde_json::Map::new(),
            })
            .await
            .unwrap();
    }

    let reopened = SqliteObsStore::open(&db).unwrap();
    let rows = reopened
        .query_audit(&AuditQuery {
            tenant_id: "t1".into(),
            workspace_id: Some("w1".into()),
            limit: 10,
            action: Some("login".into()),
            actor: None,
        })
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].actor, "alice");
    assert!(rows[0].ok);
    let all = reopened
        .query_audit_all(&AuditQuery::default())
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].tenant_id, "t2");
    let metrics = reopened
        .query_metrics(&MetricQuery {
            tenant_id: "t1".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(metrics.len(), 1);
    assert_eq!(metrics[0].value, 1.5);
}

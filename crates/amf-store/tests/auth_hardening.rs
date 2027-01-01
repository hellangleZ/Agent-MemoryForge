//! Hardening tests for AuthStore (PBKDF2 off async threads, prod secret fail-fast,
//! atomic refresh rotation, asymmetric JWT) and UsageStore quota consistency.

use amf_store::{
    create_portal_access_token, decode_portal_access_token, AuthStore, InMemoryAuthStore,
    RedisAuthStore, SqliteAuthStore, SqliteUsageStore, StoreError, UsageStore,
};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

/// Serializes tests in this binary that touch process-wide environment variables or
/// env-configured `SqliteAuthStore` secrets so parallel test threads never race on them.
static TEST_SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

struct EnvSnapshot {
    vars: Vec<(&'static str, Option<String>)>,
}

impl EnvSnapshot {
    fn capture(keys: &[&'static str]) -> Self {
        Self {
            vars: keys.iter().map(|k| (*k, std::env::var(k).ok())).collect(),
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

#[tokio::test]
async fn production_secret_policy_fails_closed_and_non_prod_allows_dev_secret() {
    let _serial = TEST_SERIAL.lock().await;
    let _snapshot =
        EnvSnapshot::capture(&["APP_ENV", "ENVIRONMENT", "AUTH_REFRESH_TOKEN_HASH_SECRET"]);

    // Non-production: `dev-secret` remains allowed so local dev/tests keep working.
    std::env::remove_var("APP_ENV");
    std::env::remove_var("ENVIRONMENT");
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "dev-secret");
    assert!(
        RedisAuthStore::with_prefix("redis://127.0.0.1:6379", "dev-secret", 3600, "t").is_ok(),
        "non-prod must allow explicit dev-secret"
    );
    let dir = tempfile::tempdir().unwrap();
    assert!(
        SqliteAuthStore::open(dir.path().join("nonprod.db")).is_ok(),
        "non-prod SqliteAuthStore::open with env dev-secret must succeed"
    );
    assert!(InMemoryAuthStore::try_new().is_ok());
    assert!(SqliteAuthStore::open_in_memory().is_ok());

    // Production (APP_ENV=production): dev-secret, whitespace-padded dev-secret, and
    // empty/unset secret must all be rejected.
    std::env::set_var("APP_ENV", "production");
    for secret in ["dev-secret", "  dev-secret  ", "", "   "] {
        let err =
            match RedisAuthStore::with_prefix("redis://127.0.0.1:6379", secret, 3600, "t_prod") {
                Ok(_) => panic!("RedisAuthStore accepted prod secret {secret:?}"),
                Err(e) => e,
            };
        assert!(
            err.to_string().contains("AUTH_REFRESH_TOKEN_HASH_SECRET"),
            "unexpected error: {err}"
        );
    }

    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "dev-secret");
    assert!(RedisAuthStore::new("redis://127.0.0.1:6379").is_err());
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "");
    assert!(RedisAuthStore::new("redis://127.0.0.1:6379").is_err());
    std::env::remove_var("AUTH_REFRESH_TOKEN_HASH_SECRET");
    assert!(RedisAuthStore::new("redis://127.0.0.1:6379").is_err());
    std::env::set_var(
        "AUTH_REFRESH_TOKEN_HASH_SECRET",
        "prod-strong-random-secret",
    );
    assert!(RedisAuthStore::new("redis://127.0.0.1:6379").is_ok());

    // SqliteAuthStore constructors fail closed.
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "dev-secret");
    assert!(SqliteAuthStore::open(dir.path().join("prod1.db")).is_err());
    assert!(SqliteAuthStore::open_in_memory().is_err());
    std::env::remove_var("AUTH_REFRESH_TOKEN_HASH_SECRET");
    assert!(SqliteAuthStore::open(dir.path().join("prod2.db")).is_err());
    assert!(SqliteAuthStore::open_in_memory().is_err());
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "");
    assert!(SqliteAuthStore::open(dir.path().join("prod3.db")).is_err());
    std::env::set_var(
        "AUTH_REFRESH_TOKEN_HASH_SECRET",
        "prod-strong-random-secret",
    );
    assert!(SqliteAuthStore::open(dir.path().join("prod_ok.db")).is_ok());
    assert!(SqliteAuthStore::open_in_memory().is_ok());

    // InMemoryAuthStore: fallible constructor returns Err; infallible `with_config`
    // fails closed on every fallible store method instead of signing with dev-secret.
    assert!(InMemoryAuthStore::try_with_config("dev-secret", 3600).is_err());
    assert!(InMemoryAuthStore::try_with_config("", 3600).is_err());
    assert!(InMemoryAuthStore::try_with_config("prod-secret-xyz", 3600).is_ok());
    let infallible = InMemoryAuthStore::with_config("dev-secret", 3600);
    assert!(infallible
        .create_user("u", "password123", "t1", None)
        .await
        .is_err());
    assert!(infallible.issue_refresh("u", "t1", "f1").await.is_err());

    // `ENVIRONMENT=production` and `APP_ENV=prod` (case/whitespace-insensitive) also trigger.
    std::env::remove_var("APP_ENV");
    std::env::set_var("ENVIRONMENT", "  Production  ");
    assert!(
        RedisAuthStore::with_prefix("redis://127.0.0.1:6379", "dev-secret", 3600, "t").is_err()
    );
    std::env::remove_var("ENVIRONMENT");
    std::env::set_var("APP_ENV", "PROD");
    assert!(
        RedisAuthStore::with_prefix("redis://127.0.0.1:6379", "dev-secret", 3600, "t").is_err()
    );
}

fn openssl_bin() -> Option<String> {
    let probe = Command::new("openssl").arg("version").output();
    if matches!(probe, Ok(ref o) if o.status.success()) {
        return Some("openssl".into());
    }
    let usr = Path::new("/usr/bin/openssl");
    if usr.exists() {
        return Some(usr.to_string_lossy().into_owned());
    }
    None
}

fn run_openssl(args: &[&str]) {
    let bin = openssl_bin().expect("openssl required for this test");
    let out = Command::new(bin)
        .args(args)
        .output()
        .expect("spawn openssl");
    assert!(
        out.status.success(),
        "openssl {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn asymmetric_jwt_rs256_es256_roundtrip_and_alg_confusion_rejection() {
    if openssl_bin().is_none() {
        eprintln!("openssl not available; skipping asymmetric JWT test");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = |name: &str| dir.path().join(name).to_string_lossy().into_owned();

    run_openssl(&[
        "genpkey",
        "-algorithm",
        "RSA",
        "-pkeyopt",
        "rsa_keygen_bits:2048",
        "-out",
        &p("rsa_pkcs8.pem"),
    ]);
    run_openssl(&[
        "pkey",
        "-in",
        &p("rsa_pkcs8.pem"),
        "-traditional",
        "-out",
        &p("rsa_pkcs1.pem"),
    ]);
    run_openssl(&[
        "pkey",
        "-in",
        &p("rsa_pkcs8.pem"),
        "-pubout",
        "-out",
        &p("rsa_pub.pem"),
    ]);

    run_openssl(&[
        "ecparam",
        "-name",
        "prime256v1",
        "-genkey",
        "-noout",
        "-out",
        &p("ec_sec1.pem"),
    ]);
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        &p("ec_sec1.pem"),
        "-out",
        &p("ec_pkcs8.pem"),
    ]);
    run_openssl(&[
        "ec",
        "-in",
        &p("ec_sec1.pem"),
        "-pubout",
        "-out",
        &p("ec_pub.pem"),
    ]);

    run_openssl(&[
        "ecparam",
        "-name",
        "secp384r1",
        "-genkey",
        "-noout",
        "-out",
        &p("ec384_sec1.pem"),
    ]);
    run_openssl(&[
        "pkcs8",
        "-topk8",
        "-nocrypt",
        "-in",
        &p("ec384_sec1.pem"),
        "-out",
        &p("ec384_pkcs8.pem"),
    ]);
    run_openssl(&[
        "ec",
        "-in",
        &p("ec384_sec1.pem"),
        "-pubout",
        "-out",
        &p("ec384_pub.pem"),
    ]);

    let rsa_pub = std::fs::read_to_string(p("rsa_pub.pem")).unwrap();
    let rsa_pkcs8 = std::fs::read_to_string(p("rsa_pkcs8.pem")).unwrap();
    let rsa_pkcs1 = std::fs::read_to_string(p("rsa_pkcs1.pem")).unwrap();

    for alg in ["RS256", "RS384", "RS512"] {
        for priv_pem in [&rsa_pkcs8, &rsa_pkcs1] {
            let tok = create_portal_access_token(priv_pem, alg, "portal", "u1", "t1", 120).unwrap();
            let claims = decode_portal_access_token(&rsa_pub, alg, "portal", &tok)
                .unwrap_or_else(|e| panic!("{alg} decode with public PEM failed: {e}"));
            assert_eq!(claims["sub"], "u1");
            assert_eq!(claims["tenant_id"], "t1");
            let claims2 = decode_portal_access_token(priv_pem, alg, "portal", &tok).unwrap();
            assert_eq!(claims2["sub"], "u1");
            assert!(decode_portal_access_token(&rsa_pub, alg, "other", &tok).is_err());
        }
    }

    let tok_path =
        create_portal_access_token(&p("rsa_pkcs8.pem"), "RS256", "portal", "u_file", "t9", 120)
            .unwrap();
    let claims_path =
        decode_portal_access_token(&p("rsa_pub.pem"), "RS256", "portal", &tok_path).unwrap();
    assert_eq!(claims_path["sub"], "u_file");

    let ec_sec1 = std::fs::read_to_string(p("ec_sec1.pem")).unwrap();
    let ec_pkcs8 = std::fs::read_to_string(p("ec_pkcs8.pem")).unwrap();
    let ec_pub = std::fs::read_to_string(p("ec_pub.pem")).unwrap();
    for priv_pem in [&ec_sec1, &ec_pkcs8] {
        let tok =
            create_portal_access_token(priv_pem, "ES256", "portal", "u_ec", "t1", 120).unwrap();
        let claims = decode_portal_access_token(&ec_pub, "ES256", "portal", &tok)
            .unwrap_or_else(|e| panic!("ES256 decode with public PEM failed: {e}"));
        assert_eq!(claims["sub"], "u_ec");
        let claims2 = decode_portal_access_token(priv_pem, "ES256", "portal", &tok).unwrap();
        assert_eq!(claims2["sub"], "u_ec");
    }
    let tok_es_file =
        create_portal_access_token(&p("ec_sec1.pem"), "es256", "portal", "u_esf", "t1", 120)
            .unwrap();
    assert_eq!(
        decode_portal_access_token(&p("ec_pub.pem"), "ES256", "portal", &tok_es_file).unwrap()
            ["sub"],
        "u_esf"
    );

    let ec384_pkcs8 = std::fs::read_to_string(p("ec384_pkcs8.pem")).unwrap();
    let ec384_pub = std::fs::read_to_string(p("ec384_pub.pem")).unwrap();
    let tok384 =
        create_portal_access_token(&ec384_pkcs8, "ES384", "portal", "u384", "t1", 120).unwrap();
    assert_eq!(
        decode_portal_access_token(&ec384_pub, "ES384", "portal", &tok384).unwrap()["sub"],
        "u384"
    );

    for alg in ["HS256", "HS384", "HS512"] {
        let tok = create_portal_access_token("hmac-secret", alg, "portal", "uh", "t1", 60).unwrap();
        assert_eq!(
            decode_portal_access_token("hmac-secret", alg, "portal", &tok).unwrap()["sub"],
            "uh"
        );
    }

    // Algorithm confusion: HS256 token signed with public PEM must not verify as RS/ES.
    let forged_hs =
        create_portal_access_token(&rsa_pub, "HS256", "portal", "attacker", "t1", 120).unwrap();
    assert!(decode_portal_access_token(&rsa_pub, "RS256", "portal", &forged_hs).is_err());
    assert!(decode_portal_access_token(&ec_pub, "ES256", "portal", &forged_hs).is_err());

    let rs_tok =
        create_portal_access_token(&rsa_pkcs8, "RS256", "portal", "u1", "t1", 120).unwrap();
    assert!(decode_portal_access_token(&rsa_pub, "HS256", "portal", &rs_tok).is_err());
    assert!(decode_portal_access_token(&rsa_pub, "RS384", "portal", &rs_tok).is_err());

    let mut tampered = rs_tok.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == 'A' { 'B' } else { 'A' });
    assert!(decode_portal_access_token(&rsa_pub, "RS256", "portal", &tampered).is_err());

    assert!(create_portal_access_token("s", "NONE", "portal", "u1", "t1", 60).is_err());
    assert!(decode_portal_access_token("s", "NONE", "portal", &rs_tok).is_err());
}

#[tokio::test]
async fn concurrent_refresh_rotation_single_winner_inmemory_and_sqlite() {
    let _serial = TEST_SERIAL.lock().await;
    let _snapshot =
        EnvSnapshot::capture(&["AUTH_REFRESH_TOKEN_HASH_SECRET", "APP_ENV", "ENVIRONMENT"]);
    std::env::remove_var("APP_ENV");
    std::env::remove_var("ENVIRONMENT");
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "rotation-test-secret");

    let mem = Arc::new(InMemoryAuthStore::try_with_config("rotation-test-secret", 3600).unwrap());
    let rt = mem.issue_refresh("u1", "t1", "fam-mem").await.unwrap();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let m = mem.clone();
        let t = rt.clone();
        set.spawn(async move { m.validate_and_rotate_refresh(&t).await });
    }
    let mut wins = 0;
    let mut errs = 0;
    while let Some(r) = set.join_next().await {
        match r.unwrap() {
            Ok(rec) => {
                assert!(rec.revoked);
                assert_eq!(rec.family_id, "fam-mem");
                wins += 1;
            }
            Err(StoreError::Unauthorized(_)) => errs += 1,
            Err(e) => panic!("unexpected error: {e}"),
        }
    }
    assert_eq!(
        (wins, errs),
        (1, 9),
        "InMemory concurrent rotation mismatch"
    );

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("auth.db");
    let sq = Arc::new(SqliteAuthStore::open(&db).unwrap());
    let rt_sq = sq.issue_refresh("u1", "t1", "fam-sq1").await.unwrap();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let s = sq.clone();
        let t = rt_sq.clone();
        set.spawn(async move { s.validate_and_rotate_refresh(&t).await });
    }
    let mut wins = 0;
    while let Some(r) = set.join_next().await {
        if r.unwrap().is_ok() {
            wins += 1;
        }
    }
    assert_eq!(
        wins, 1,
        "Sqlite single-instance concurrent rotation must have 1 winner"
    );

    let rt_sq2 = sq.issue_refresh("u1", "t1", "fam-sq2").await.unwrap();
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..10 {
        let p = db.clone();
        let t = rt_sq2.clone();
        set.spawn(async move {
            let s = SqliteAuthStore::open(p).unwrap();
            s.validate_and_rotate_refresh(&t).await
        });
    }
    let mut wins = 0;
    while let Some(r) = set.join_next().await {
        if r.unwrap().is_ok() {
            wins += 1;
        }
    }
    assert_eq!(
        wins, 1,
        "Sqlite multi-instance concurrent rotation must have 1 winner"
    );

    let err = sq.validate_and_rotate_refresh(&rt_sq2).await.unwrap_err();
    assert!(matches!(err, StoreError::Unauthorized(_)));
    let sibling = sq.issue_refresh("u1", "t1", "fam-sq2").await.unwrap();
    let err2 = sq.validate_and_rotate_refresh(&sibling).await.unwrap_err();
    assert!(
        err2.to_string().contains("family revoked") || err2.to_string().contains("reuse"),
        "expected family revoked after replay, got: {err2}"
    );
}

#[tokio::test]
async fn pbkdf2_runs_off_async_threads_without_lock_contention_or_duplicates() {
    let _serial = TEST_SERIAL.lock().await;
    let _snapshot =
        EnvSnapshot::capture(&["AUTH_REFRESH_TOKEN_HASH_SECRET", "APP_ENV", "ENVIRONMENT"]);
    std::env::remove_var("APP_ENV");
    std::env::remove_var("ENVIRONMENT");
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "pbkdf2-test-secret");

    let dir = tempfile::tempdir().unwrap();
    let sq = Arc::new(SqliteAuthStore::open(dir.path().join("pbkdf2.db")).unwrap());
    let mem = Arc::new(InMemoryAuthStore::try_with_config("pbkdf2-test-secret", 3600).unwrap());

    tokio::time::timeout(Duration::from_secs(45), async {
        let mut set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let s = sq.clone();
            set.spawn(async move {
                s.create_user("alice", "pass-alice-1", "t1", Some("user"))
                    .await
            });
        }
        let mut sq_created = 0;
        while let Some(r) = set.join_next().await {
            match r.unwrap() {
                Ok(_) => sq_created += 1,
                Err(e) => assert_eq!(e.to_string(), "user already exists"),
            }
        }
        assert_eq!(sq_created, 1);

        let mut set = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let m = mem.clone();
            set.spawn(async move {
                m.create_user("alice", "pass-alice-1", "t1", Some("user"))
                    .await
            });
        }
        let mut mem_created = 0;
        while let Some(r) = set.join_next().await {
            match r.unwrap() {
                Ok(_) => mem_created += 1,
                Err(e) => assert_eq!(e.to_string(), "user already exists"),
            }
        }
        assert_eq!(mem_created, 1);

        let mut set = tokio::task::JoinSet::new();
        for i in 0..12 {
            let s = sq.clone();
            let m = mem.clone();
            set.spawn(async move {
                let pw = format!("pw-{i}");
                s.update_password("alice", &pw).await?;
                // Another task may overwrite the password immediately after our UPDATE;
                // verify the stored hash parses/verifies cleanly without lock stalls.
                if let Some(rec) = s.authenticate("alice", &pw).await? {
                    assert_eq!(rec.username, "alice");
                }
                assert!(s.authenticate("alice", "wrong-pw").await?.is_none());
                m.update_password("alice", &pw).await?;
                if let Some(rec) = m.authenticate("alice", &pw).await? {
                    assert_eq!(rec.username, "alice");
                }
                Ok::<_, StoreError>(())
            });
        }
        while let Some(r) = set.join_next().await {
            r.unwrap().unwrap();
        }
        // Once quiescent, the last writer's password verifies for both stores.
        let final_pw = "pw-11";
        sq.update_password("alice", final_pw).await.unwrap();
        assert!(sq.authenticate("alice", final_pw).await.unwrap().is_some());
        assert!(sq
            .authenticate("alice", "wrong-pw")
            .await
            .unwrap()
            .is_none());
        assert_eq!(sq.list_users().await.unwrap().len(), 1);
        assert_eq!(mem.list_users().await.unwrap().len(), 1);
    })
    .await
    .expect("PBKDF2 operations timed out / blocked runtime");
}

#[tokio::test]
async fn usage_check_quota_consistent_and_side_effect_free_under_concurrency() {
    let store = Arc::new(SqliteUsageStore::open_in_memory().unwrap());
    store
        .set_quota("t1", "w1", "alice", 100, true)
        .await
        .unwrap();
    store
        .record_usage("t1", "w1", "alice", "agent", "m", 30, 10, "success", None)
        .await
        .unwrap();

    let mut set = tokio::task::JoinSet::new();
    for i in 0..64 {
        let s = store.clone();
        set.spawn(async move {
            s.check_quota("t1", "w1", "alice", 60 + (i % 2) as i64, None)
                .await
        });
    }
    while let Some(r) = set.join_next().await {
        let d = r.unwrap().unwrap();
        assert_eq!(d.used_tokens, 40);
        assert_eq!(d.monthly_token_quota, Some(100));
        assert_eq!(d.remaining_tokens, Some(60));
        assert!(d.quota_enabled);
        assert_eq!(d.allowed, !d.blocked);
        assert_eq!(d.allowed, d.estimated_tokens <= 60);
    }
    assert_eq!(
        store
            .get_month_usage("t1", "w1", "alice", None)
            .await
            .unwrap(),
        40
    );
    let summary = store
        .list_usage_summary(&amf_store::UsageQuery {
            tenant_id: "t1".into(),
            workspace_id: None,
            user_id: None,
            month: None,
        })
        .await
        .unwrap();
    assert_eq!(summary.len(), 1);
    assert_eq!(summary[0].request_count, 1);
    assert_eq!(summary[0].total_tokens, 40);

    store
        .set_quota("t1", "w1", "alice", 100, false)
        .await
        .unwrap();
    let d = store
        .check_quota("t1", "w1", "alice", 10_000, None)
        .await
        .unwrap();
    assert!(d.allowed && !d.quota_enabled);
    assert_eq!(d.monthly_token_quota, Some(100));
    assert_eq!(d.remaining_tokens, None);

    assert!(store
        .check_quota("t1", "w1", "alice", 1, Some("not-a-month"))
        .await
        .is_err());
}

async fn probe_redis_url() -> Option<String> {
    let mut candidates = Vec::new();
    if let Ok(u) = std::env::var("AMF_TEST_REDIS_URL") {
        if !u.trim().is_empty() {
            candidates.push(u);
        }
    }
    candidates.push("redis://127.0.0.1:16379".to_string());
    candidates.push("redis://127.0.0.1:6379".to_string());
    for url in candidates {
        if let Ok(client) = redis::Client::open(url.clone()) {
            let fut = async {
                let mut c = client.get_multiplexed_async_connection().await?;
                redis::cmd("PING").query_async::<String>(&mut c).await
            };
            if let Ok(Ok(pong)) = tokio::time::timeout(Duration::from_millis(800), fut).await {
                if pong == "PONG" {
                    return Some(url);
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn redis_live_connection_manager_pipeline_and_atomic_rotation() {
    let _serial = TEST_SERIAL.lock().await;
    let _snapshot =
        EnvSnapshot::capture(&["AUTH_REFRESH_TOKEN_HASH_SECRET", "APP_ENV", "ENVIRONMENT"]);
    std::env::remove_var("APP_ENV");
    std::env::remove_var("ENVIRONMENT");
    std::env::set_var("AUTH_REFRESH_TOKEN_HASH_SECRET", "redis-live-secret");

    let Some(redis_url) = probe_redis_url().await else {
        eprintln!("SKIP: no local Redis reachable on 16379 or 6379");
        return;
    };
    eprintln!("Running live Redis tests against {redis_url}");
    let prefix = format!("amf_w7_test:{}", uuid::Uuid::new_v4().simple());
    let store = Arc::new(
        RedisAuthStore::with_prefix(&redis_url, "redis-live-secret", 3600, &prefix).unwrap(),
    );

    store
        .create_user("u_alice", "alice-pass-123", "t1", Some("user"))
        .await
        .unwrap();
    let dup = store
        .create_user("u_alice", "attacker-pw", "evil_tenant", Some("admin"))
        .await
        .unwrap_err();
    assert_eq!(dup.to_string(), "user already exists");
    assert!(store
        .authenticate("u_alice", "alice-pass-123")
        .await
        .unwrap()
        .is_some());
    assert!(store
        .authenticate("u_alice", "attacker-pw")
        .await
        .unwrap()
        .is_none());
    store
        .update_password("u_alice", "new-alice-pw")
        .await
        .unwrap();
    assert!(store
        .authenticate("u_alice", "new-alice-pw")
        .await
        .unwrap()
        .is_some());

    // Seed 245 extra user hashes directly to exercise >200 chunking in `list_users`.
    let client = redis::Client::open(redis_url.clone()).unwrap();
    let mut raw_conn = client.get_multiplexed_async_connection().await.unwrap();
    let mut seed_pipe = redis::pipe();
    for i in 0..245u32 {
        let username = format!("bulk_{i:04}");
        let rec = amf_store::UserRecord {
            username: username.clone(),
            password_hash: "pbkdf2_sha256$1$AAAA$AAAA".into(),
            tenant_id: "t_bulk".into(),
            role: "user".into(),
            created_at: 1_700_000_000 + i as i64,
        };
        seed_pipe
            .cmd("HSET")
            .arg(format!("{prefix}:user:{username}"))
            .arg("record")
            .arg(serde_json::to_string(&rec).unwrap())
            .cmd("SADD")
            .arg(format!("{prefix}:users"))
            .arg(&username);
    }
    let _: () = seed_pipe
        .cmd("SADD")
        .arg(format!("{prefix}:users"))
        .arg("ghost_missing_user")
        .query_async(&mut raw_conn)
        .await
        .unwrap();
    let _: () = seed_pipe.query_async(&mut raw_conn).await.unwrap();

    let users = store.list_users().await.unwrap();
    assert_eq!(users.len(), 246);
    assert!(
        users.windows(2).all(|w| w[0].username <= w[1].username),
        "list_users must be sorted by username"
    );
    assert_eq!(users[0].username, "bulk_0000");
    assert_eq!(users.last().unwrap().username, "u_alice");

    // Live cross-instance atomic rotation.
    let rt = store
        .issue_refresh("u_alice", "t1", "fam-live-1")
        .await
        .unwrap();
    let mut set = tokio::task::JoinSet::new();
    for i in 0..10 {
        let t = rt.clone();
        let url = redis_url.clone();
        let p = prefix.clone();
        set.spawn(async move {
            let s = RedisAuthStore::with_prefix(&url, "redis-live-secret", 3600, p).unwrap();
            let _ = i;
            s.validate_and_rotate_refresh(&t).await
        });
    }
    let mut wins = 0;
    while let Some(r) = set.join_next().await {
        if r.unwrap().is_ok() {
            wins += 1;
        }
    }
    assert_eq!(
        wins, 1,
        "Redis concurrent cross-instance rotation must have exactly 1 winner"
    );

    // Reuse after rotation revokes the family so sibling tokens in the family fail too.
    let rt_fam = store
        .issue_refresh("u_alice", "t1", "fam-live-2")
        .await
        .unwrap();
    let _ = store.validate_and_rotate_refresh(&rt_fam).await.unwrap();
    let reuse_err = store
        .validate_and_rotate_refresh(&rt_fam)
        .await
        .unwrap_err();
    assert!(matches!(reuse_err, StoreError::Unauthorized(_)));
    let rt_sibling = store
        .issue_refresh("u_alice", "t1", "fam-live-2")
        .await
        .unwrap();
    let sibling_err = store
        .validate_and_rotate_refresh(&rt_sibling)
        .await
        .unwrap_err();
    assert!(
        sibling_err.to_string().contains("family revoked"),
        "expected family revoked after reuse, got {sibling_err}"
    );

    // Corrupt non-JSON token record must not panic in Lua.
    let rt_bad = store
        .issue_refresh("u_alice", "t1", "fam-live-bad")
        .await
        .unwrap();
    let th = amf_store::hash_refresh_token(&rt_bad, "redis-live-secret");
    let _: () = redis::cmd("SET")
        .arg(format!("{prefix}:refresh:{th}"))
        .arg("{broken")
        .query_async(&mut raw_conn)
        .await
        .unwrap();
    let bad_err = store
        .validate_and_rotate_refresh(&rt_bad)
        .await
        .unwrap_err();
    assert!(matches!(bad_err, StoreError::Unauthorized(_)));

    let keys: Vec<String> = redis::cmd("KEYS")
        .arg(format!("{prefix}:*"))
        .query_async(&mut raw_conn)
        .await
        .unwrap_or_default();
    if !keys.is_empty() {
        let _: () = redis::cmd("DEL")
            .arg(&keys)
            .query_async(&mut raw_conn)
            .await
            .unwrap();
    }
}

use amf_store::AuthStore;
use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{patch, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path as FsPath, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

fn python_bin() -> String {
    if let Ok(p) = std::env::var("PYTHON_BIN") {
        if !p.trim().is_empty() {
            return p;
        }
    }
    ["python3", "python"]
        .into_iter()
        .find(|c| {
            Command::new(c)
                .arg("--version")
                .output()
                .map(|o| o.status.success())
                .unwrap_or(false)
        })
        .unwrap_or("python3")
        .to_string()
}
const CRATE_DIR: &str = env!("CARGO_MANIFEST_DIR");

fn repo_root() -> PathBuf {
    PathBuf::from(CRATE_DIR)
        .parent()
        .and_then(FsPath::parent)
        .map(FsPath::to_path_buf)
        .unwrap_or_else(|| PathBuf::from(CRATE_DIR))
}

fn run_bin(
    args: &[&str],
    stdin_data: &str,
    extra_env: &[(&str, &str)],
    cwd: &FsPath,
) -> std::process::Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_amf-portal-user"));
    cmd.current_dir(cwd)
        .env_remove("PORTAL_AUTH_DB")
        .env_remove("PORTAL_ACCESS_TOKEN")
        .env("REDIS_URL", "")
        .envs(extra_env.iter().copied())
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn binary");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_data.as_bytes())
        .expect("write stdin");
    child.wait_with_output().expect("wait binary")
}

fn verify_via_python(db_path: &FsPath, username: &str, password: &str) -> Value {
    let py_bin = python_bin();
    let code = r#"
import importlib.util, json, sys
from pathlib import Path
auth_path = Path(sys.argv[1])
spec = importlib.util.spec_from_file_location("amf_auth_store_check", auth_path)
mod = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = mod
spec.loader.exec_module(mod)
db_path, username, password = sys.argv[2], sys.argv[3], sys.argv[4]
store = mod.SQLiteAuthStore(db_path=db_path)
rec = store.authenticate(username=username, password=password)
out = {"ok": rec is not None}
if rec is not None:
    out["username"] = rec.username
    out["tenant_id"] = rec.tenant_id
    out["role"] = rec.role
    out["password_hash"] = rec.password_hash
    out["created_at"] = rec.created_at
print(json.dumps(out))
"#;
    let auth_file = repo_root().join("agent_runtime/product/auth_store.py");
    let out = Command::new(&py_bin)
        .arg("-c")
        .arg(code)
        .env("PYTHONPATH", repo_root())
        .arg(&auth_file)
        .arg(db_path)
        .arg(username)
        .arg(password)
        .output()
        .expect("run python auth_store");
    assert!(
        out.status.success(),
        "python failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn repr_and_path_helpers_match_python() {
    assert_eq!(amf_portal_user::py_str_repr("admin"), "'admin'");
    assert_eq!(amf_portal_user::py_str_repr("it's"), "\"it's\"");
    assert_eq!(amf_portal_user::py_str_repr("say \"hi\""), "'say \"hi\"'");
    assert_eq!(amf_portal_user::py_str_repr("both'\"x"), "'both\\'\"x'");
    assert_eq!(amf_portal_user::py_str_repr("a\nb"), "'a\\nb'");
    assert_eq!(amf_portal_user::py_str_repr(""), "''");

    assert_eq!(amf_portal_user::py_path_display(""), ".");
    assert_eq!(amf_portal_user::py_path_display("./"), ".");
    assert_eq!(amf_portal_user::py_path_display("./a"), "a");
    assert_eq!(amf_portal_user::py_path_display("a//b/"), "a/b");
    assert_eq!(
        amf_portal_user::py_path_display("sub//./auth.db"),
        "sub/auth.db"
    );
    assert_eq!(amf_portal_user::py_path_display("//a//b"), "//a/b");
    assert_eq!(amf_portal_user::py_path_display("///a"), "/a");
    assert_eq!(amf_portal_user::py_path_display("a/../b"), "a/../b");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn creates_user_in_temp_sqlite_authenticates_in_rust_and_python() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("portal_auth.db");

    let out = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "admin",
            "--password-stdin",
        ],
        "password123\n",
        &[],
        tmp.path(),
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        format!(
            "Portal user 'admin' created (tenant_id='admin', role='admin', db={})\n",
            db.display()
        )
    );

    let raw_conn = rusqlite::Connection::open(&db).unwrap();
    let (hash, tenant, role, created_at): (String, String, String, i64) = raw_conn
        .query_row(
            "SELECT password_hash, tenant_id, role, created_at FROM portal_users WHERE username='admin'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    assert!(created_at > 1_700_000_000);
    assert_eq!(tenant, "admin");
    assert_eq!(role, "admin");
    let parts: Vec<&str> = hash.split('$').collect();
    assert_eq!(parts.len(), 4);
    assert_eq!(parts[0], "pbkdf2_sha256");
    assert_eq!(parts[1], "150000");
    assert_eq!(parts[2].len(), 22);
    assert_eq!(parts[3].len(), 43);
    assert!(!parts[2].contains('='));
    assert!(!parts[3].contains('='));
    assert!(amf_store::verify_password("password123", &hash));

    // Rust `amf_store::SqliteAuthStore` (used by Rust gateway) authenticates immediately.
    let store = amf_store::SqliteAuthStore::open_with_redis(&db, Some("")).unwrap();
    let rec = store
        .authenticate("admin", "password123")
        .await
        .unwrap()
        .expect("rust store authenticate");
    assert_eq!(rec.username, "admin");
    assert_eq!(rec.tenant_id, "admin");
    assert_eq!(rec.role, "admin");
    assert!(store
        .authenticate("admin", "wrong-password")
        .await
        .unwrap()
        .is_none());

    // Python `SQLiteAuthStore.verify_password` authenticates immediately.
    let py = verify_via_python(&db, "admin", "password123");
    assert_eq!(py["ok"], true);
    assert_eq!(py["role"], "admin");
    assert_eq!(py["tenant_id"], "admin");
    assert_eq!(py["password_hash"], hash);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn portal_auth_db_env_normalization_duplicate_and_replace_password() {
    let tmp = tempfile::tempdir().unwrap();
    let out1 = run_bin(
        &[
            "--username",
            "  employee  ",
            "--tenant-id",
            "  tenant_acme ",
            "--role",
            "user",
            "--password-stdin",
        ],
        "password123\n",
        &[("PORTAL_AUTH_DB", "sub//./auth.db")],
        tmp.path(),
    );
    assert!(out1.status.success());
    assert_eq!(
        String::from_utf8_lossy(&out1.stdout),
        "Portal user '  employee  ' created (tenant_id='  tenant_acme ', role='user', db=sub/auth.db)\n"
    );
    let db = tmp.path().join("sub/auth.db");
    assert!(db.exists());

    let dup = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "employee",
            "--password-stdin",
        ],
        "newpass123\n",
        &[],
        tmp.path(),
    );
    assert_eq!(dup.status.code(), Some(1));
    assert!(dup.stdout.is_empty());
    assert_eq!(
        String::from_utf8_lossy(&dup.stderr),
        "create_portal_user failed: user 'employee' already exists; pass --replace-password to update it\n"
    );

    let rep = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "employee",
            "--tenant-id",
            "t2",
            "--role",
            "admin",
            "--replace-password",
            "--password-stdin",
        ],
        "password456\n",
        &[],
        tmp.path(),
    );
    assert!(rep.status.success());
    assert_eq!(
        String::from_utf8_lossy(&rep.stdout),
        format!(
            "Portal user 'employee' updated (tenant_id='t2', role='admin', db={})\n",
            db.display()
        )
    );

    let store = amf_store::SqliteAuthStore::open_with_redis(&db, Some("")).unwrap();
    assert!(store
        .authenticate("employee", "password123")
        .await
        .unwrap()
        .is_none());
    let updated = store
        .authenticate("employee", "password456")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(updated.tenant_id, "t2");
    assert_eq!(updated.role, "admin");

    assert_eq!(
        verify_via_python(&db, "employee", "password123")["ok"],
        false
    );
    assert_eq!(
        verify_via_python(&db, "employee", "password456")["role"],
        "admin"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn python_created_user_is_detected_and_replaceable_by_rust() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("py_auth.db");

    let code = r#"
import importlib.util, sys
from pathlib import Path
spec = importlib.util.spec_from_file_location("amf_auth_store_py", sys.argv[1])
mod = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = mod
spec.loader.exec_module(mod)
store = mod.SQLiteAuthStore(db_path=sys.argv[2])
store.create_user(username="pyuser", password="pypassword123", tenant_id="t_py", role="user")
"#;
    let auth_file = repo_root().join("agent_runtime/product/auth_store.py");
    let st = Command::new(python_bin())
        .arg("-c")
        .arg(code)
        .env("PYTHONPATH", repo_root())
        .arg(&auth_file)
        .arg(&db)
        .status()
        .unwrap();
    assert!(st.success());

    let dup = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "pyuser",
            "--password-stdin",
        ],
        "newpass123\n",
        &[],
        tmp.path(),
    );
    assert_eq!(dup.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&dup.stderr).contains("already exists"));

    let rep = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "pyuser",
            "--tenant-id",
            "t_py2",
            "--role",
            "user",
            "--replace-password",
            "--password-stdin",
        ],
        "rustpassword456\n",
        &[],
        tmp.path(),
    );
    assert!(rep.status.success());
    assert_eq!(
        verify_via_python(&db, "pyuser", "rustpassword456")["ok"],
        true
    );
}

#[test]
fn error_messages_and_exit_codes_match_python() {
    let tmp = tempfile::tempdir().unwrap();
    let cases: Vec<(Vec<&str>, &str, i32, &str)> = vec![
        (
            vec!["--username", "alice", "--password-stdin"],
            "short\n",
            1,
            "create_portal_user failed: password must be at least 8 characters\n",
        ),
        (
            vec!["--username", "alice", "--password-stdin"],
            "\n",
            1,
            "create_portal_user failed: password from stdin is empty\n",
        ),
        (
            vec!["--username", "   ", "--password-stdin"],
            "password123\n",
            1,
            "create_portal_user failed: username is required\n",
        ),
        (
            vec![
                "--username",
                "alice",
                "--tenant-id",
                "  ",
                "--password-stdin",
            ],
            "password123\n",
            1,
            "create_portal_user failed: tenant id is required\n",
        ),
        (
            vec!["--username", "alice", "--role", "ADMIN", "--password-stdin"],
            "password123\n",
            2,
            "invalid value 'ADMIN'",
        ),
        (vec!["--password-stdin"], "password123\n", 2, "--username"),
    ];

    for (args, stdin_data, expected_code, expected_err_substr) in cases {
        let mut full_args = vec!["--db-path", "test.db"];
        full_args.extend(args.iter().copied());
        let out = run_bin(&full_args, stdin_data, &[], tmp.path());
        assert_eq!(
            out.status.code(),
            Some(expected_code),
            "args={args:?} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        if expected_code == 1 {
            assert_eq!(stderr, expected_err_substr, "args={args:?}");
        } else {
            assert!(
                stderr.contains(expected_err_substr),
                "expected {expected_err_substr:?} in {stderr:?}"
            );
        }
        assert!(out.stdout.is_empty());
    }
}

#[test]
fn interactive_prompt_mode_reads_two_matching_lines() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("interactive.db");
    let ok = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "promptuser",
        ],
        "password789\npassword789\n",
        &[],
        tmp.path(),
    );
    assert!(
        ok.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(String::from_utf8_lossy(&ok.stderr).contains("Password:"));
    assert!(String::from_utf8_lossy(&ok.stderr).contains("Confirm password:"));
    assert_eq!(
        verify_via_python(&db, "promptuser", "password789")["ok"],
        true
    );

    let mismatch = run_bin(
        &["--db-path", db.to_str().unwrap(), "--username", "otheruser"],
        "password789\npassword000\n",
        &[],
        tmp.path(),
    );
    assert_eq!(mismatch.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&mismatch.stderr).contains("passwords do not match"));
}

#[test]
fn legacy_schema_without_role_column_is_migrated() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(
            "CREATE TABLE portal_users (username TEXT PRIMARY KEY, password_hash TEXT NOT NULL, tenant_id TEXT NOT NULL, created_at INTEGER NOT NULL);",
        )
        .unwrap();
    }
    let out = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "legacy_new",
            "--password-stdin",
        ],
        "password123\n",
        &[],
        tmp.path(),
    );
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        verify_via_python(&db, "legacy_new", "password123")["ok"],
        true
    );
}

#[test]
fn directory_as_db_path_matches_python_error_and_update_alias_works() {
    let tmp = tempfile::tempdir().unwrap();
    let dir_as_db = tmp.path().join("adir");
    std::fs::create_dir_all(&dir_as_db).unwrap();
    let out = run_bin(
        &[
            "--db-path",
            dir_as_db.to_str().unwrap(),
            "--username",
            "alice",
            "--password-stdin",
        ],
        "password123\n",
        &[],
        tmp.path(),
    );
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        "create_portal_user failed: unable to open database file\n"
    );

    let db = tmp.path().join("alias.db");
    let c = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "u1",
            "--password-stdin",
        ],
        "password123\n",
        &[],
        tmp.path(),
    );
    assert!(c.status.success());
    let u = run_bin(
        &[
            "--db-path",
            db.to_str().unwrap(),
            "--username",
            "u1",
            "--update",
            "--password-stdin",
        ],
        "password999\n",
        &[],
        tmp.path(),
    );
    assert!(u.status.success());
    assert_eq!(verify_via_python(&db, "u1", "password999")["ok"], true);
}

#[derive(Default)]
struct PortalMockState {
    users: Mutex<HashMap<String, Value>>,
}

async fn mock_login(
    State(state): State<Arc<PortalMockState>>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let _ = state;
    let _ = body;
    Json(json!({"access_token": "mock-admin-token", "token_type": "bearer"}))
}

async fn mock_create_user(
    State(state): State<Arc<PortalMockState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let auth_ok = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(|s| s == "Bearer mock-admin-token")
        .unwrap_or(false);
    if !auth_ok {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"detail": "not authenticated"})),
        );
    }
    let username = body["username"].as_str().unwrap().to_string();
    let mut users = state.users.lock().unwrap();
    if users.contains_key(&username) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": "user already exists"})),
        );
    }
    users.insert(username, body);
    (StatusCode::OK, Json(json!({"status": "ok"})))
}

async fn mock_patch_user(
    State(state): State<Arc<PortalMockState>>,
    Path(username): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut users = state.users.lock().unwrap();
    if let Some(u) = users.get_mut(&username) {
        u["role"] = body["role"].clone();
        u["tenant_id"] = body["tenant_id"].clone();
    }
    Json(json!({"status": "ok"}))
}

async fn mock_password_reset(
    State(state): State<Arc<PortalMockState>>,
    Path(username): Path<String>,
    Json(body): Json<Value>,
) -> Json<Value> {
    let mut users = state.users.lock().unwrap();
    if let Some(u) = users.get_mut(&username) {
        u["password"] = body["new_password"].clone();
    }
    Json(json!({"status": "ok"}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn url_mode_creates_and_replaces_via_admin_api() {
    let state = Arc::new(PortalMockState::default());
    let app = Router::new()
        .route("/portal/v1/login", post(mock_login))
        .route("/portal/v1/admin/users", post(mock_create_user))
        .route("/portal/v1/admin/users/{username}", patch(mock_patch_user))
        .route(
            "/portal/v1/admin/users/{username}/password",
            post(mock_password_reset),
        )
        .with_state(Arc::clone(&state));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let url = format!("http://{addr}");
    let tmp = tempfile::tempdir().unwrap();

    let out1 = run_bin(
        &[
            "--url",
            &url,
            "--admin-username",
            "admin",
            "--admin-password",
            "adminpass123",
            "--username",
            "remoteuser",
            "--tenant-id",
            "t_remote",
            "--role",
            "user",
            "--password-stdin",
        ],
        "password123\n",
        &[],
        tmp.path(),
    );
    assert!(
        out1.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert!(String::from_utf8_lossy(&out1.stdout).contains("created"));

    let dup = run_bin(
        &[
            "--url",
            &url,
            "--token",
            "mock-admin-token",
            "--username",
            "remoteuser",
            "--password-stdin",
        ],
        "password123\n",
        &[],
        tmp.path(),
    );
    assert_eq!(dup.status.code(), Some(1));

    let out2 = run_bin(
        &[
            "--url",
            &url,
            "--token",
            "mock-admin-token",
            "--username",
            "remoteuser",
            "--tenant-id",
            "t_new",
            "--role",
            "admin",
            "--replace-password",
            "--password-stdin",
        ],
        "password999\n",
        &[],
        tmp.path(),
    );
    assert!(
        out2.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(String::from_utf8_lossy(&out2.stdout).contains("updated"));

    let users = state.users.lock().unwrap();
    assert_eq!(users["remoteuser"]["password"], "password999");
    assert_eq!(users["remoteuser"]["tenant_id"], "t_new");
    assert_eq!(users["remoteuser"]["role"], "admin");
}

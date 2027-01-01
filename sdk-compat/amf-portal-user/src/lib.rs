//! Parity implementation of `scripts/create_portal_user.py` at AMF `9496a68`.
//!
//! Writes directly to the `portal_users` table of `PORTAL_AUTH_DB` using the
//! exact schema, PBKDF2-SHA256 (`pbkdf2_sha256$150000$<b64url salt>$<b64url digest>`)
//! hash format, role normalization, and `--replace-password` semantics shared by
//! Python `agent_runtime.product.auth_store.SQLiteAuthStore` and Rust
//! `amf_store::SqliteAuthStore`.

use amf_store::{hash_password, normalize_user_role};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Fallback DB path relative to the repository root (`.runtime/portal_auth.db`),
/// matching Python `DEFAULT_DB_PATH = REPO_ROOT / ".runtime" / "portal_auth.db"`.
pub const DEFAULT_RELATIVE_DB_PATH: &str = ".runtime/portal_auth.db";

pub const DEFAULT_TENANT_ID: &str = "admin";
pub const DEFAULT_ROLE: &str = "admin";
pub const MIN_PASSWORD_LEN_CHARS: usize = 8;

/// Default repository root (`<manifest_dir>/../..`) so the built binary finds
/// `<repo>/.runtime/portal_auth.db` the same way the Python script finds
/// `Path(__file__).resolve().parents[1] / ".runtime/portal_auth.db"`.
pub fn default_repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Resolve the raw `--db-path` / `PORTAL_AUTH_DB` string, applying Python
/// `str(Path(raw))` lexical normalization for display and opening.
pub fn resolve_db_path(cli_db_path: Option<&str>) -> (String, PathBuf) {
    let raw = match cli_db_path {
        Some(v) => v.to_string(),
        None => std::env::var("PORTAL_AUTH_DB").unwrap_or_else(|_| {
            let default_abs = default_repo_root().join(DEFAULT_RELATIVE_DB_PATH);
            default_abs.to_string_lossy().into_owned()
        }),
    };
    let display = py_path_display(&raw);
    (display.clone(), PathBuf::from(&display))
}

/// Equivalent of `str(Path(value))` in Python 3.12 `pathlib`:
/// - collapses repeated `/` (preserving a leading `//` POSIX special root),
/// - removes `.` components and trailing slashes,
/// - keeps `..` components literal,
/// - returns `.` for empty input.
pub fn py_path_display(raw: &str) -> String {
    if raw.is_empty() {
        return ".".to_string();
    }
    let root = if raw.starts_with("//") && !raw.starts_with("///") {
        "//"
    } else if raw.starts_with('/') {
        "/"
    } else {
        ""
    };
    let parts: Vec<&str> = raw
        .split('/')
        .filter(|seg| !seg.is_empty() && *seg != ".")
        .collect();
    if parts.is_empty() {
        return if root.is_empty() {
            ".".to_string()
        } else {
            root.to_string()
        };
    }
    format!("{root}{}", parts.join("/"))
}

/// Python `repr(str)` for the strings printed by `create_portal_user.py`
/// (`{args.username!r}`, `{args.tenant_id!r}`, `{args.role!r}`).
pub fn py_str_repr(value: &str) -> String {
    let has_single = value.contains('\'');
    let has_double = value.contains('"');
    let quote = if has_single && !has_double { '"' } else { '\'' };
    let mut out = String::with_capacity(value.len() + 2);
    out.push(quote);
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c if is_python_printable(c) => out.push(c),
            c => {
                let code = c as u32;
                if code < 0x100 {
                    out.push_str(&format!("\\x{code:02x}"));
                } else if code < 0x10000 {
                    out.push_str(&format!("\\u{code:04x}"));
                } else {
                    out.push_str(&format!("\\U{code:08x}"));
                }
            }
        }
    }
    out.push(quote);
    out
}

fn is_python_printable(c: char) -> bool {
    if c == ' ' {
        return true;
    }
    if c.is_control() || (c as u32) == 0x7f {
        return false;
    }
    // Exclude common Unicode non-printable separators (Zs except space, Cf, Cs, Co, Cn).
    !matches!(
        c as u32,
        0x00a0..=0x00ad
            | 0x0600..=0x0605
            | 0x061c
            | 0x06dd
            | 0x070f
            | 0x0890..=0x0891
            | 0x08e2
            | 0x1680
            | 0x180e
            | 0x2000..=0x200f
            | 0x2028..=0x202e
            | 0x205f..=0x2064
            | 0x2066..=0x206f
            | 0x3000
            | 0xd800..=0xf8ff
            | 0xfeff
            | 0xfff9..=0xfffb
    )
}

/// Arguments for creating or updating a Portal user.
#[derive(Debug, Clone)]
pub struct CreateUserRequest {
    pub username: String,
    pub password: String,
    pub tenant_id: String,
    pub role: String,
    pub db_path: PathBuf,
    pub replace_password: bool,
}

impl CreateUserRequest {
    pub fn validate_password(password: &str) -> Result<(), String> {
        if password.chars().count() < MIN_PASSWORD_LEN_CHARS {
            return Err("password must be at least 8 characters".to_string());
        }
        Ok(())
    }

    pub fn normalized(&self) -> Result<(String, String, String), String> {
        let username = self.username.trim().to_string();
        let tenant_id = self.tenant_id.trim().to_string();
        let role = self.role.trim().to_ascii_lowercase();
        if username.is_empty() {
            return Err("username is required".to_string());
        }
        if tenant_id.is_empty() {
            return Err("tenant id is required".to_string());
        }
        if role != "admin" && role != "user" {
            return Err("role must be admin or user".to_string());
        }
        Self::validate_password(&self.password)?;
        Ok((username, tenant_id, role))
    }
}

fn now_ts_s() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn refresh_token_ttl_s() -> i64 {
    std::env::var("AUTH_REFRESH_TOKEN_TTL_S")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(2_592_000)
        .max(1)
}

fn open_connection(db_path: &Path) -> Result<Connection, String> {
    if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent).map_err(sqlite_io_message)?;
    }
    let conn = Connection::open(db_path).map_err(|e| sqlite_error_message(&e))?;
    conn.busy_timeout(Duration::from_millis(30_000))
        .map_err(|e| sqlite_error_message(&e))?;
    conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
        .map_err(|e| sqlite_error_message(&e))?;
    Ok(conn)
}

fn sqlite_io_message(e: std::io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("{e} (os error {code})"),
        None => e.to_string(),
    }
}

fn sqlite_error_message(e: &rusqlite::Error) -> String {
    match e {
        rusqlite::Error::SqliteFailure(code, _) if code.code == rusqlite::ErrorCode::CannotOpen => {
            "unable to open database file".to_string()
        }
        other => other.to_string(),
    }
}

fn init_schema(conn: &Connection) -> Result<(), String> {
    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS portal_users (
          username TEXT PRIMARY KEY,
          password_hash TEXT NOT NULL,
          tenant_id TEXT NOT NULL,
          role TEXT NOT NULL DEFAULT 'user',
          created_at INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|e| sqlite_error_message(&e))?;

    let has_role = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(portal_users)")
            .map_err(|e| sqlite_error_message(&e))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(|e| sqlite_error_message(&e))?;
        let mut found = false;
        for r in rows {
            if r.map_err(|e| sqlite_error_message(&e))? == "role" {
                found = true;
            }
        }
        found
    };
    if !has_role {
        conn.execute(
            "ALTER TABLE portal_users ADD COLUMN role TEXT NOT NULL DEFAULT 'user'",
            [],
        )
        .map_err(|e| sqlite_error_message(&e))?;
    }

    conn.execute(
        "UPDATE portal_users SET role='admin' WHERE (tenant_id='admin' OR tenant_id LIKE 'admin_%' OR tenant_id LIKE 'admin:%') AND (role IS NULL OR role='' OR role='user')",
        [],
    )
    .map_err(|e| sqlite_error_message(&e))?;

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS portal_refresh_tokens (
          token_hash TEXT PRIMARY KEY,
          family_id TEXT NOT NULL,
          username TEXT NOT NULL,
          tenant_id TEXT NOT NULL,
          revoked INTEGER NOT NULL,
          issued_at INTEGER NOT NULL,
          expires_at INTEGER NOT NULL,
          FOREIGN KEY(username) REFERENCES portal_users(username)
        );
        "#,
    )
    .map_err(|e| sqlite_error_message(&e))?;

    let has_expires_at = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(portal_refresh_tokens)")
            .map_err(|e| sqlite_error_message(&e))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(|e| sqlite_error_message(&e))?;
        let mut found = false;
        for r in rows {
            if r.map_err(|e| sqlite_error_message(&e))? == "expires_at" {
                found = true;
            }
        }
        found
    };
    if !has_expires_at {
        conn.execute(
            "ALTER TABLE portal_refresh_tokens ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(|e| sqlite_error_message(&e))?;
        conn.execute(
            "UPDATE portal_refresh_tokens SET expires_at=issued_at+? WHERE expires_at=0",
            params![refresh_token_ttl_s()],
        )
        .map_err(|e| sqlite_error_message(&e))?;
    }

    conn.execute_batch(
        r#"
        CREATE TABLE IF NOT EXISTS portal_refresh_families (
          family_id TEXT PRIMARY KEY,
          revoked INTEGER NOT NULL
        );
        "#,
    )
    .map_err(|e| sqlite_error_message(&e))?;

    Ok(())
}

fn get_user_exists(conn: &Connection, username: &str) -> Result<bool, String> {
    conn.query_row(
        "SELECT 1 FROM portal_users WHERE username=?",
        params![username],
        |_| Ok(()),
    )
    .optional()
    .map(|opt| opt.is_some())
    .map_err(|e| sqlite_error_message(&e))
}

/// Perform the SQLite create / `--replace-password` update and return `"created"`
/// or `"updated"` exactly like `create_portal_user()` in Python.
pub fn create_or_update_sqlite(req: &CreateUserRequest) -> Result<&'static str, String> {
    let (username, tenant_id, role) = req.normalized()?;
    let conn = open_connection(&req.db_path)?;
    init_schema(&conn)?;

    let existing = get_user_exists(&conn, &username)?;
    if existing {
        if !req.replace_password {
            return Err(format!(
                "user {} already exists; pass --replace-password to update it",
                py_str_repr(&username)
            ));
        }
        // Match Python order: store.update_user(...) then store.update_password(...).
        let next_role = normalize_user_role(Some(&role), &tenant_id);
        let updated_user = conn
            .execute(
                "UPDATE portal_users SET tenant_id=?, role=? WHERE username=?",
                params![tenant_id, next_role, username],
            )
            .map_err(|e| sqlite_error_message(&e))?;
        if updated_user == 0 {
            return Err("user not found".to_string());
        }
        let hash = hash_password(&req.password);
        let updated_pw = conn
            .execute(
                "UPDATE portal_users SET password_hash=? WHERE username=?",
                params![hash, username],
            )
            .map_err(|e| sqlite_error_message(&e))?;
        if updated_pw == 0 {
            return Err("user not found".to_string());
        }
        return Ok("updated");
    }

    let password_hash = hash_password(&req.password);
    let normalized_role = normalize_user_role(Some(&role), &tenant_id);
    let created_at = now_ts_s();
    conn.execute(
        "INSERT INTO portal_users(username, password_hash, tenant_id, role, created_at) VALUES (?,?,?,?,?)",
        params![username, password_hash, tenant_id, normalized_role, created_at],
    )
    .map_err(|e| match e {
        rusqlite::Error::SqliteFailure(ref code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            "user already exists".to_string()
        }
        other => sqlite_error_message(&other),
    })?;

    Ok("created")
}

fn format_success_line(
    raw_username: &str,
    action: &str,
    raw_tenant_id: &str,
    raw_role: &str,
    db_display: &str,
) -> String {
    format!(
        "Portal user {} {} (tenant_id={}, role={}, db={})",
        py_str_repr(raw_username),
        action,
        py_str_repr(raw_tenant_id),
        py_str_repr(raw_role),
        db_display
    )
}

/// Format the success line for SQLite mode.
pub fn format_sqlite_success(
    raw_username: &str,
    action: &str,
    raw_tenant_id: &str,
    raw_role: &str,
    db_display: &str,
) -> String {
    format_success_line(raw_username, action, raw_tenant_id, raw_role, db_display)
}

/// Optional `--url` mode: provision a user via the Portal admin HTTP API
/// (`/portal/v1/admin/users`, `PATCH .../{username}`,
/// `POST .../{username}/password`) using an admin bearer token.
pub struct UrlModeOptions<'a> {
    pub base_url: &'a str,
    pub token: Option<&'a str>,
    pub admin_username: Option<&'a str>,
    pub admin_password: Option<&'a str>,
}

pub async fn create_or_update_via_url(
    req: &CreateUserRequest,
    opts: &UrlModeOptions<'_>,
) -> Result<(&'static str, String), String> {
    let (username, tenant_id, role) = req.normalized()?;
    let base = opts.base_url.trim_end_matches('/').to_string();
    if base.is_empty() {
        return Err("--url must be non-empty".to_string());
    }
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;

    let token = match opts.token.map(str::trim).filter(|s| !s.is_empty()) {
        Some(t) => t.to_string(),
        None => {
            let au = opts.admin_username.unwrap_or("").trim().to_string();
            let ap = opts.admin_password.unwrap_or("");
            if au.is_empty() || ap.is_empty() {
                return Err(
                    "--url mode requires --token (or PORTAL_ACCESS_TOKEN) or --admin-username/--admin-password"
                        .to_string(),
                );
            }
            let resp = client
                .post(format!("{base}/portal/v1/login"))
                .json(&json!({"username": au, "password": ap}))
                .send()
                .await
                .map_err(|e| format!("portal login request failed: {e}"))?;
            let status = resp.status();
            let body: Value = resp.json().await.unwrap_or(Value::Null);
            if !status.is_success() {
                return Err(format!(
                    "portal login failed (HTTP {}): {}",
                    status.as_u16(),
                    extract_detail(&body)
                ));
            }
            extract_access_token(&body)
                .ok_or_else(|| "portal login response missing access_token".to_string())?
        }
    };

    let create_resp = client
        .post(format!("{base}/portal/v1/admin/users"))
        .bearer_auth(&token)
        .json(&json!({
            "username": username,
            "password": req.password,
            "role": role,
            "tenant_id": tenant_id,
        }))
        .send()
        .await
        .map_err(|e| format!("portal create user request failed: {e}"))?;

    let create_status = create_resp.status();
    let create_body: Value = create_resp.json().await.unwrap_or(Value::Null);
    let db_label = format!("url={base}");
    if create_status.is_success()
        && create_body.get("status").and_then(Value::as_str) != Some("error")
    {
        return Ok((
            "created",
            format_success_line(
                &req.username,
                "created",
                &req.tenant_id,
                &req.role,
                &db_label,
            ),
        ));
    }

    let detail = extract_detail(&create_body);
    let duplicate = detail.contains("already exists")
        || detail.to_ascii_lowercase().contains("already exist")
        || create_status.as_u16() == 409;
    if duplicate && req.replace_password {
        let patch = client
            .patch(format!(
                "{base}/portal/v1/admin/users/{}",
                urlencoding_segment(&username)
            ))
            .bearer_auth(&token)
            .json(&json!({"tenant_id": tenant_id, "role": role}))
            .send()
            .await
            .map_err(|e| format!("portal update user request failed: {e}"))?;
        if !patch.status().is_success() {
            let body: Value = patch.json().await.unwrap_or(Value::Null);
            return Err(format!("update user failed: {}", extract_detail(&body)));
        }
        let pw = client
            .post(format!(
                "{base}/portal/v1/admin/users/{}/password",
                urlencoding_segment(&username)
            ))
            .bearer_auth(&token)
            .json(&json!({"new_password": req.password}))
            .send()
            .await
            .map_err(|e| format!("portal reset password request failed: {e}"))?;
        if !pw.status().is_success() {
            let body: Value = pw.json().await.unwrap_or(Value::Null);
            return Err(format!("update password failed: {}", extract_detail(&body)));
        }
        return Ok((
            "updated",
            format_success_line(
                &req.username,
                "updated",
                &req.tenant_id,
                &req.role,
                &db_label,
            ),
        ));
    }

    if duplicate {
        return Err(format!(
            "user {} already exists; pass --replace-password to update it",
            py_str_repr(&username)
        ));
    }
    Err(format!(
        "portal create user failed (HTTP {}): {}",
        create_status.as_u16(),
        detail
    ))
}

fn extract_detail(body: &Value) -> String {
    body.get("detail")
        .map(|d| {
            d.as_str()
                .map(str::to_string)
                .unwrap_or_else(|| d.to_string())
        })
        .or_else(|| {
            body.get("message")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_else(|| body.to_string())
}

fn extract_access_token(body: &Value) -> Option<String> {
    body.get("access_token")
        .or_else(|| body.get("data").and_then(|d| d.get("access_token")))
        .or_else(|| body.get("tokens").and_then(|d| d.get("access_token")))
        .and_then(Value::as_str)
        .map(str::to_string)
}

fn urlencoding_segment(seg: &str) -> String {
    let mut out = String::new();
    for b in seg.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(*b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Interactive `getpass` equivalent (`Password: ` then `Confirm password: `).
///
/// Disables terminal echo when stdin is a TTY (restoring it on all exit paths);
/// falls back to reading from stdin when input is piped (matching Python
/// `getpass` fallback behavior).
pub fn read_password_prompted() -> Result<String, String> {
    let pw = read_single_hidden_prompt("Password: ")?;
    let confirm = read_single_hidden_prompt("Confirm password: ")?;
    if pw != confirm {
        return Err("passwords do not match".to_string());
    }
    Ok(pw)
}

fn read_single_hidden_prompt(prompt: &str) -> Result<String, String> {
    use std::io::{BufRead, Write};
    #[cfg(unix)]
    {
        let stdin_is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
        if stdin_is_tty {
            let mut old_termios: libc::termios = unsafe { std::mem::zeroed() };
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")
                .ok();
            let fd = tty
                .as_ref()
                .map(std::os::fd::AsRawFd::as_raw_fd)
                .unwrap_or(libc::STDIN_FILENO);
            let mut have_termios = unsafe { libc::tcgetattr(fd, &mut old_termios) } == 0;
            if have_termios {
                let mut new_termios = old_termios;
                new_termios.c_lflag &= !libc::ECHO;
                have_termios = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &new_termios) } == 0;
            }
            eprint!("{prompt}");
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            let read_res = std::io::stdin().lock().read_line(&mut line);
            if have_termios {
                unsafe { libc::tcsetattr(fd, libc::TCSANOW, &old_termios) };
            }
            eprintln!();
            read_res.map_err(|e| e.to_string())?;
            return Ok(strip_trailing_newlines(&line).to_string());
        }
    }
    eprint!("{prompt}");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    Ok(strip_trailing_newlines(&line).to_string())
}

/// Read one password line from stdin for `--password-stdin`
/// (`sys.stdin.readline().rstrip("\n")`, error `"password from stdin is empty"`).
pub fn read_password_stdin_line<R: std::io::BufRead>(reader: R) -> Result<String, String> {
    let mut line = String::new();
    let mut reader = reader;
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    let stripped = strip_trailing_newlines(&line).to_string();
    if stripped.is_empty() {
        return Err("password from stdin is empty".to_string());
    }
    Ok(stripped)
}

fn strip_trailing_newlines(s: &str) -> &str {
    s.trim_end_matches('\n')
}

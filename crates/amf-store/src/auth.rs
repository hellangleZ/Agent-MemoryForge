use async_trait::async_trait;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use jsonwebtoken::{decode, Algorithm, DecodingKey, EncodingKey, Header, Validation};
use parking_lot::Mutex;
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use std::{collections::HashMap, path::Path, sync::Arc};
use subtle::ConstantTimeEq;

use crate::{
    error::{StoreError, StoreResult},
    is_admin_tenant_id,
};
use crate::auth_redis::RedisAuthStore;

const DEFAULT_PBKDF2_ITERATIONS: u32 = 150_000;
const DEFAULT_REFRESH_TTL_S: i64 = 2_592_000;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UserRecord {
    pub username: String,
    pub password_hash: String,
    pub tenant_id: String,
    pub role: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefreshRecord {
    pub family_id: String,
    pub token_hash: String,
    pub username: String,
    pub tenant_id: String,
    pub revoked: bool,
    pub issued_at: i64,
    pub expires_at: i64,
}

pub fn normalize_user_role(role: Option<&str>, tenant_id: &str) -> String {
    match role.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "admin" | "administrator" | "owner" => "admin".into(),
        "user" | "member" | "employee" | "staff" => "user".into(),
        _ => {
            if is_admin_tenant_id(tenant_id) {
                "admin".into()
            } else {
                "user".into()
            }
        }
    }
}

pub fn hash_password(password: &str) -> String {
    hash_password_with_iterations(password, DEFAULT_PBKDF2_ITERATIONS)
}

pub fn hash_password_with_iterations(password: &str, iterations: u32) -> String {
    let mut salt = [0u8; 16];
    rand::rngs::OsRng.fill_bytes(&mut salt);
    let mut digest = [0u8; 32];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut digest);
    format!(
        "pbkdf2_sha256${iterations}${}${}",
        URL_SAFE_NO_PAD.encode(salt),
        URL_SAFE_NO_PAD.encode(digest)
    )
}

pub fn verify_password(password: &str, password_hash: &str) -> bool {
    // Python: scheme, iterations_s, salt_b64, digest_b64 = password_hash.split("$", 3)
    let parts: Vec<&str> = password_hash.splitn(4, '$').collect();
    if parts.len() != 4 || parts[0] != "pbkdf2_sha256" {
        return false;
    }
    let Ok(iterations) = parts[1].trim().parse::<u32>() else {
        return false;
    };
    if iterations == 0 {
        return false;
    }
    // Python uses `base64.urlsafe_b64decode(s + "==")` (binascii) which is indifferent to
    // trailing '=' padding. Use the indifferent decoder so padded and unpadded inputs both work.
    let b64_indiff = base64::engine::GeneralPurpose::new(
        &base64::alphabet::URL_SAFE,
        base64::engine::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    let Ok(salt) = b64_indiff.decode(parts[2]) else {
        return false;
    };
    let Ok(expected) = b64_indiff.decode(parts[3]) else {
        return false;
    };
    let mut got = vec![0u8; expected.len()];
    pbkdf2_hmac::<Sha256>(password.as_bytes(), &salt, iterations, &mut got);
    got.as_slice().ct_eq(&expected).into()
}

pub fn hash_refresh_token(token: &str, secret: &str) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("hmac key");
    mac.update(token.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}

pub fn generate_refresh_token() -> String {
    let mut bytes = [0u8; 48];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn create_portal_access_token(
    secret: &str,
    algorithm: &str,
    audience: &str,
    sub: &str,
    tenant_id: &str,
    expires_in_s: i64,
) -> StoreResult<String> {
    let alg = match algorithm.trim().to_ascii_uppercase().as_str() {
        "HS384" => Algorithm::HS384,
        "HS512" => Algorithm::HS512,
        _ => Algorithm::HS256,
    };
    let now = chrono::Utc::now().timestamp();
    let claims = serde_json::json!({
        "sub": sub,
        "tenant_id": tenant_id,
        "aud": audience,
        "iat": now,
        "exp": now + expires_in_s,
        "jti": uuid::Uuid::new_v4().simple().to_string(),
    });
    jsonwebtoken::encode(
        &Header::new(alg),
        &claims,
        &EncodingKey::from_secret(secret.as_bytes()),
    )
    .map_err(|e| StoreError::Backend(format!("jwt encode failed: {e}")))
}

pub fn decode_portal_access_token(
    secret: &str,
    algorithm: &str,
    audience: &str,
    token: &str,
) -> StoreResult<serde_json::Value> {
    let alg = match algorithm.trim().to_ascii_uppercase().as_str() {
        "HS384" => Algorithm::HS384,
        "HS512" => Algorithm::HS512,
        _ => Algorithm::HS256,
    };
    let mut validation = Validation::new(alg);
    validation.set_audience(&[audience]);
    validation.validate_aud = true;
    validation.leeway = 0;
    validation.required_spec_claims.insert("exp".to_string());
    let data = decode::<serde_json::Value>(
        token,
        &DecodingKey::from_secret(secret.as_bytes()),
        &validation,
    )
    .map_err(|_| StoreError::Unauthorized("Invalid access token".into()))?;
    Ok(data.claims)
}

#[async_trait]
pub trait AuthStore: Send + Sync {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord>;
    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>>;
    async fn list_users(&self) -> StoreResult<Vec<UserRecord>>;
    async fn authenticate(&self, username: &str, password: &str)
        -> StoreResult<Option<UserRecord>>;
    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()>;
    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord>;
    async fn delete_user(&self, username: &str) -> StoreResult<()>;
    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64>;
    async fn issue_refresh(
        &self,
        username: &str,
        tenant_id: &str,
        family_id: &str,
    ) -> StoreResult<String>;
    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()>;
    /// Validate + revoke old refresh token atomically (or persist family revocation on reuse).
    /// The caller then issues the replacement refresh token with the returned `family_id`.
    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord>;
}

struct InMemoryAuthInner {
    users: HashMap<String, UserRecord>,
    refresh: HashMap<String, RefreshRecord>,
    family_revoked: HashMap<String, bool>,
}

#[derive(Clone)]
pub struct InMemoryAuthStore {
    inner: Arc<Mutex<InMemoryAuthInner>>,
    token_secret: String,
    refresh_ttl_s: i64,
}

impl Default for InMemoryAuthStore {
    fn default() -> Self {
        Self::new()
    }
}

impl InMemoryAuthStore {
    pub fn new() -> Self {
        Self::with_config(
            std::env::var("AUTH_REFRESH_TOKEN_HASH_SECRET").unwrap_or_else(|_| "dev-secret".into()),
            refresh_ttl_from_env(),
        )
    }

    pub fn with_config(token_secret: impl Into<String>, refresh_ttl_s: i64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(InMemoryAuthInner {
                users: HashMap::new(),
                refresh: HashMap::new(),
                family_revoked: HashMap::new(),
            })),
            token_secret: token_secret.into(),
            refresh_ttl_s: refresh_ttl_s.max(1),
        }
    }

    pub fn sqlite(db_path: impl AsRef<Path>) -> StoreResult<SqliteAuthStore> {
        SqliteAuthStore::open(db_path)
    }
}

#[async_trait]
impl AuthStore for InMemoryAuthStore {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        if username.trim().is_empty() || password.is_empty() {
            return Err(StoreError::InvalidInput(
                "username and password required".into(),
            ));
        }
        let mut guard = self.inner.lock();
        if guard.users.contains_key(username) {
            return Err(StoreError::Conflict("user already exists".into()));
        }
        let record = UserRecord {
            username: username.to_string(),
            password_hash: hash_password(password),
            tenant_id: tenant_id.to_string(),
            role: normalize_user_role(role, tenant_id),
            created_at: chrono::Utc::now().timestamp(),
        };
        guard.users.insert(username.to_string(), record.clone());
        Ok(record)
    }

    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        Ok(self.inner.lock().users.get(username).cloned())
    }

    async fn list_users(&self) -> StoreResult<Vec<UserRecord>> {
        let mut list: Vec<_> = self.inner.lock().users.values().cloned().collect();
        list.sort_by(|a, b| a.username.cmp(&b.username));
        Ok(list)
    }

    async fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> StoreResult<Option<UserRecord>> {
        let rec = self.get_user(username).await?;
        Ok(rec.filter(|r| verify_password(password, &r.password_hash)))
    }

    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()> {
        let hash = hash_password(new_password);
        let mut guard = self.inner.lock();
        let rec = guard
            .users
            .get_mut(username)
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        rec.password_hash = hash;
        Ok(())
    }

    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        let mut guard = self.inner.lock();
        let rec = guard
            .users
            .get_mut(username)
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        if let Some(t) = tenant_id {
            if t.trim().is_empty() {
                return Err(StoreError::InvalidInput("tenant_id required".into()));
            }
            rec.tenant_id = t.trim().to_string();
        }
        if role.is_some() {
            rec.role = normalize_user_role(role, &rec.tenant_id);
        }
        Ok(rec.clone())
    }

    async fn delete_user(&self, username: &str) -> StoreResult<()> {
        let mut guard = self.inner.lock();
        if guard.users.remove(username).is_none() {
            return Err(StoreError::NotFound("user not found".into()));
        }
        guard.refresh.retain(|_, r| r.username != username);
        Ok(())
    }

    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64> {
        let mut guard = self.inner.lock();
        let mut count = 0;
        for rec in guard.refresh.values_mut() {
            if rec.username == username {
                if !rec.revoked {
                    count += 1;
                }
                rec.revoked = true;
            }
        }
        let families: Vec<String> = guard
            .refresh
            .values()
            .filter(|r| r.username == username)
            .map(|r| r.family_id.clone())
            .collect();
        for f in families {
            guard.family_revoked.insert(f, true);
        }
        Ok(count)
    }

    async fn issue_refresh(
        &self,
        username: &str,
        tenant_id: &str,
        family_id: &str,
    ) -> StoreResult<String> {
        let token = generate_refresh_token();
        let token_hash = hash_refresh_token(&token, &self.token_secret);
        let now = chrono::Utc::now().timestamp();
        self.inner.lock().refresh.insert(
            token_hash.clone(),
            RefreshRecord {
                family_id: family_id.to_string(),
                token_hash,
                username: username.to_string(),
                tenant_id: tenant_id.to_string(),
                revoked: false,
                issued_at: now,
                expires_at: now + self.refresh_ttl_s,
            },
        );
        Ok(token)
    }

    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()> {
        let mut guard = self.inner.lock();
        guard.family_revoked.insert(family_id.to_string(), true);
        for rec in guard.refresh.values_mut() {
            if rec.family_id == family_id {
                rec.revoked = true;
            }
        }
        Ok(())
    }

    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord> {
        let token_hash = hash_refresh_token(refresh_token, &self.token_secret);
        let mut guard = self.inner.lock();
        let rec = guard
            .refresh
            .get(&token_hash)
            .cloned()
            .ok_or_else(|| StoreError::Unauthorized("invalid refresh token".into()))?;
        if guard
            .family_revoked
            .get(&rec.family_id)
            .copied()
            .unwrap_or(false)
        {
            return Err(StoreError::Unauthorized(
                "refresh token family revoked".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        if rec.expires_at <= now {
            if let Some(stored) = guard.refresh.get_mut(&token_hash) {
                stored.revoked = true;
            }
            return Err(StoreError::Unauthorized("refresh token expired".into()));
        }
        if rec.revoked {
            guard.family_revoked.insert(rec.family_id.clone(), true);
            for r in guard.refresh.values_mut() {
                if r.family_id == rec.family_id {
                    r.revoked = true;
                }
            }
            return Err(StoreError::Unauthorized(
                "refresh token reuse detected".into(),
            ));
        }
        if let Some(stored) = guard.refresh.get_mut(&token_hash) {
            stored.revoked = true;
        }
        Ok(RefreshRecord {
            revoked: true,
            ..rec
        })
    }
}

pub struct SqliteAuthStore {
    conn: Mutex<Connection>,
    token_secret: String,
    refresh_ttl_s: i64,
    redis_mirror: Option<Arc<RedisAuthStore>>,
}

impl SqliteAuthStore {
    pub fn open(db_path: impl AsRef<Path>) -> StoreResult<Self> {
        Self::open_with_redis(db_path, None)
    }

    pub fn open_with_redis(
        db_path: impl AsRef<Path>,
        redis_url_override: Option<&str>,
    ) -> StoreResult<Self> {
        let path = db_path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create auth db dir: {e}")))?;
        }
        let conn = Connection::open(path)?;
        let redis_mirror = resolve_auth_redis_mirror(redis_url_override);
        let store = Self {
            conn: Mutex::new(conn),
            token_secret: std::env::var("AUTH_REFRESH_TOKEN_HASH_SECRET")
                .unwrap_or_else(|_| "dev-secret".into()),
            refresh_ttl_s: refresh_ttl_from_env(),
            redis_mirror,
        };
        store.init_schema()?;
        store.seed_redis_mirror();
        Ok(store)
    }

    pub fn open_in_memory() -> StoreResult<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self {
            conn: Mutex::new(conn),
            token_secret: std::env::var("AUTH_REFRESH_TOKEN_HASH_SECRET")
                .unwrap_or_else(|_| "test-refresh-secret".into()),
            refresh_ttl_s: refresh_ttl_from_env(),
            redis_mirror: None,
        };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> StoreResult<()> {
        let conn = self.conn.lock();
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA busy_timeout=30000;
            CREATE TABLE IF NOT EXISTS portal_users (
              username TEXT PRIMARY KEY,
              password_hash TEXT NOT NULL,
              tenant_id TEXT NOT NULL,
              role TEXT NOT NULL DEFAULT 'user',
              created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS portal_refresh_tokens (
              token_hash TEXT PRIMARY KEY,
              family_id TEXT NOT NULL,
              username TEXT NOT NULL,
              tenant_id TEXT NOT NULL,
              revoked INTEGER NOT NULL,
              issued_at INTEGER NOT NULL,
              expires_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS portal_refresh_families (
              family_id TEXT PRIMARY KEY,
              revoked INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_portal_refresh_family ON portal_refresh_tokens(family_id);
            "#,
        )?;
        // Python auth_store.py legacy migration: add `role` column when missing and backfill admin tenants.
        let has_role: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(portal_users)")?;
            let names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            names.iter().any(|n| n == "role")
        };
        if !has_role {
            conn.execute(
                "ALTER TABLE portal_users ADD COLUMN role TEXT NOT NULL DEFAULT 'user'",
                [],
            )?;
        }
        conn.execute(
            "UPDATE portal_users SET role='admin' WHERE (tenant_id='admin' OR tenant_id LIKE 'admin_%' OR tenant_id LIKE 'admin:%') AND (role IS NULL OR role='' OR role='user')",
            [],
        )?;
        // Legacy auth.db without expires_at column (Python SQLiteAuthStore migration).
        let has_expires_at: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(portal_refresh_tokens)")?;
            let names: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            names.iter().any(|n| n == "expires_at")
        };
        if has_expires_at {
            conn.execute(
                "UPDATE portal_refresh_tokens SET expires_at=issued_at+?1 WHERE expires_at=0 AND issued_at>0",
                params![self.refresh_ttl_s],
            )?;
        } else {
            conn.execute(
                "ALTER TABLE portal_refresh_tokens ADD COLUMN expires_at INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
            conn.execute(
                "UPDATE portal_refresh_tokens SET expires_at=issued_at+?1 WHERE expires_at=0",
                params![self.refresh_ttl_s],
            )?;
        }
        Ok(())
    }

    fn row_to_user(row: &rusqlite::Row<'_>) -> rusqlite::Result<UserRecord> {
        let username: String = row.get(0)?;
        let password_hash: String = row.get(1)?;
        let tenant_id: String = row.get(2)?;
        let raw_role: Option<String> = row.get(3)?;
        let role = normalize_user_role(raw_role.as_deref(), &tenant_id);
        Ok(UserRecord {
            username,
            password_hash,
            tenant_id,
            role,
            created_at: row.get(4)?,
        })
    }

    fn seed_redis_mirror(&self) {
        let _ = &self.redis_mirror;
    }
}

fn refresh_ttl_from_env() -> i64 {
    std::env::var("AUTH_REFRESH_TOKEN_TTL_S")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(DEFAULT_REFRESH_TTL_S)
        .max(1)
}

#[async_trait]
impl AuthStore for SqliteAuthStore {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                let user = r.create_user(username, password, tenant_id, role).await?;
                let conn = self.conn.lock();
                let _ = conn.execute(
                    "INSERT OR IGNORE INTO portal_users(username, password_hash, tenant_id, role, created_at) VALUES (?,?,?,?,?)",
                    params![user.username, user.password_hash, user.tenant_id, user.role, user.created_at],
                );
                return Ok(user);
            }
        }
        let record = UserRecord {
            username: username.to_string(),
            password_hash: hash_password(password),
            tenant_id: tenant_id.to_string(),
            role: normalize_user_role(role, tenant_id),
            created_at: chrono::Utc::now().timestamp(),
        };
        let conn = self.conn.lock();
        conn.execute(
            "INSERT INTO portal_users(username, password_hash, tenant_id, role, created_at) VALUES (?,?,?,?,?)",
            params![
                record.username,
                record.password_hash,
                record.tenant_id,
                record.role,
                record.created_at
            ],
        )
        .map_err(|e| match e {
            rusqlite::Error::SqliteFailure(ref err, _)
                if err.code == rusqlite::ErrorCode::ConstraintViolation =>
            {
                StoreError::Conflict("user already exists".into())
            }
            other => StoreError::from(other),
        })?;
        Ok(record)
    }

    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                if let Some(u) = r.get_user(username).await? {
                    return Ok(Some(u));
                }
            }
        }
        let user = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT username, password_hash, tenant_id, role, created_at FROM portal_users WHERE username=?",
                params![username],
                Self::row_to_user,
            )
            .optional()?
        };
        if let Some(ref u) = user {
            self.mirror_user_upsert(u).await;
        }
        Ok(user)
    }

    async fn list_users(&self) -> StoreResult<Vec<UserRecord>> {
        let mut by_name: std::collections::BTreeMap<String, UserRecord> = {
            let conn = self.conn.lock();
            let mut stmt = conn.prepare(
                "SELECT username, password_hash, tenant_id, role, created_at FROM portal_users ORDER BY username",
            )?;
            let rows = stmt.query_map([], Self::row_to_user)?;
            rows.filter_map(Result::ok)
                .map(|u| (u.username.clone(), u))
                .collect()
        };
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                if let Ok(rusers) = r.list_users().await {
                    for u in rusers {
                        by_name.insert(u.username.clone(), u);
                    }
                }
            }
        }
        Ok(by_name.into_values().collect())
    }

    async fn authenticate(
        &self,
        username: &str,
        password: &str,
    ) -> StoreResult<Option<UserRecord>> {
        let rec = self.get_user(username).await?;
        Ok(rec.filter(|r| verify_password(password, &r.password_hash)))
    }

    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()> {
        let new_hash = hash_password(new_password);
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                r.update_password(username, new_password).await?;
                // Mirror password hash only into SQLite; caller decides when to revoke refresh tokens.
            }
        }
        {
            let conn = self.conn.lock();
            let n = conn.execute(
                "UPDATE portal_users SET password_hash=? WHERE username=?",
                params![new_hash, username],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound("user not found".into()));
            }
        }
        Ok(())
    }

    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                if let Some(user) = r.get_user(username).await? {
                    let next_tenant = tenant_id
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&user.tenant_id)
                        .to_string();
                    if next_tenant.is_empty() {
                        return Err(StoreError::InvalidInput("tenant_id required".into()));
                    }
                    let next_role = if role.is_some() {
                        normalize_user_role(role, &next_tenant)
                    } else {
                        user.role.clone()
                    };
                    r.update_user(username, Some(&next_tenant), Some(&next_role))
                        .await?;
                    {
                        let conn = self.conn.lock();
                        conn.execute(
                            "UPDATE portal_users SET tenant_id=?, role=? WHERE username=?",
                            params![next_tenant, next_role, username],
                        )?;
                    }
                    return r
                        .get_user(username)
                        .await?
                        .ok_or_else(|| StoreError::NotFound("user not found".into()));
                }
            }
        }
        let current = {
            let conn = self.conn.lock();
            conn.query_row(
                "SELECT username, password_hash, tenant_id, role, created_at FROM portal_users WHERE username=?",
                params![username],
                Self::row_to_user,
            )
            .optional()?
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?
        };
        let next_tenant = match tenant_id {
            Some(t) => t.trim().to_string(),
            None => current.tenant_id.clone(),
        };
        if next_tenant.is_empty() {
            return Err(StoreError::InvalidInput("tenant_id required".into()));
        }
        let next_role = if role.is_some() {
            normalize_user_role(role, &next_tenant)
        } else {
            current.role.clone()
        };
        let conn = self.conn.lock();
        conn.execute(
            "UPDATE portal_users SET tenant_id=?, role=? WHERE username=?",
            params![next_tenant, next_role, username],
        )?;
        Ok(UserRecord {
            tenant_id: next_tenant,
            role: next_role,
            ..current
        })
    }

    async fn delete_user(&self, username: &str) -> StoreResult<()> {
        {
            let mut conn = self.conn.lock();
            let tx = conn.transaction()?;
            tx.execute(
                "DELETE FROM portal_refresh_tokens WHERE username=?",
                params![username],
            )?;
            let n = tx.execute(
                "DELETE FROM portal_users WHERE username=?",
                params![username],
            )?;
            if n == 0 {
                return Err(StoreError::NotFound("user not found".into()));
            }
            tx.commit()?;
        }
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                let _ = r.delete_user(username).await;
            }
        }
        Ok(())
    }

    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64> {
        let mut count = 0u64;
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                count = count.max(r.revoke_refresh_tokens_for_user(username).await?);
            }
        }
        let conn = self.conn.lock();
        let local_n = self.revoke_user_refresh_sqlite(&conn, username)?;
        Ok(if count > 0 { count } else { local_n })
    }

    async fn issue_refresh(
        &self,
        username: &str,
        tenant_id: &str,
        family_id: &str,
    ) -> StoreResult<String> {
        let token = generate_refresh_token();
        let token_hash = hash_refresh_token(&token, &self.token_secret);
        let now = chrono::Utc::now().timestamp();
        {
            let conn = self.conn.lock();
            conn.execute(
                "INSERT OR REPLACE INTO portal_refresh_tokens(token_hash, family_id, username, tenant_id, revoked, issued_at, expires_at) VALUES (?,?,?,?,0,?,?)",
                params![token_hash, family_id, username, tenant_id, now, now + self.refresh_ttl_s],
            )?;
        }
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                let rec = RefreshRecord {
                    family_id: family_id.to_string(),
                    token_hash,
                    username: username.to_string(),
                    tenant_id: tenant_id.to_string(),
                    revoked: false,
                    issued_at: now,
                    expires_at: now + self.refresh_ttl_s,
                };
                let _ = r.store_refresh_record(&rec).await;
            }
        }
        Ok(token)
    }

    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()> {
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                let _ = r.revoke_refresh_family(family_id).await;
            }
        }
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO portal_refresh_families(family_id, revoked) VALUES (?,1)",
            params![family_id],
        )?;
        conn.execute(
            "UPDATE portal_refresh_tokens SET revoked=1 WHERE family_id=?",
            params![family_id],
        )?;
        Ok(())
    }

    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord> {
        let token_hash = hash_refresh_token(refresh_token, &self.token_secret);
        let mut conn = self.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let row: Option<(String, String, String, String, i64, i64, i64)> = tx
            .query_row(
                "SELECT family_id, token_hash, username, tenant_id, issued_at, expires_at, revoked FROM portal_refresh_tokens WHERE token_hash=?",
                params![token_hash],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((family_id, stored_hash, username, tenant_id, issued_at, expires_at, revoked_int)) =
            row
        else {
            return Err(StoreError::Unauthorized("invalid refresh token".into()));
        };
        let family_revoked: Option<i64> = tx
            .query_row(
                "SELECT revoked FROM portal_refresh_families WHERE family_id=?",
                params![family_id],
                |r| r.get(0),
            )
            .optional()?;
        if family_revoked.unwrap_or(0) == 1 {
            return Err(StoreError::Unauthorized(
                "refresh token family revoked".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        if expires_at <= now {
            tx.execute(
                "UPDATE portal_refresh_tokens SET revoked=1 WHERE token_hash=?",
                params![token_hash],
            )?;
            tx.commit()?;
            return Err(StoreError::Unauthorized("refresh token expired".into()));
        }
        if revoked_int == 1 {
            tx.execute(
                "INSERT OR REPLACE INTO portal_refresh_families(family_id, revoked) VALUES (?,1)",
                params![family_id],
            )?;
            tx.execute(
                "UPDATE portal_refresh_tokens SET revoked=1 WHERE family_id=?",
                params![family_id],
            )?;
            tx.commit()?;
            return Err(StoreError::Unauthorized(
                "refresh token reuse detected".into(),
            ));
        }
        let changed = tx.execute(
            "UPDATE portal_refresh_tokens SET revoked=1 WHERE token_hash=? AND revoked=0",
            params![token_hash],
        )?;
        if changed != 1 {
            return Err(StoreError::Unauthorized(
                "refresh token already rotated".into(),
            ));
        }
        tx.commit()?;
        Ok(RefreshRecord {
            family_id,
            token_hash: stored_hash,
            username,
            tenant_id,
            revoked: true,
            issued_at,
            expires_at,
        })
    }
}

impl SqliteAuthStore {
    async fn mirror_user_upsert(&self, user: &UserRecord) {
        if let Some(r) = &self.redis_mirror {
            if r.is_available().await {
                let _ = r.store_user_record(user).await;
            }
        }
    }

    fn revoke_user_refresh_sqlite(
        &self,
        conn: &Connection,
        username: &str,
    ) -> StoreResult<u64> {
        let mut stmt =
            conn.prepare("SELECT DISTINCT family_id FROM portal_refresh_tokens WHERE username=?")?;
        let families: Vec<String> = stmt
            .query_map(params![username], |row| row.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        drop(stmt);
        let n = conn.execute(
            "UPDATE portal_refresh_tokens SET revoked=1 WHERE username=? AND revoked=0",
            params![username],
        )?;
        for family_id in families {
            conn.execute(
                "INSERT OR REPLACE INTO portal_refresh_families(family_id, revoked) VALUES (?,1)",
                params![family_id],
            )?;
        }
        Ok(n as u64)
    }
}

fn resolve_auth_redis_mirror(override_url: Option<&str>) -> Option<Arc<RedisAuthStore>> {
    let url = override_url
        .map(str::to_string)
        .or_else(|| std::env::var("REDIS_URL").ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())?;
    RedisAuthStore::new(&url).ok().map(Arc::new)
}

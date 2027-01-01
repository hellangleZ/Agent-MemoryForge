//! Redis-backed `AuthStore` for shared multi-process portal authentication.

use async_trait::async_trait;
use redis::AsyncCommands;

use crate::auth::{
    generate_refresh_token, hash_password, hash_refresh_token, normalize_user_role,
    verify_password, AuthStore, RefreshRecord, UserRecord,
};
use crate::error::{StoreError, StoreResult};

pub struct RedisAuthStore {
    client: redis::Client,
    prefix: String,
    token_secret: String,
    refresh_ttl_s: i64,
}

impl RedisAuthStore {
    pub fn new(redis_url: &str) -> StoreResult<Self> {
        Self::with_prefix(
            redis_url,
            std::env::var("AUTH_REFRESH_TOKEN_HASH_SECRET").unwrap_or_else(|_| "dev-secret".into()),
            refresh_ttl_s(),
            "amf:portal:auth",
        )
    }

    pub fn with_prefix(
        redis_url: &str,
        token_secret: impl Into<String>,
        refresh_ttl_s: i64,
        prefix: impl Into<String>,
    ) -> StoreResult<Self> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| StoreError::Backend(format!("invalid REDIS_URL: {e}")))?;
        Ok(Self {
            client,
            prefix: prefix.into(),
            token_secret: token_secret.into(),
            refresh_ttl_s: refresh_ttl_s.max(1),
        })
    }

    pub fn from_env() -> StoreResult<Self> {
        if let Ok(url) = std::env::var("REDIS_URL") {
            if !url.trim().is_empty() {
                return Self::new(&url);
            }
        }
        let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "localhost".into());
        let port = std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".into());
        let db = std::env::var("REDIS_DB").unwrap_or_else(|_| "0".into());
        Self::new(&format!("redis://{host}:{port}/{db}"))
    }

    async fn conn(&self) -> StoreResult<redis::aio::ConnectionManager> {
        let cfg = redis::aio::ConnectionManagerConfig::new()
            .set_connection_timeout(std::time::Duration::from_millis(500))
            .set_response_timeout(std::time::Duration::from_millis(1500))
            .set_number_of_retries(1);
        redis::aio::ConnectionManager::new_with_config(self.client.clone(), cfg)
            .await
            .map_err(StoreError::from)
    }

    pub(crate) async fn is_available(&self) -> bool {
        match tokio::time::timeout(std::time::Duration::from_millis(600), self.conn()).await {
            Ok(Ok(mut c)) => {
                let pong: Result<String, _> = redis::cmd("PING").query_async(&mut c).await;
                pong.is_ok()
            }
            _ => false,
        }
    }

    pub(crate) async fn store_user_record(&self, rec: &UserRecord) -> StoreResult<()> {
        let mut conn = self.conn().await?;
        let key = self.user_key(&rec.username);
        let body = serde_json::to_string(rec)?;
        let _: () = redis::pipe()
            .hset(&key, "record", &body)
            .sadd(self.users_set_key(), &rec.username)
            .query_async(&mut conn)
            .await?;
        Ok(())
    }

    pub(crate) async fn store_refresh_record(&self, rec: &RefreshRecord) -> StoreResult<()> {
        let mut conn = self.conn().await?;
        let _: () = redis::pipe()
            .set_ex(
                self.token_key(&rec.token_hash),
                serde_json::to_string(rec)?,
                (self.refresh_ttl_s * 2).max(60) as u64,
            )
            .sadd(self.user_families_key(&rec.username), &rec.family_id)
            .sadd(self.family_tokens_key(&rec.family_id), &rec.token_hash)
            .query_async(&mut conn)
            .await?;
        Ok(())
    }

    fn user_key(&self, username: &str) -> String {
        format!("{}:user:{}", self.prefix, username)
    }

    fn marker_key(&self, username: &str) -> String {
        format!("{}:exists:{}", self.prefix, username)
    }

    fn users_set_key(&self) -> String {
        format!("{}:users", self.prefix)
    }

    fn token_key(&self, token_hash: &str) -> String {
        format!("{}:refresh:{}", self.prefix, token_hash)
    }

    fn family_key(&self, family_id: &str) -> String {
        format!("{}:family:{}", self.prefix, family_id)
    }

    fn user_families_key(&self, username: &str) -> String {
        format!("{}:ufamilies:{}", self.prefix, username)
    }

    fn family_tokens_key(&self, family_id: &str) -> String {
        format!("{}:ftokens:{}", self.prefix, family_id)
    }

    async fn is_family_revoked(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        family_id: &str,
    ) -> bool {
        let v: Option<String> = conn.get(self.family_key(family_id)).await.unwrap_or(None);
        v.as_deref() == Some("1")
    }

    async fn revoke_family_conn(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        family_id: &str,
    ) -> StoreResult<()> {
        let _: () = conn
            .set_ex(
                self.family_key(family_id),
                "1",
                (self.refresh_ttl_s * 2).max(60) as u64,
            )
            .await?;
        let tokens: Vec<String> = conn.smembers(self.family_tokens_key(family_id)).await?;
        for th in tokens {
            let key = self.token_key(&th);
            let raw: Option<String> = conn.get(&key).await?;
            if let Some(s) = raw {
                if let Ok(mut rec) = serde_json::from_str::<RefreshRecord>(&s) {
                    rec.revoked = true;
                    let body = serde_json::to_string(&rec)?;
                    let _: Result<(), _> = redis::cmd("SET")
                        .arg(&key)
                        .arg(body)
                        .arg("KEEPTTL")
                        .query_async(conn)
                        .await;
                }
            }
        }
        Ok(())
    }
}

fn refresh_ttl_s() -> i64 {
    std::env::var("AUTH_REFRESH_TOKEN_TTL_S")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(2_592_000)
        .max(1)
}

#[async_trait]
impl AuthStore for RedisAuthStore {
    async fn create_user(
        &self,
        username: &str,
        password: &str,
        tenant_id: &str,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        let record = UserRecord {
            username: username.to_string(),
            password_hash: hash_password(password),
            tenant_id: tenant_id.to_string(),
            role: normalize_user_role(role, tenant_id),
            created_at: chrono::Utc::now().timestamp(),
        };
        let mut conn = self.conn().await?;
        let created: Option<String> = redis::cmd("SET")
            .arg(self.marker_key(username))
            .arg("1")
            .arg("NX")
            .query_async(&mut conn)
            .await?;
        if created.is_none() {
            return Err(StoreError::Conflict("user already exists".into()));
        }
        self.store_user_record(&record).await?;
        Ok(record)
    }

    async fn get_user(&self, username: &str) -> StoreResult<Option<UserRecord>> {
        let mut conn = self.conn().await?;
        let raw: Option<String> = conn.hget(self.user_key(username), "record").await?;
        Ok(raw.and_then(|s| serde_json::from_str::<UserRecord>(&s).ok()))
    }

    async fn list_users(&self) -> StoreResult<Vec<UserRecord>> {
        let mut conn = self.conn().await?;
        let names: Vec<String> = conn.smembers(self.users_set_key()).await?;
        let mut out = Vec::with_capacity(names.len());
        for n in names {
            if let Some(u) = self.get_user(&n).await? {
                out.push(u);
            }
        }
        out.sort_by(|a, b| a.username.cmp(&b.username));
        Ok(out)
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
        let mut rec = self
            .get_user(username)
            .await?
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        rec.password_hash = hash_password(new_password);
        self.store_user_record(&rec).await?;
        Ok(())
    }

    async fn update_user(
        &self,
        username: &str,
        tenant_id: Option<&str>,
        role: Option<&str>,
    ) -> StoreResult<UserRecord> {
        let mut rec = self
            .get_user(username)
            .await?
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        let next_tenant = match tenant_id {
            Some(t) => t.trim().to_string(),
            None => rec.tenant_id.clone(),
        };
        if next_tenant.is_empty() {
            return Err(StoreError::InvalidInput("tenant_id required".into()));
        }
        rec.tenant_id = next_tenant.clone();
        if role.is_some() {
            rec.role = normalize_user_role(role, &next_tenant);
        }
        self.store_user_record(&rec).await?;
        Ok(rec)
    }

    async fn delete_user(&self, username: &str) -> StoreResult<()> {
        if self.get_user(username).await?.is_none() {
            return Err(StoreError::NotFound("user not found".into()));
        }
        self.revoke_refresh_tokens_for_user(username).await?;
        let mut conn = self.conn().await?;
        let _: () = redis::pipe()
            .del(self.user_key(username))
            .del(self.marker_key(username))
            .srem(self.users_set_key(), username)
            .query_async(&mut conn)
            .await?;
        Ok(())
    }

    async fn revoke_refresh_tokens_for_user(&self, username: &str) -> StoreResult<u64> {
        let mut conn = self.conn().await?;
        let families: Vec<String> = conn.smembers(self.user_families_key(username)).await?;
        let mut count = 0u64;
        for fam in families {
            let tokens: Vec<String> = conn.smembers(self.family_tokens_key(&fam)).await?;
            for th in tokens {
                let key = self.token_key(&th);
                let raw: Option<String> = conn.get(&key).await?;
                if let Some(s) = raw {
                    if let Ok(mut rec) = serde_json::from_str::<RefreshRecord>(&s) {
                        if !rec.revoked {
                            count += 1;
                            rec.revoked = true;
                            let _: Result<(), _> = redis::cmd("SET")
                                .arg(&key)
                                .arg(serde_json::to_string(&rec)?)
                                .arg("KEEPTTL")
                                .query_async(&mut conn)
                                .await;
                        }
                    }
                }
            }
            self.revoke_family_conn(&mut conn, &fam).await?;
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
        let rec = RefreshRecord {
            family_id: family_id.to_string(),
            token_hash: token_hash.clone(),
            username: username.to_string(),
            tenant_id: tenant_id.to_string(),
            revoked: false,
            issued_at: now,
            expires_at: now + self.refresh_ttl_s,
        };
        let mut conn = self.conn().await?;
        let _: () = redis::pipe()
            .set_ex(
                self.token_key(&token_hash),
                serde_json::to_string(&rec)?,
                (self.refresh_ttl_s * 2).max(60) as u64,
            )
            .sadd(self.user_families_key(username), family_id)
            .sadd(self.family_tokens_key(family_id), &token_hash)
            .query_async(&mut conn)
            .await?;
        Ok(token)
    }

    async fn revoke_refresh_family(&self, family_id: &str) -> StoreResult<()> {
        let mut conn = self.conn().await?;
        self.revoke_family_conn(&mut conn, family_id).await
    }

    async fn validate_and_rotate_refresh(&self, refresh_token: &str) -> StoreResult<RefreshRecord> {
        let token_hash = hash_refresh_token(refresh_token, &self.token_secret);
        let mut conn = self.conn().await?;
        let raw: Option<String> = conn.get(self.token_key(&token_hash)).await?;
        let raw = raw.ok_or_else(|| StoreError::Unauthorized("invalid refresh token".into()))?;
        let mut rec: RefreshRecord = serde_json::from_str(&raw)
            .map_err(|_| StoreError::Unauthorized("invalid refresh token".into()))?;
        if self.is_family_revoked(&mut conn, &rec.family_id).await {
            return Err(StoreError::Unauthorized(
                "refresh token family revoked".into(),
            ));
        }
        let now = chrono::Utc::now().timestamp();
        if rec.expires_at <= now {
            rec.revoked = true;
            let _: () = redis::cmd("SET")
                .arg(self.token_key(&token_hash))
                .arg(serde_json::to_string(&rec)?)
                .arg("KEEPTTL")
                .query_async(&mut conn)
                .await?;
            return Err(StoreError::Unauthorized("refresh token expired".into()));
        }
        if rec.revoked {
            self.revoke_family_conn(&mut conn, &rec.family_id).await?;
            return Err(StoreError::Unauthorized(
                "refresh token reuse detected".into(),
            ));
        }
        rec.revoked = true;
        let body = serde_json::to_string(&rec)?;
        let script = r#"
local cur = redis.call('GET', KEYS[1])
if not cur then return 0 end
if string.find(cur, '"revoked":true', 1, true) then
  redis.call('SET', KEYS[2], '1', 'EX', ARGV[2])
  return -1
end
redis.call('SET', KEYS[1], ARGV[1], 'KEEPTTL')
return 1
"#;
        let code: i64 = redis::Script::new(script)
            .key(self.token_key(&token_hash))
            .key(self.family_key(&rec.family_id))
            .arg(&body)
            .arg((self.refresh_ttl_s * 2).max(60))
            .invoke_async(&mut conn)
            .await
            .map_err(|e| StoreError::Backend(format!("redis rotation failed: {e}")))?;
        if code == -1 {
            self.revoke_family_conn(&mut conn, &rec.family_id).await?;
            return Err(StoreError::Unauthorized(
                "refresh token reuse detected".into(),
            ));
        }
        if code != 1 {
            return Err(StoreError::Unauthorized("invalid refresh token".into()));
        }
        Ok(rec)
    }
}

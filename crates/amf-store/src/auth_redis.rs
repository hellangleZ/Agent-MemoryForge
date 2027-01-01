//! Redis-backed `AuthStore` for shared multi-process portal authentication.

use async_trait::async_trait;
use redis::AsyncCommands;
use tokio::sync::OnceCell;

use crate::auth::{
    generate_refresh_token, hash_password_blocking, hash_refresh_token, normalize_user_role,
    refresh_token_secret_from_env, validate_refresh_token_secret, verify_password_blocking,
    AuthStore, RefreshRecord, UserRecord,
};
use crate::error::{StoreError, StoreResult};

pub struct RedisAuthStore {
    client: redis::Client,
    manager: OnceCell<redis::aio::ConnectionManager>,
    prefix: String,
    token_secret: String,
    refresh_ttl_s: i64,
}

impl RedisAuthStore {
    pub fn new(redis_url: &str) -> StoreResult<Self> {
        Self::with_prefix(
            redis_url,
            refresh_token_secret_from_env("dev-secret"),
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
        let token_secret = token_secret.into();
        validate_refresh_token_secret(&token_secret)?;
        let client = redis::Client::open(redis_url)
            .map_err(|e| StoreError::Backend(format!("invalid REDIS_URL: {e}")))?;
        Ok(Self {
            client,
            manager: OnceCell::new(),
            prefix: prefix.into(),
            token_secret,
            refresh_ttl_s: refresh_ttl_s.max(1),
        })
    }

    pub fn from_env() -> StoreResult<Self> {
        Self::new(&crate::conv::redis_url_from_env())
    }

    /// Return a cheap clone of the single cached multiplexed `ConnectionManager`.
    /// Cloning shares one underlying TCP connection and reconnect task across all calls.
    async fn conn(&self) -> StoreResult<redis::aio::ConnectionManager> {
        let client = self.client.clone();
        let manager = self
            .manager
            .get_or_try_init(|| async move {
                let cfg = redis::aio::ConnectionManagerConfig::new()
                    .set_connection_timeout(std::time::Duration::from_millis(500))
                    .set_response_timeout(std::time::Duration::from_millis(1500))
                    .set_number_of_retries(1);
                redis::aio::ConnectionManager::new_with_config(client, cfg).await
            })
            .await
            .map_err(StoreError::from)?;
        Ok(manager.clone())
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

    fn family_key_prefix(&self) -> String {
        format!("{}:family:", self.prefix)
    }

    fn user_families_key(&self, username: &str) -> String {
        format!("{}:ufamilies:{}", self.prefix, username)
    }

    fn family_tokens_key(&self, family_id: &str) -> String {
        format!("{}:ftokens:{}", self.prefix, family_id)
    }

    async fn store_user_record(&self, rec: &UserRecord) -> StoreResult<()> {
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

    async fn revoke_family_tokens_only(
        &self,
        conn: &mut redis::aio::ConnectionManager,
        family_id: &str,
    ) -> StoreResult<()> {
        let tokens: Vec<String> = conn.smembers(self.family_tokens_key(family_id)).await?;
        if tokens.is_empty() {
            return Ok(());
        }
        let mut raws = Vec::with_capacity(tokens.len());
        for chunk in tokens.chunks(200) {
            let mut pipe = redis::pipe();
            for th in chunk {
                pipe.cmd("GET").arg(self.token_key(th));
            }
            let chunk_raws: Vec<Option<String>> = pipe.query_async(conn).await?;
            raws.extend(chunk_raws);
        }
        let mut set_pipe = redis::pipe();
        let mut any = false;
        for (th, raw) in tokens.iter().zip(raws) {
            if let Some(s) = raw {
                if let Ok(mut rec) = serde_json::from_str::<RefreshRecord>(&s) {
                    if !rec.revoked {
                        rec.revoked = true;
                        set_pipe
                            .cmd("SET")
                            .arg(self.token_key(th))
                            .arg(serde_json::to_string(&rec)?)
                            .arg("KEEPTTL");
                        any = true;
                    }
                }
            }
        }
        if any {
            let _: () = set_pipe.query_async(conn).await?;
        }
        Ok(())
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
        self.revoke_family_tokens_only(conn, family_id).await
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
            password_hash: hash_password_blocking(password).await?,
            tenant_id: tenant_id.to_string(),
            role: normalize_user_role(role, tenant_id),
            created_at: chrono::Utc::now().timestamp(),
        };
        let body = serde_json::to_string(&record)?;
        let mut conn = self.conn().await?;
        // Atomically reserve the marker, store the record hash, and index the username
        // so a failure cannot leave a marker without a user record (or vice versa).
        let script = r#"
if redis.call('SET', KEYS[1], '1', 'NX') == false then
  return 0
end
redis.call('HSET', KEYS[2], 'record', ARGV[1])
redis.call('SADD', KEYS[3], ARGV[2])
return 1
"#;
        let created: i64 = redis::Script::new(script)
            .key(self.marker_key(username))
            .key(self.user_key(username))
            .key(self.users_set_key())
            .arg(&body)
            .arg(username)
            .invoke_async(&mut conn)
            .await?;
        if created != 1 {
            return Err(StoreError::Conflict("user already exists".into()));
        }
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
        for chunk in names.chunks(200) {
            let mut pipe = redis::pipe();
            for name in chunk {
                pipe.cmd("HMGET").arg(self.user_key(name)).arg("record");
            }
            let rows: Vec<Vec<Option<String>>> = pipe.query_async(&mut conn).await?;
            for row in rows {
                if let Some(Some(s)) = row.into_iter().next() {
                    if let Ok(u) = serde_json::from_str::<UserRecord>(&s) {
                        out.push(u);
                    }
                }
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
        match rec {
            Some(r) => {
                if verify_password_blocking(password, &r.password_hash).await? {
                    Ok(Some(r))
                } else {
                    Ok(None)
                }
            }
            None => Ok(None),
        }
    }

    async fn update_password(&self, username: &str, new_password: &str) -> StoreResult<()> {
        let mut rec = self
            .get_user(username)
            .await?
            .ok_or_else(|| StoreError::NotFound("user not found".into()))?;
        rec.password_hash = hash_password_blocking(new_password).await?;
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
            for chunk in tokens.chunks(200) {
                let mut get_pipe = redis::pipe();
                for th in chunk {
                    get_pipe.cmd("GET").arg(self.token_key(th));
                }
                let raws: Vec<Option<String>> = get_pipe.query_async(&mut conn).await?;
                let mut set_pipe = redis::pipe();
                let mut writes = 0usize;
                for (th, raw) in chunk.iter().zip(raws) {
                    if let Some(s) = raw {
                        if let Ok(mut rec) = serde_json::from_str::<RefreshRecord>(&s) {
                            if !rec.revoked {
                                count += 1;
                                rec.revoked = true;
                                set_pipe
                                    .cmd("SET")
                                    .arg(self.token_key(th))
                                    .arg(serde_json::to_string(&rec)?)
                                    .arg("KEEPTTL");
                                writes += 1;
                            }
                        }
                    }
                }
                if writes > 0 {
                    let _: () = set_pipe.query_async(&mut conn).await?;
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
        let now = chrono::Utc::now().timestamp();
        // Single atomic Lua script: reads and marks the token revoked only if it is
        // active and unexpired and its family is not revoked. On reuse it also marks
        // the family revoked and revokes every token in that family before returning,
        // so concurrent replays cannot slip in between flag-setting and family cleanup.
        let script = r#"
local cur = redis.call('GET', KEYS[1])
if not cur then return {0, '', ''} end
local ok, decoded = pcall(cjson.decode, cur)
if not ok or type(decoded) ~= 'table' then return {0, '', ''} end
local fam = tostring(decoded['family_id'] or '')
local fam_key = ARGV[3] .. fam
if redis.call('GET', fam_key) == '1' then return {-2, fam, ''} end
local exp = tonumber(decoded['expires_at']) or 0
if exp <= tonumber(ARGV[1]) then
  decoded['revoked'] = true
  redis.call('SET', KEYS[1], cjson.encode(decoded), 'KEEPTTL')
  return {-3, fam, ''}
end
if decoded['revoked'] == true then
  redis.call('SET', fam_key, '1', 'EX', ARGV[2])
  local members = redis.call('SMEMBERS', ARGV[4] .. fam)
  for _, th in ipairs(members) do
    local tkey = ARGV[5] .. th
    local traw = redis.call('GET', tkey)
    if traw then
      local tok, trec = pcall(cjson.decode, traw)
      if tok and type(trec) == 'table' and trec['revoked'] ~= true then
        trec['revoked'] = true
        redis.call('SET', tkey, cjson.encode(trec), 'KEEPTTL')
      end
    end
  end
  return {-1, fam, ''}
end
decoded['revoked'] = true
local encoded = cjson.encode(decoded)
redis.call('SET', KEYS[1], encoded, 'KEEPTTL')
return {1, fam, encoded}
"#;
        let ftokens_prefix = format!("{}:ftokens:", self.prefix);
        let token_prefix = format!("{}:refresh:", self.prefix);
        let res: (i64, String, String) = redis::Script::new(script)
            .key(self.token_key(&token_hash))
            .arg(now)
            .arg((self.refresh_ttl_s * 2).max(60))
            .arg(self.family_key_prefix())
            .arg(&ftokens_prefix)
            .arg(&token_prefix)
            .invoke_async(&mut conn)
            .await
            .map_err(|e| StoreError::Backend(format!("redis rotation failed: {e}")))?;
        let (code, _, updated_json) = res;
        match code {
            1 => Ok(serde_json::from_str(&updated_json)?),
            -1 => Err(StoreError::Unauthorized(
                "refresh token reuse detected".into(),
            )),
            -2 => Err(StoreError::Unauthorized(
                "refresh token family revoked".into(),
            )),
            -3 => Err(StoreError::Unauthorized("refresh token expired".into())),
            _ => Err(StoreError::Unauthorized("invalid refresh token".into())),
        }
    }
}

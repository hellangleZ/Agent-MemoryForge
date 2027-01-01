use async_trait::async_trait;
use parking_lot::Mutex;
use redis::AsyncCommands;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::HashMap, path::Path, sync::Arc};

use crate::error::{StoreError, StoreResult};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredConversation {
    pub conversation_id: String,
    pub user_id: String,
    pub messages: Vec<Value>,
    pub metadata: serde_json::Map<String, Value>,
}

pub fn conversation_key(conversation_id: &str) -> String {
    format!("conv:{conversation_id}")
}

pub fn conversation_messages_key(conversation_id: &str) -> String {
    format!("conv:{conversation_id}:messages")
}

pub fn conversation_meta_key(conversation_id: &str) -> String {
    format!("conv:{conversation_id}:meta")
}

pub(crate) fn redis_url_from_env() -> String {
    build_redis_url(
        std::env::var("REDIS_URL").ok().as_deref(),
        std::env::var("REDIS_PASSWORD").ok().as_deref(),
        &std::env::var("REDIS_HOST").unwrap_or_else(|_| "localhost".into()),
        &std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".into()),
        &std::env::var("REDIS_DB").unwrap_or_else(|_| "0".into()),
    )
}

fn build_redis_url(
    redis_url: Option<&str>,
    redis_password: Option<&str>,
    redis_host: &str,
    redis_port: &str,
    redis_db: &str,
) -> String {
    let password = redis_password.map(str::trim).filter(|s| !s.is_empty());
    if let Some(raw) = redis_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(pw) = password {
            if let Ok(mut u) = url::Url::parse(raw) {
                if u.password().map(str::is_empty).unwrap_or(true) {
                    if u.username().is_empty() {
                        let _ = u.set_username("");
                    }
                    let _ = u.set_password(Some(pw));
                    return u.to_string();
                }
            }
        }
        return raw.to_string();
    }
    let host = redis_host.trim();
    let bracketed_host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let mut base = format!(
        "redis://{}:{}/{}",
        bracketed_host,
        redis_port.trim(),
        redis_db.trim()
    );
    if let Some(pw) = password {
        if let Ok(mut u) = url::Url::parse(&base) {
            let _ = u.set_password(Some(pw));
            return u.to_string();
        }
        base = format!(
            "redis://:{pw}@{bracketed_host}:{port}/{db}",
            port = redis_port.trim(),
            db = redis_db.trim()
        );
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redis_url_env_prefers_url_and_applies_password_and_ipv6() {
        let u = build_redis_url(
            Some("redis://cache.internal:6380/2"),
            None,
            "ignored",
            "1",
            "0",
        );
        assert_eq!(u, "redis://cache.internal:6380/2");

        let u = build_redis_url(
            Some("redis://cache.internal:6380/2"),
            Some("s3cret"),
            "ignored",
            "1",
            "0",
        );
        assert!(u.contains("@cache.internal:6380/2"), "{u}");
        assert!(u.contains("s3cret"), "{u}");
        assert!(redis::Client::open(u).is_ok());

        let u = build_redis_url(Some(""), Some("pw"), "::1", "6379", "0");
        assert_eq!(u, "redis://:pw@[::1]:6379/0");
        assert!(redis::Client::open(u).is_ok());

        let u = build_redis_url(None, None, "::1", "6379", "1");
        assert_eq!(u, "redis://[::1]:6379/1");
        assert!(redis::Client::open(u).is_ok());
    }

    /// Requires `AMF_TEST_REDIS_URL` pointing at a real Redis server (e.g. `redis:7-alpine`).
    /// Exercises the atomic Lua `put` path, overlap de-duplication, overwrite reset, TTLs, and
    /// concurrent writers on one `conversation_id`.
    #[tokio::test]
    async fn redis_conversation_put_is_atomic_and_dedupes_overlap() {
        let Ok(url) = std::env::var("AMF_TEST_REDIS_URL") else {
            // Pure overlap algorithm checks run hermetically even without a live Redis server.
            overlap_algorithm_handles_full_resend_and_windowed_tail();
            return;
        };
        let store = RedisConversationStore::new(&url, 3600).unwrap();
        let cid = format!("conv-atomic-{}", uuid::Uuid::new_v4().simple());
        let meta: serde_json::Map<String, Value> =
            serde_json::from_value(json!({"k": "v"})).unwrap();
        let m1 = vec![
            json!({"role": "user", "content": "u1"}),
            json!({"role": "assistant", "content": "a1"}),
        ];
        store.put(&cid, "u1", &m1, &meta).await.unwrap();

        let m2 = vec![
            json!({"role": "assistant", "content": "a1"}),
            json!({"role": "user", "content": "u2"}),
        ];
        store.put(&cid, "u1", &m2, &meta).await.unwrap();
        let got = store.get(&cid).await.unwrap().unwrap();
        assert_eq!(got.messages.len(), 3, "{got:?}");
        assert_eq!(got.user_id, "u1");
        assert_eq!(got.metadata["k"], "v");

        let m3 = vec![json!({"role": "user", "content": "fresh"})];
        store.put(&cid, "u1", &m3, &meta).await.unwrap();
        let got2 = store.get(&cid).await.unwrap().unwrap();
        assert_eq!(got2.messages, m3);

        let ttl: i64 = redis::cmd("TTL")
            .arg(conversation_messages_key(&cid))
            .query_async(&mut store.conn().await.unwrap())
            .await
            .unwrap();
        assert!(ttl > 0);

        let cid2 = format!("conv-conc-{}", uuid::Uuid::new_v4().simple());
        let mut handles = Vec::new();
        for i in 0..20 {
            let store_c = RedisConversationStore::new(&url, 3600).unwrap();
            let cid_c = cid2.clone();
            let meta_c = meta.clone();
            handles.push(tokio::spawn(async move {
                let msgs = vec![
                    json!({"role": "user", "content": format!("turn-{i}-q")}),
                    json!({"role": "assistant", "content": format!("turn-{i}-a")}),
                ];
                store_c.put(&cid_c, "u1", &msgs, &meta_c).await.unwrap();
            }));
        }
        for h in handles {
            h.await.unwrap();
        }
        let rec = store.get(&cid2).await.unwrap().unwrap();
        assert!(!rec.messages.is_empty());
        for m in &rec.messages {
            assert!(
                m.get("role").is_some() && m.get("content").is_some(),
                "{m:?}"
            );
        }
        assert_eq!(
            rec.messages.len() % 2,
            0,
            "no half-batch interleaving: {rec:?}"
        );

        // P1-9 regression on live Lua path: history > 200 messages.
        let cid_big = format!("conv-big-{}", uuid::Uuid::new_v4().simple());
        let big_hist: Vec<Value> = (0..250).map(|i| json!({"role": "user", "id": i})).collect();
        store.put(&cid_big, "u1", &big_hist, &meta).await.unwrap();
        let mut full_252 = big_hist.clone();
        full_252.push(json!({"role": "user", "id": 250}));
        full_252.push(json!({"role": "assistant", "id": 251}));
        store.put(&cid_big, "u1", &full_252, &meta).await.unwrap();
        let after_resend = store.get(&cid_big).await.unwrap().unwrap();
        assert_eq!(
            after_resend.messages.len(),
            252,
            "full resend 252 must not DEL/wipe or duplicate: {}",
            after_resend.messages.len()
        );
        assert_eq!(after_resend.messages[0]["id"], json!(0));
        assert_eq!(after_resend.messages[251]["id"], json!(251));

        // Stale full-history resend (200 messages) after concurrent writer appended 3 -> must NOT wipe ids 200..202!
        store.put(&cid_big, "u1", &big_hist, &meta).await.unwrap();
        let after_stale = store.get(&cid_big).await.unwrap().unwrap();
        assert!(
            after_stale.messages.len() >= 252,
            "stale full resend wiped newer messages: {}",
            after_stale.messages.len()
        );

        // Windowed tail: last 100 messages of current 252 + 2 new -> appends only 2.
        let mut win = after_stale.messages[after_stale.messages.len() - 100..].to_vec();
        win.push(json!({"role": "user", "id": 252}));
        win.push(json!({"role": "assistant", "id": 253}));
        let prev_len = after_stale.messages.len();
        store.put(&cid_big, "u1", &win, &meta).await.unwrap();
        let after_win = store.get(&cid_big).await.unwrap().unwrap();
        assert_eq!(after_win.messages.len(), prev_len + 2);
    }

    #[test]
    fn overlap_algorithm_handles_full_resend_and_windowed_tail() {
        let hist: Vec<Value> = (0..250).map(|i| json!({"id": i})).collect();
        // Pure 250 full resend -> overlap 250 (append 0).
        assert_eq!(compute_overlap(&hist, &hist, &hist), 250);
        // Full 250 + 2 new -> overlap 250 (append 2).
        let mut full_252 = hist.clone();
        full_252.push(json!({"id": 250}));
        full_252.push(json!({"id": 251}));
        assert_eq!(compute_overlap(&hist, &hist[50..], &full_252), 250);
        // Stale full 200 vs stored 252 (head 200 matches incoming 200) -> overlap 200 (append 0, NO DEL).
        assert_eq!(
            compute_overlap(&hist[..200], &hist[50..], &hist[..200]),
            200
        );
        // Windowed last 100 + 2 new -> overlap 100 via tail-prefix rule.
        let mut win = hist[150..].to_vec();
        win.push(json!({"id": 250}));
        win.push(json!({"id": 251}));
        assert_eq!(compute_overlap(&hist, &hist[50..], &win), 100);
        // Unrelated replacement -> overlap 0 (replace).
        let repl = vec![json!({"id": 900}), json!({"id": 901})];
        assert_eq!(compute_overlap(&hist[..200], &hist[50..], &repl), 0);
        // Empty incoming -> overlap 0, never DEL because messages is empty.
        assert_eq!(compute_overlap(&hist[..200], &hist[50..], &[]), 0);
    }
}

#[async_trait]
pub trait ConversationStore: Send + Sync {
    async fn get(&self, conversation_id: &str) -> StoreResult<Option<StoredConversation>>;

    async fn get_for_user(
        &self,
        conversation_id: &str,
        user_id: &str,
    ) -> StoreResult<Option<StoredConversation>> {
        let rec = self.get(conversation_id).await?;
        Ok(rec.filter(|r| check_owner(r, user_id)))
    }

    async fn get_recent_for_user(
        &self,
        conversation_id: &str,
        user_id: &str,
        max_messages: usize,
    ) -> StoreResult<Option<StoredConversation>> {
        let rec = self.get_recent(conversation_id, max_messages).await?;
        Ok(rec.filter(|r| check_owner(r, user_id)))
    }

    async fn get_recent(
        &self,
        conversation_id: &str,
        max_messages: usize,
    ) -> StoreResult<Option<StoredConversation>> {
        let mut rec = self.get(conversation_id).await?;
        if let Some(ref mut r) = rec {
            if max_messages > 0 && r.messages.len() > max_messages {
                r.messages = r.messages[r.messages.len() - max_messages..].to_vec();
            }
        }
        Ok(rec)
    }

    async fn put(
        &self,
        conversation_id: &str,
        user_id: &str,
        messages: &[Value],
        metadata: &serde_json::Map<String, Value>,
    ) -> StoreResult<()>;
}

fn check_owner(rec: &StoredConversation, user_id: &str) -> bool {
    !rec.user_id.trim().is_empty() && !user_id.trim().is_empty() && rec.user_id == user_id
}

pub struct RedisConversationStore {
    client: redis::Client,
    ttl_seconds: u64,
    lua_capable: tokio::sync::OnceCell<bool>,
}

/// Atomic conversation append (`L3`):
/// Probes tail overlap, conditionally resets the list, RPUSHes only new suffix items, and updates
/// metadata + TTL in a single Lua execution so concurrent turns on the same `conversation_id`
/// cannot interleave destructive `DEL`/`RPUSH` steps.
const CONV_APPEND_LUA: &str = r#"
local msg_key = KEYS[1]
local meta_key = KEYS[2]
local ttl = tonumber(ARGV[1])
local user_id = ARGV[2]
local meta_json = ARGV[3]
local n = tonumber(ARGV[4])
local existing_len = tonumber(redis.call('LLEN', msg_key))
local overlap = 0
if existing_len > 0 and n > 0 then
  local function is_array(t)
    local count = 0
    for k, _ in pairs(t) do
      if type(k) ~= 'number' then return false end
      count = count + 1
    end
    return count == #t
  end
  local function canon(v)
    if type(v) ~= 'table' then return cjson.encode(v) end
    if is_array(v) then
      local parts = {}
      for i = 1, #v do parts[#parts + 1] = canon(v[i]) end
      return '[' .. table.concat(parts, ',') .. ']'
    end
    local keys = {}
    for k, _ in pairs(v) do keys[#keys + 1] = tostring(k) end
    table.sort(keys)
    local parts = {}
    for i, k in ipairs(keys) do
      parts[#parts + 1] = cjson.encode(k) .. ':' .. canon(v[k])
    end
    return '{' .. table.concat(parts, ',') .. '}'
  end
  local in_canon = {}
  for i = 1, n do
    local ok, decoded = pcall(cjson.decode, ARGV[4 + i])
    in_canon[i] = ok and canon(decoded) or ARGV[4 + i]
  end
  -- 1) Full-history resend: incoming starts with the stored history (handles >200 and stale
  -- snapshots from concurrent turns without destructive DEL or duplicate appends).
  local m = math.min(existing_len, n)
  local raw_head = redis.call('LRANGE', msg_key, 0, m - 1)
  if #raw_head == m then
    local matched = true
    for j = 1, m do
      local ok, decoded = pcall(cjson.decode, raw_head[j])
      local stored_c = ok and canon(decoded) or raw_head[j]
      if stored_c ~= in_canon[j] then
        matched = false
        break
      end
    end
    if matched then
      overlap = m
    end
  end
  -- 2) Windowed persisted tail + new messages: Python's tail-suffix vs incoming-prefix rule.
  if overlap == 0 then
    local probe = math.min(existing_len, n, 500)
    local raw_tail = redis.call('LRANGE', msg_key, -probe, -1)
    local tail_len = #raw_tail
    if tail_len == probe then
      local max_size = math.min(tail_len, n)
      for size = max_size, 1, -1 do
        local matched = true
        for j = 1, size do
          local ok, decoded = pcall(cjson.decode, raw_tail[tail_len - size + j])
          local stored_c = ok and canon(decoded) or raw_tail[tail_len - size + j]
          if stored_c ~= in_canon[j] then
            matched = false
            break
          end
        end
        if matched then
          overlap = size
          break
        end
      end
    end
  end
end
if existing_len > 0 and n > 0 and overlap == 0 then
  redis.call('DEL', msg_key)
end
for i = overlap + 1, n do
  redis.call('RPUSH', msg_key, ARGV[4 + i])
end
redis.call('HSET', meta_key, 'user_id', user_id, 'metadata', meta_json)
redis.call('EXPIRE', msg_key, ttl)
redis.call('EXPIRE', meta_key, ttl)
return overlap
"#;

/// Computes overlap using the exact same rules as `CONV_APPEND_LUA` (for non-Lua Redis fallbacks
/// and unit tests): full-history prefix from index 0 first, then Python's windowed tail suffix vs
/// incoming prefix over up to 500 stored tail items.
fn compute_overlap(stored_head: &[Value], stored_tail: &[Value], incoming: &[Value]) -> usize {
    let n = incoming.len();
    if stored_head.is_empty() || n == 0 {
        return 0;
    }
    let m = stored_head.len().min(n);
    if stored_head[..m] == incoming[..m] {
        return m;
    }
    let limit = stored_tail.len().min(n);
    for size in (1..=limit).rev() {
        if stored_tail[stored_tail.len() - size..] == incoming[..size] {
            return size;
        }
    }
    0
}

const LUA_PROBE_SCRIPT: &str = "local t = {}\nfor i = 1, 3 do t[#t + 1] = i end\nreturn #t";

impl RedisConversationStore {
    pub fn new(redis_url: &str, ttl_seconds: u64) -> StoreResult<Self> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| StoreError::Backend(format!("redis url: {e}")))?;
        Ok(Self {
            client,
            ttl_seconds: ttl_seconds.max(1),
            lua_capable: tokio::sync::OnceCell::new(),
        })
    }

    pub fn from_env() -> StoreResult<Self> {
        let ttl = std::env::var("AGENT_CONVERSATION_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(86_400);
        Self::new(&redis_url_from_env(), ttl)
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

    async fn supports_lua_loops(&self, conn: &mut redis::aio::ConnectionManager) -> bool {
        *self
            .lua_capable
            .get_or_init(|| async {
                let script = redis::Script::new(LUA_PROBE_SCRIPT);
                script
                    .invoke_async::<_, i64>(conn)
                    .await
                    .map(|n| n == 3)
                    .unwrap_or(false)
            })
            .await
    }
}

#[async_trait]
impl ConversationStore for RedisConversationStore {
    async fn get(&self, conversation_id: &str) -> StoreResult<Option<StoredConversation>> {
        let mut conn = self.conn().await?;
        let msg_key = conversation_messages_key(conversation_id);
        let meta_key = conversation_meta_key(conversation_id);
        let len: i64 = conn.llen(&msg_key).await?;
        if len > 0 {
            let raw_msgs: Vec<String> = conn.lrange(&msg_key, 0, -1).await?;
            let meta: HashMap<String, String> = conn.hgetall(&meta_key).await?;
            let user_id = meta.get("user_id").cloned().unwrap_or_default();
            let metadata = meta
                .get("metadata")
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let messages = raw_msgs
                .into_iter()
                .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                .collect();
            return Ok(Some(StoredConversation {
                conversation_id: conversation_id.to_string(),
                user_id,
                messages,
                metadata,
            }));
        }
        let raw: Option<String> = conn.get(conversation_key(conversation_id)).await?;
        let Some(raw) = raw else {
            return Ok(None);
        };
        let val: Value = serde_json::from_str(&raw)?;
        Ok(Some(StoredConversation {
            conversation_id: conversation_id.to_string(),
            user_id: val
                .get("user_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            messages: val
                .get("messages")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default(),
            metadata: val
                .get("metadata")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default(),
        }))
    }

    async fn get_recent(
        &self,
        conversation_id: &str,
        max_messages: usize,
    ) -> StoreResult<Option<StoredConversation>> {
        let mut conn = self.conn().await?;
        let msg_key = conversation_messages_key(conversation_id);
        let meta_key = conversation_meta_key(conversation_id);
        let len: i64 = conn.llen(&msg_key).await?;
        if len > 0 {
            let n = max_messages.max(1) as i64;
            let raw_msgs: Vec<String> = conn.lrange(&msg_key, (-n) as isize, -1).await?;
            let meta: HashMap<String, String> = conn.hgetall(&meta_key).await?;
            return Ok(Some(StoredConversation {
                conversation_id: conversation_id.to_string(),
                user_id: meta.get("user_id").cloned().unwrap_or_default(),
                messages: raw_msgs
                    .into_iter()
                    .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                    .collect(),
                metadata: meta
                    .get("metadata")
                    .and_then(|s| serde_json::from_str::<Value>(s).ok())
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default(),
            }));
        }
        let mut rec = self.get(conversation_id).await?;
        if let Some(ref mut r) = rec {
            let n = max_messages.max(1);
            if r.messages.len() > n {
                r.messages = r.messages[r.messages.len() - n..].to_vec();
            }
        }
        Ok(rec)
    }

    async fn put(
        &self,
        conversation_id: &str,
        user_id: &str,
        messages: &[Value],
        metadata: &serde_json::Map<String, Value>,
    ) -> StoreResult<()> {
        let mut conn = self.conn().await?;
        let msg_key = conversation_messages_key(conversation_id);
        let meta_key = conversation_meta_key(conversation_id);
        let meta_json = serde_json::to_string(metadata)?;
        if self.supports_lua_loops(&mut conn).await {
            let encoded: Vec<String> = messages
                .iter()
                .map(serde_json::to_string)
                .collect::<Result<Vec<_>, _>>()?;
            let script = redis::Script::new(CONV_APPEND_LUA);
            let mut inv = script.prepare_invoke();
            inv.key(&msg_key)
                .key(&meta_key)
                .arg(self.ttl_seconds as i64)
                .arg(user_id)
                .arg(&meta_json)
                .arg(encoded.len());
            for e in &encoded {
                inv.arg(e.as_str());
            }
            inv.invoke_async::<i64>(&mut conn).await?;
            return Ok(());
        }

        let existing_len: i64 = conn.llen(&msg_key).await?;
        let mut overlap = 0usize;
        if existing_len > 0 && !messages.is_empty() {
            let n = messages.len();
            let head_probe = (existing_len as usize).min(n);
            let raw_head: Vec<String> = conn.lrange(&msg_key, 0, (head_probe as isize) - 1).await?;
            let head: Vec<Value> = raw_head
                .into_iter()
                .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                .collect();
            let probe = (existing_len as usize).min(n).min(500);
            let raw_tail: Vec<String> = conn.lrange(&msg_key, -(probe as isize), -1).await?;
            let tail: Vec<Value> = raw_tail
                .into_iter()
                .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                .collect();
            if head.len() == head_probe && tail.len() == probe {
                overlap = compute_overlap(&head, &tail, messages);
            }
        }
        let to_append: Vec<&Value> = if existing_len > 0 && !messages.is_empty() && overlap == 0 {
            let _: i64 = redis::cmd("DEL")
                .arg(&msg_key)
                .query_async(&mut conn)
                .await?;
            messages.iter().collect()
        } else {
            messages[overlap..].iter().collect()
        };
        let mut pipe = redis::pipe();
        for item in to_append {
            let encoded = serde_json::to_string(item)?;
            pipe.rpush(&msg_key, encoded);
        }
        let meta_json = serde_json::to_string(metadata)?;
        pipe.hset(&meta_key, "user_id", user_id)
            .hset(&meta_key, "metadata", meta_json)
            .expire(&msg_key, self.ttl_seconds as i64)
            .expire(&meta_key, self.ttl_seconds as i64)
            .query_async::<()>(&mut conn)
            .await?;
        Ok(())
    }
}

#[derive(Default, Clone)]
pub struct InMemoryConversationStore {
    items: Arc<Mutex<HashMap<String, StoredConversation>>>,
}

#[async_trait]
impl ConversationStore for InMemoryConversationStore {
    async fn get(&self, conversation_id: &str) -> StoreResult<Option<StoredConversation>> {
        Ok(self.items.lock().get(conversation_id).cloned())
    }

    async fn put(
        &self,
        conversation_id: &str,
        user_id: &str,
        messages: &[Value],
        metadata: &serde_json::Map<String, Value>,
    ) -> StoreResult<()> {
        self.items.lock().insert(
            conversation_id.to_string(),
            StoredConversation {
                conversation_id: conversation_id.to_string(),
                user_id: user_id.to_string(),
                messages: messages.to_vec(),
                metadata: metadata.clone(),
            },
        );
        Ok(())
    }
}

pub struct SqliteConversationStore {
    conn: Mutex<Connection>,
}

/// Uses Redis `RedisConversationStore` when reachable and falls back to a process-local in-memory
/// store on Redis transport errors so chat runs remain usable in non-Redis dev/test deployments.
pub struct ResilientConversationStore {
    redis: RedisConversationStore,
    fallback: InMemoryConversationStore,
}

impl ResilientConversationStore {
    pub fn new(redis: RedisConversationStore) -> Self {
        Self {
            redis,
            fallback: InMemoryConversationStore::default(),
        }
    }
}

#[async_trait]
impl ConversationStore for ResilientConversationStore {
    async fn get(&self, conversation_id: &str) -> StoreResult<Option<StoredConversation>> {
        match self.redis.get(conversation_id).await {
            Ok(v) => Ok(v),
            Err(_) => self.fallback.get(conversation_id).await,
        }
    }
    async fn get_recent(
        &self,
        conversation_id: &str,
        max_messages: usize,
    ) -> StoreResult<Option<StoredConversation>> {
        match self.redis.get_recent(conversation_id, max_messages).await {
            Ok(v) => Ok(v),
            Err(_) => {
                self.fallback
                    .get_recent(conversation_id, max_messages)
                    .await
            }
        }
    }
    async fn put(
        &self,
        conversation_id: &str,
        user_id: &str,
        messages: &[Value],
        metadata: &serde_json::Map<String, Value>,
    ) -> StoreResult<()> {
        let res = self
            .redis
            .put(conversation_id, user_id, messages, metadata)
            .await;
        let fb = self
            .fallback
            .put(conversation_id, user_id, messages, metadata)
            .await;
        if res.is_err() {
            return fb;
        }
        Ok(())
    }
}

impl SqliteConversationStore {
    pub fn open(path: impl AsRef<Path>) -> StoreResult<Self> {
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create conv db dir: {e}")))?;
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA busy_timeout=30000;
            CREATE TABLE IF NOT EXISTS conversations (
              conversation_id TEXT PRIMARY KEY,
              user_id TEXT NOT NULL,
              messages_json TEXT NOT NULL,
              metadata_json TEXT NOT NULL,
              updated_at_s REAL NOT NULL
            );
            "#,
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }
}

#[async_trait]
impl ConversationStore for SqliteConversationStore {
    async fn get(&self, conversation_id: &str) -> StoreResult<Option<StoredConversation>> {
        let conn = self.conn.lock();
        let row: Option<(String, String, String)> = conn
            .query_row(
                "SELECT user_id, messages_json, metadata_json FROM conversations WHERE conversation_id=?",
                params![conversation_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .ok();
        Ok(row.map(|(user_id, msgs, meta)| StoredConversation {
            conversation_id: conversation_id.to_string(),
            user_id,
            messages: serde_json::from_str::<Value>(&msgs)
                .ok()
                .and_then(|v| v.as_array().cloned())
                .unwrap_or_default(),
            metadata: serde_json::from_str::<Value>(&meta)
                .ok()
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default(),
        }))
    }

    async fn put(
        &self,
        conversation_id: &str,
        user_id: &str,
        messages: &[Value],
        metadata: &serde_json::Map<String, Value>,
    ) -> StoreResult<()> {
        let conn = self.conn.lock();
        conn.execute(
            "INSERT OR REPLACE INTO conversations(conversation_id, user_id, messages_json, metadata_json, updated_at_s) VALUES (?,?,?,?,?)",
            params![
                conversation_id,
                user_id,
                serde_json::to_string(messages)?,
                serde_json::to_string(&Value::Object(metadata.clone()))?,
                crate::now_ts_s(),
            ],
        )?;
        let _ = json!(null);
        Ok(())
    }
}

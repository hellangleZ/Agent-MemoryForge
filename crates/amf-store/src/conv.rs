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
}

impl RedisConversationStore {
    pub fn new(redis_url: &str, ttl_seconds: u64) -> StoreResult<Self> {
        let client = redis::Client::open(redis_url)
            .map_err(|e| StoreError::Backend(format!("redis url: {e}")))?;
        Ok(Self {
            client,
            ttl_seconds: ttl_seconds.max(1),
        })
    }

    pub fn from_env() -> StoreResult<Self> {
        let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "localhost".into());
        let port = std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".into());
        let db = std::env::var("REDIS_DB").unwrap_or_else(|_| "0".into());
        let ttl = std::env::var("AGENT_CONVERSATION_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(86_400);
        Self::new(&format!("redis://{host}:{port}/{db}"), ttl)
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
        let existing_len: i64 = conn.llen(&msg_key).await?;
        let mut overlap = 0usize;
        if existing_len > 0 && !messages.is_empty() {
            let probe = (existing_len as usize).min(messages.len()).min(200);
            let raw_tail: Vec<String> = conn.lrange(&msg_key, -(probe as isize), -1).await?;
            let tail: Vec<Value> = raw_tail
                .into_iter()
                .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                .collect();
            if tail.len() == probe {
                for size in (1..=tail.len().min(messages.len())).rev() {
                    if tail[tail.len() - size..] == messages[..size] {
                        overlap = size;
                        break;
                    }
                }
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

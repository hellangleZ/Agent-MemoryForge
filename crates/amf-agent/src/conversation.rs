//! Python-compatible conversation storage (`RedisConversationStore` schema)
//! with bounded-timeout RESP2 Redis client and local SQLite/in-memory fallback.
//!
//! Unlike `ConversationStore::get_recent_for_user` (which filters owner mismatches into `None`),
//! `load_owned` inspects the raw stored owner and returns `403` on non-matching or unknown-owner
//! records with content, matching `core_routes.py::_load_owned_conversation`.

use parking_lot::Mutex;
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone, PartialEq)]
pub struct RawConversation {
    pub conversation_id: String,
    pub user_id: String,
    pub messages: Vec<Value>,
    pub metadata: Map<String, Value>,
}

#[derive(Debug)]
pub enum ConversationLoadError {
    AccessDenied(String),
}

impl ConversationLoadError {
    pub fn status_code(&self) -> u16 {
        match self {
            Self::AccessDenied(_) => 403,
        }
    }

    pub fn detail(&self) -> &str {
        match self {
            Self::AccessDenied(m) => m.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum RespValue {
    Simple(String),
    Error(String),
    Integer(i64),
    Bulk(Option<Vec<u8>>),
    Array(Vec<RespValue>),
}

impl RespValue {
    pub fn as_str_lossy(&self) -> Option<String> {
        match self {
            Self::Simple(s) => Some(s.clone()),
            Self::Bulk(Some(b)) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Integer(n) => Some(*n),
            _ => self.as_str_lossy().and_then(|s| s.parse().ok()),
        }
    }
}

pub fn resp_parse_host_port(url_or_host: &str) -> (String, u16, i64, Option<String>) {
    if url_or_host.starts_with("redis://") || url_or_host.starts_with("rediss://") {
        if let Ok(u) = reqwest::Url::parse(url_or_host) {
            let host = u.host_str().unwrap_or("127.0.0.1").to_string();
            let port = u.port().unwrap_or(6379);
            let db = u.path().trim_start_matches('/').parse().unwrap_or(0);
            let pass = u.password().map(str::to_string);
            return (host, port, db, pass);
        }
    }
    if let Some((h, p)) = url_or_host.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return (h.to_string(), port, 0, None);
        }
    }
    (url_or_host.to_string(), 6379, 0, None)
}

async fn resp_encode_command(args: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + args.iter().map(|a| a.len()).sum::<usize>());
    out.extend_from_slice(format!("*{}\r\n", args.len()).as_bytes());
    for a in args {
        out.extend_from_slice(format!("${}\r\n", a.len()).as_bytes());
        out.extend_from_slice(a);
        out.extend_from_slice(b"\r\n");
    }
    out
}

fn read_crlf_line<'a>(
    stream: &'a mut tokio::io::ReadHalf<TcpStream>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<Vec<u8>>> + Send + 'a>> {
    Box::pin(async move {
        let mut out = Vec::with_capacity(32);
        let mut b = [0u8; 1];
        loop {
            let n = stream.read(&mut b).await?;
            if n == 0 {
                anyhow::bail!("unexpected EOF from Redis");
            }
            out.push(b[0]);
            if out.len() >= 2 && out[out.len() - 2] == b'\r' && out[out.len() - 1] == b'\n' {
                out.truncate(out.len() - 2);
                return Ok(out);
            }
            if out.len() > 1024 * 1024 {
                anyhow::bail!("Redis line too long");
            }
        }
    })
}

fn read_resp_value<'a>(
    stream: &'a mut tokio::io::ReadHalf<TcpStream>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = anyhow::Result<RespValue>> + Send + 'a>> {
    Box::pin(async move {
        let line = read_crlf_line(stream).await?;
        if line.is_empty() {
            anyhow::bail!("empty Redis reply");
        }
        let kind = line[0];
        let rest = String::from_utf8_lossy(&line[1..]).to_string();
        match kind {
            b'+' => Ok(RespValue::Simple(rest)),
            b'-' => Ok(RespValue::Error(rest)),
            b':' => Ok(RespValue::Integer(rest.parse().unwrap_or(0))),
            b'$' => {
                let n: i64 = rest.parse().unwrap_or(-1);
                if n < 0 {
                    return Ok(RespValue::Bulk(None));
                }
                let mut buf = vec![0u8; n as usize + 2];
                stream.read_exact(&mut buf).await?;
                buf.truncate(n as usize);
                Ok(RespValue::Bulk(Some(buf)))
            }
            b'*' => {
                let n: i64 = rest.parse().unwrap_or(-1);
                if n < 0 {
                    return Ok(RespValue::Array(Vec::new()));
                }
                let mut items = Vec::with_capacity(n as usize);
                for _ in 0..n {
                    items.push(read_resp_value(stream).await?);
                }
                Ok(RespValue::Array(items))
            }
            _ => anyhow::bail!("unknown Redis reply prefix: {kind}"),
        }
    })
}

pub struct RespRedisClient {
    pub host: String,
    pub port: u16,
    pub db: i64,
    pub password: Option<String>,
    pub connect_timeout: Duration,
    pub io_timeout: Duration,
    circuit_open_until: Mutex<Option<Instant>>,
}

impl RespRedisClient {
    pub fn from_env() -> Self {
        let url = std::env::var("REDIS_URL")
            .ok()
            .filter(|s| !s.trim().is_empty());
        let (host, port, db, pass) = if let Some(u) = url {
            resp_parse_host_port(&u)
        } else {
            let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "127.0.0.1".into());
            let port = std::env::var("REDIS_PORT")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(6379);
            let db = std::env::var("REDIS_DB")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            (host, port, db, None)
        };
        Self {
            host,
            port,
            db,
            password: pass,
            connect_timeout: Duration::from_millis(300),
            io_timeout: Duration::from_millis(800),
            circuit_open_until: Mutex::new(None),
        }
    }

    pub fn is_circuit_open(&self) -> bool {
        self.circuit_open_until
            .lock()
            .map(|t| Instant::now() < t)
            .unwrap_or(false)
    }

    fn trip_circuit(&self) {
        *self.circuit_open_until.lock() = Some(Instant::now() + Duration::from_secs(5));
    }

    pub fn clear_circuit(&self) {
        *self.circuit_open_until.lock() = None;
    }

    async fn connect(
        &self,
    ) -> anyhow::Result<(tokio::io::ReadHalf<TcpStream>, tokio::io::WriteHalf<TcpStream>)> {
        let stream = tokio::time::timeout(
            self.connect_timeout,
            TcpStream::connect((self.host.as_str(), self.port)),
        )
        .await
        .map_err(|_| anyhow::anyhow!("redis connect timeout"))??;
        let _ = stream.set_nodelay(true);
        let (mut r, mut w) = tokio::io::split(stream);
        if let Some(pass) = self.password.as_deref().filter(|s| !s.is_empty()) {
            let args = vec![b"AUTH".as_slice(), pass.as_bytes()];
            w.write_all(&resp_encode_command(&args).await).await?;
            w.flush().await?;
            let _ = tokio::time::timeout(self.io_timeout, read_resp_value(&mut r)).await??;
        }
        if self.db != 0 {
            let dbs = self.db.to_string();
            let args = vec![b"SELECT".as_slice(), dbs.as_bytes()];
            w.write_all(&resp_encode_command(args.as_slice()).await).await?;
            w.flush().await?;
            let _ = tokio::time::timeout(self.io_timeout, read_resp_value(&mut r)).await??;
        }
        Ok((r, w))
    }

    pub async fn command(&self, args: &[&[u8]]) -> anyhow::Result<RespValue> {
        if self.is_circuit_open() {
            anyhow::bail!("redis circuit open");
        }
        let fut = async {
            let (mut r, mut w) = self.connect().await?;
            w.write_all(&resp_encode_command(args).await).await?;
            w.flush().await?;
            let val = read_resp_value(&mut r).await?;
            match val {
                RespValue::Error(e) => anyhow::bail!("redis error: {e}"),
                other => Ok(other),
            }
        };
        match tokio::time::timeout(self.io_timeout, fut).await {
            Ok(Ok(v)) => {
                self.clear_circuit();
                Ok(v)
            }
            Ok(Err(e)) => {
                self.trip_circuit();
                Err(e)
            }
            Err(_) => {
                self.trip_circuit();
                anyhow::bail!("redis operation timed out")
            }
        }
    }

    pub async fn pipeline_batch(&self, cmds: &[Vec<Vec<u8>>]) -> anyhow::Result<Vec<RespValue>> {
        if cmds.is_empty() {
            return Ok(Vec::new());
        }
        if self.is_circuit_open() {
            anyhow::bail!("redis circuit open");
        }
        let fut = async {
            let (mut r, mut w) = self.connect().await?;
            let mut payload = Vec::new();
            for c in cmds {
                let refs: Vec<&[u8]> = c.iter().map(|s| s.as_slice()).collect();
                payload.extend_from_slice(&resp_encode_command(&refs).await);
            }
            w.write_all(&payload).await?;
            w.flush().await?;
            let mut out = Vec::with_capacity(cmds.len());
            for _ in 0..cmds.len() {
                out.push(read_resp_value(&mut r).await?);
            }
            Ok(out)
        };
        match tokio::time::timeout(self.io_timeout, fut).await {
            Ok(res) => {
                if res.is_ok() {
                    self.clear_circuit();
                } else {
                    self.trip_circuit();
                }
                res
            }
            Err(_) => {
                self.trip_circuit();
                anyhow::bail!("redis pipeline timed out")
            }
        }
    }
}

fn default_local_fallback() -> Arc<dyn amf_store::ConversationStore> {
    let dir = std::env::var("AMF_RUNTIME_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(".runtime"));
    let path = dir.join(format!("agent_conversations_{}.db", std::process::id()));
    match amf_store::SqliteConversationStore::open(&path) {
        Ok(s) => Arc::new(s),
        Err(_) => Arc::new(amf_store::InMemoryConversationStore::default()),
    }
}

pub struct CompatConversationStore {
    pub redis: Arc<RespRedisClient>,
    pub ttl_seconds: u64,
    local: Arc<dyn amf_store::ConversationStore>,
}

impl CompatConversationStore {
    pub fn from_env() -> Arc<Self> {
        Self::new(None)
    }

    pub fn new(fallback: Option<Arc<dyn amf_store::ConversationStore>>) -> Arc<Self> {
        let ttl = std::env::var("AGENT_CONVERSATION_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(86_400)
            .max(1);
        Arc::new(Self {
            redis: Arc::new(RespRedisClient::from_env()),
            ttl_seconds: ttl,
            local: fallback.unwrap_or_else(default_local_fallback),
        })
    }

    pub fn messages_key(cid: &str) -> String {
        format!("conv:{cid}:messages")
    }

    pub fn meta_key(cid: &str) -> String {
        format!("conv:{cid}:meta")
    }

    pub fn base_key(cid: &str) -> String {
        format!("conv:{cid}")
    }

    async fn redis_get_raw(
        &self,
        cid: &str,
        max_messages: Option<usize>,
    ) -> anyhow::Result<Option<RawConversation>> {
        let mk = Self::messages_key(cid);
        let bk = Self::base_key(cid);
        let len_val = self.redis.command(&[b"LLEN", mk.as_bytes()]).await?;
        let len = len_val.as_i64().unwrap_or(0);
        if len > 0 {
            let meta_key = Self::meta_key(cid);
            let meta_v = self.redis.command(&[b"HGETALL", meta_key.as_bytes()]).await?;
            let mut meta_map = HashMap::new();
            if let RespValue::Array(items) = &meta_v {
                for pair in items.chunks(2) {
                    if let [k, v] = pair {
                        if let (Some(ks), Some(vs)) = (k.as_str_lossy(), v.as_str_lossy()) {
                            meta_map.insert(ks, vs);
                        }
                    }
                }
            }
            let range_args: Vec<Vec<u8>> = if let Some(n) = max_messages.filter(|n| *n > 0) {
                let s = (-(n as i64)).to_string();
                vec![
                    b"LRANGE".to_vec(),
                    mk.clone().into_bytes(),
                    s.into_bytes(),
                    b"-1".to_vec(),
                ]
            } else {
                vec![
                    b"LRANGE".to_vec(),
                    mk.clone().into_bytes(),
                    b"0".to_vec(),
                    b"-1".to_vec(),
                ]
            };
            let refs: Vec<&[u8]> = range_args.iter().map(|v| v.as_slice()).collect();
            let msgs_v = self.redis.command(&refs).await?;
            let messages = match msgs_v {
                RespValue::Array(items) => items
                    .into_iter()
                    .filter_map(|it| it.as_str_lossy())
                    .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                    .filter(|v| v.is_object())
                    .collect(),
                _ => Vec::new(),
            };
            let metadata = meta_map
                .get("metadata")
                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let user_id = meta_map.get("user_id").cloned().unwrap_or_default();
            return Ok(Some(RawConversation {
                conversation_id: cid.to_string(),
                user_id,
                messages,
                metadata,
            }));
        }
        let raw = self.redis.command(&[b"GET", bk.as_bytes()]).await?;
        if let RespValue::Bulk(Some(bytes)) = raw {
            let val: serde_json::Value = serde_json::from_slice(&bytes)?;
            let mut messages: Vec<Value> = val
                .get("messages")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if let Some(n) = max_messages.filter(|n| *n > 0) {
                if messages.len() > n {
                    messages = messages[messages.len() - n..].to_vec();
                }
            }
            let len = messages.len();
            let user_id = val
                .get("user_id")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let metadata = val
                .get("metadata")
                .and_then(|v| v.as_object())
                .cloned()
                .unwrap_or_default();
            return Ok(Some(RawConversation {
                conversation_id: cid.to_string(),
                user_id,
                messages,
                metadata,
            }));
        }
        Ok(None)
    }

    pub async fn get_raw(&self, cid: &str, max_messages: Option<usize>) -> Option<RawConversation> {
        if let Ok(Some(rec)) = self.redis_get_raw(cid, max_messages).await {
            return Some(rec);
        }
        self.local
            .get(cid)
            .await
            .ok()
            .flatten()
            .map(|rec| {
                let mut messages = rec.messages;
                if let Some(n) = max_messages.filter(|n| *n > 0) {
                    if messages.len() > n {
                        messages = messages[messages.len() - n..].to_vec();
                    }
                }
                RawConversation {
                    conversation_id: rec.conversation_id,
                    user_id: rec.user_id,
                    messages,
                    metadata: rec.metadata,
                }
            })
    }

    pub async fn load_owned_raw(&self, cid: &str) -> Option<RawConversation> {
        if let Ok(Some(rec)) = self.redis_get_raw_unbounded(cid).await {
            return Some(rec);
        }
        self.local
            .get(cid)
            .await
            .ok()
            .flatten()
            .map(|rec| RawConversation {
                conversation_id: cid.to_string(),
                user_id: rec.user_id,
                messages: rec.messages,
                metadata: rec.metadata,
            })
    }

    async fn redis_get_raw_unbounded(&self, cid: &str) -> anyhow::Result<Option<RawConversation>> {
        self.redis_get_raw(cid, None).await
    }

    pub async fn load_owned(
        &self,
        cid: &str,
        user_id: &str,
        max_messages: usize,
    ) -> Result<Option<RawConversation>, ConversationLoadError> {
        // Use unbounded full record to determine owner (Python `get` on full key when incremental
        // store unavailable; `get_recent` still carries user_id from meta hash).
        let rec = self.get_raw(cid, Some(max_messages)).await;
        let rec = if rec.is_none() {
            self.load_owned_raw_fallback(cid).await
        } else {
            rec
        };
        let Some(rec) = rec else { return Ok(None) };
        let raw_owner = rec.user_id.trim().to_string();
        let meta_owner = rec
            .metadata
            .get("user_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let owner = if raw_owner.is_empty() {
            meta_owner
        } else {
            raw_owner
        };
        let has_content = !rec.messages.is_empty();
        if !owner.is_empty() && owner != user_id {
            return Err(ConversationLoadError::AccessDenied(
                "conversation access denied".into(),
            ));
        }
        if owner.is_empty() && has_content {
            return Err(ConversationLoadError::AccessDenied(
                "conversation owner unknown".into(),
            ));
        }
        Ok(Some(rec))
    }

    async fn load_owned_raw_fallback(&self, cid: &str) -> Option<RawConversation> {
        self.local
            .get(cid)
            .await
            .ok()
            .flatten()
            .map(|rec| RawConversation {
                conversation_id: cid.to_string(),
                user_id: rec.user_id,
                messages: rec.messages,
                metadata: rec.metadata,
            })
    }

    pub async fn put(
        &self,
        cid: &str,
        user_id: &str,
        messages: &[Value],
        metadata: &Map<String, Value>,
    ) -> anyhow::Result<()> {
        let filtered: Vec<Value> = messages.iter().filter(|m| m.is_object()).cloned().collect();
        // Fallback puts get the un-windowed history so local history accumulates normally.
        let _ = self.local.put(cid, user_id, &filtered, metadata).await;
        if self.redis.is_circuit_open() {
            return Ok(());
        }
        let mk = Self::messages_key(cid);
        let metak = Self::meta_key(cid);
        let len_val = self.redis.command(&[b"LLEN", mk.as_bytes()]).await?;
        let existing_len = len_val.as_i64().unwrap_or(0);
        let mut overlap = 0usize;
        if existing_len > 0 && !filtered.is_empty() {
            let probe = (existing_len as usize).min(filtered.len()).min(200);
            let start = format!("-{}", probe);
            let tail_v = self
                .redis
                .command(&[b"LRANGE", mk.as_bytes(), start.as_bytes(), b"-1"])
                .await?;
            let tail: Vec<Value> = match tail_v {
                RespValue::Array(items) => items
                    .into_iter()
                    .filter_map(|i| i.as_str_lossy())
                    .filter_map(|s| serde_json::from_str::<Value>(&s).ok())
                    .collect(),
                _ => Vec::new(),
            };
            let limit = tail.len().min(filtered.len());
            for size in (1..=limit).rev() {
                if tail[tail.len() - size..] == filtered[..size] {
                    overlap = size;
                    break;
                }
            }
        }
        let to_append = if existing_len > 0 && !filtered.is_empty() && overlap == 0 {
            let _ = self.redis.command(&[b"DEL", mk.as_bytes()]).await?;
            filtered.as_slice()
        } else {
            &filtered[overlap.min(filtered.len())..]
        };
        let meta_s = serde_json::to_string(&Value::Object(metadata.clone()))?;
        let mut cmds: Vec<Vec<Vec<u8>>> = Vec::new();
        if !to_append.is_empty() {
            let mut push_cmd = vec![b"RPUSH".to_vec(), mk.clone().into_bytes()];
            for m in to_append {
                push_cmd.push(serde_json::to_vec(m)?);
            }
            cmds.push(push_cmd);
        }
        cmds.push(vec![
            b"HSET".to_vec(),
            metak.clone().into_bytes(),
            b"user_id".to_vec(),
            user_id.as_bytes().to_vec(),
            b"metadata".to_vec(),
            meta_s.into_bytes(),
        ]);
        cmds.push(vec![
            b"EXPIRE".to_vec(),
            mk.into_bytes(),
            self.ttl_seconds.to_string().into_bytes(),
        ]);
        cmds.push(vec![
            b"EXPIRE".to_vec(),
            metak.into_bytes(),
            self.ttl_seconds.to_string().into_bytes(),
        ]);
        self.redis.pipeline_batch(&cmds).await?;
        Ok(())
    }
}

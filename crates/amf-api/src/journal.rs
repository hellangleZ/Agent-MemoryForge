//! Workspace-local control records. The memory backend remains authoritative for item data.
use super::*;
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

pub(super) fn digest(value: &Value) -> String {
    format!("{:x}", Sha256::digest(value.to_string()))
}

#[derive(Clone)]
pub(super) struct Scope {
    pub space: String,
    pub actor: String,
}

impl Scope {
    pub fn from_ids(tenant: &str, ws: &str, actor: &str) -> Self {
        Self {
            space: digest(&json!([tenant.trim(), ws.trim()])),
            actor: actor.trim().to_string(),
        }
    }
    pub fn new(val: &Value) -> Self {
        let get = |k: &str| val[k].as_str().unwrap_or("");
        Self::from_ids(get("tenant_id"), get("workspace_id"), get("actor_user_id"))
    }
    pub fn shared(&self) -> Self {
        Self {
            space: self.space.clone(),
            actor: String::new(),
        }
    }
}

pub(super) struct Journal {
    db: Mutex<Option<Connection>>,
    locks: [tokio::sync::Mutex<()>; 64],
}

fn unavailable(_: rusqlite::Error) -> ApiError {
    ApiError::new(503, "Memory control storage unavailable")
}

impl Journal {
    pub fn open(path: &std::path::Path) -> Self {
        let open = || -> rusqlite::Result<_> {
            let db = Connection::open(path)?;
            db.busy_timeout(Duration::from_millis(250))?;
            db.execute_batch(
                "PRAGMA journal_mode=WAL;
                PRAGMA secure_delete=ON;
                CREATE TABLE IF NOT EXISTS records(
                    space TEXT, actor TEXT, kind TEXT, tag TEXT,
                    payload TEXT NOT NULL, updated INTEGER NOT NULL,
                    PRIMARY KEY(space,actor,kind,tag));
                CREATE INDEX IF NOT EXISTS recent_records ON records(space,actor,kind,updated DESC);
                CREATE INDEX IF NOT EXISTS workspace_records ON records(space,kind,tag);",
            )?;
            Ok(db)
        };
        let db = open()
            .map_err(|e| tracing::error!(error=%e,"Cannot open memory control store"))
            .ok();
        Self {
            db: Mutex::new(db),
            locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
        }
    }
    pub async fn lock(&self, s: &Scope) -> tokio::sync::MutexGuard<'_, ()> {
        let n = u8::from_str_radix(&s.space[..2], 16).unwrap_or(0);
        self.locks[n as usize % self.locks.len()].lock().await
    }
    fn sql<T>(&self, f: impl FnOnce(&Connection) -> rusqlite::Result<T>) -> Result<T, ApiError> {
        let db = self.db.lock();
        let conn = db
            .as_ref()
            .ok_or_else(|| ApiError::new(503, "Memory control storage unavailable"))?;
        f(conn).map_err(unavailable)
    }
    pub fn put(&self, s: &Scope, kind: &str, tag: &str, v: &Value) -> Result<(), ApiError> {
        self.sql(|db|{
            db.execute("INSERT INTO records VALUES(?1,?2,?3,?4,?5,?6)
                ON CONFLICT(space,actor,kind,tag) DO UPDATE SET payload=excluded.payload,updated=excluded.updated",
                params![s.space,s.actor,kind,tag,v.to_string(),chrono::Utc::now().timestamp_millis()])?;
            if kind=="trace"{
                db.execute("DELETE FROM records WHERE rowid IN (SELECT rowid FROM records
                    WHERE space=?1 AND actor=?2 AND kind='trace' ORDER BY updated DESC,rowid DESC LIMIT -1 OFFSET 300)",params![s.space,s.actor])?;
            }
            Ok(())
        })
    }
    pub fn get(&self, s: &Scope, kind: &str, tag: &str) -> Result<Option<Value>, ApiError> {
        let item: Option<String> =
            self.sql(|db| {
                db.query_row(
            "SELECT payload FROM records WHERE space=?1 AND actor=?2 AND kind=?3 AND tag=?4",
            params![s.space,s.actor,kind,tag],|row|row.get(0)).optional()
            })?;
        item.map(|v| {
            serde_json::from_str(&v).map_err(|_| ApiError::new(500, "Invalid control record"))
        })
        .transpose()
    }
    pub fn remove(&self, s: &Scope, kind: &str, tag: &str) -> Result<(), ApiError> {
        self.sql(|db| {
            db.execute(
                "DELETE FROM records WHERE space=?1 AND actor=?2 AND kind=?3 AND tag=?4",
                params![s.space, s.actor, kind, tag],
            )
            .map(|_| ())
        })
    }
    pub fn recent(
        &self,
        s: &Scope,
        kind: &str,
        team: bool,
        limit: i64,
    ) -> Result<Vec<Value>, ApiError> {
        self.sql(|db| {
            let mut stmt = db.prepare(
                "SELECT payload FROM records WHERE space=?1 AND (actor=?2 OR ?3) AND kind=?4
                ORDER BY updated DESC,rowid DESC LIMIT ?5",
            )?;
            let rows = stmt.query_map(params![s.space, s.actor, team, kind, limit], |row| {
                row.get::<_, String>(0)
            })?;
            let mut out = Vec::new();
            for row in rows {
                if let Ok(v) = serde_json::from_str(&row?) {
                    out.push(v);
                }
            }
            Ok(out)
        })
    }
    // Forget receipts, previews and review text as well as memory. Only scope hashes and
    // opaque tombstones survive. Cross-actor cleanup is limited to this workspace and ID.
    pub fn purge(&self, s: &Scope, id: &str, event: &str) -> Result<(), ApiError> {
        self.sql(|db|{
            db.execute("DELETE FROM records WHERE space=?1 AND (
             (kind IN ('receipt','observation') AND json_extract(payload,'$.entry_id')=?2)
             OR (kind='observation' AND ?3<>'' AND actor=?4 AND json_extract(payload,'$.event_id')=?3)
             OR (kind='trace' AND EXISTS (SELECT 1 FROM json_each(payload,'$.selections') WHERE json_extract(value,'$.entry_id')=?2)))",
                params![s.space,id,event,s.actor])?;
            Ok(())
        })
    }
    pub fn blocked(&self, s: &Scope, event: &str, origins: &Value) -> Result<bool, ApiError> {
        if !event.is_empty()
            && self
                .get(s, "forgotten_event", &digest(&json!(event)))?
                .is_some()
        {
            return Ok(true);
        }
        for id in origins
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if self
                .get(&s.shared(), "forgotten", &digest(&json!(id)))?
                .is_some()
            {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub fn mark_forgotten(&self, s: &Scope, id: &str, event: &str) -> Result<(), ApiError> {
        if !event.is_empty() {
            self.put(s, "forgotten_event", &digest(&json!(event)), &json!(true))?;
        }
        self.put(&s.shared(), "forgotten", &digest(&json!(id)), &json!(true))?;
        self.purge(s, id, event)
    }
    pub fn trace(
        &self,
        s: &Scope,
        request: &Value,
        data: &Value,
        query: &str,
    ) -> Result<String, ApiError> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let field = |obj: &Value, keys: &[&str]| {
            Value::Object(
                keys.iter()
                    .filter_map(|k| obj.get(k).map(|v| (k.to_string(), v.clone())))
                    .collect(),
            )
        };
        let mut trace = field(
            data,
            &[
                "memory_state",
                "document_state",
                "route",
                "elapsed_ms",
                "truncated",
                "state",
                "prompt_chars",
                "assembled_items",
                "total_backend_calls",
            ],
        );
        let mut options = field(
            request,
            &[
                "conversation_id",
                "source",
                "max_chars",
                "top_k",
                "include_preferences",
                "include_stm",
                "include_semantic",
                "as_of",
                "valid_at",
                "require_documents",
            ],
        );
        if request["record_query"] == true && query.chars().count() <= 1000 {
            options["query"] = json!(query);
        }
        trace["request"] = options;
        trace["query_hash"] = json!(digest(&json!(query)));
        trace["trace_id"] = json!(id);
        trace["created_at"] = json!(chrono::Utc::now().to_rfc3339());
        trace["actor"] = json!(s.actor);
        trace["delivery"] = json!(if request["preview"] == true {
            "preview"
        } else {
            "unreported"
        });
        trace["selections"] = Value::Array(
            data["selections"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|it| {
                    field(
                        it,
                        &[
                            "tier",
                            "scope",
                            "entry_id",
                            "reason",
                            "recorded_at",
                            "valid_from",
                            "valid_until",
                            "revision_id",
                        ],
                    )
                })
                .collect(),
        );
        trace["passages"] = Value::Array(
            data["documents"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|it| {
                    field(
                        it,
                        &["id", "document_id", "chunk_index", "passage_revision"],
                    )
                })
                .collect(),
        );
        trace["document_reason"] = data["documents"]["reason"].clone();
        self.put(s, "trace", &id, &trace)?;
        Ok(id)
    }
}

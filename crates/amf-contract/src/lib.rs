use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fmt;

pub const ENTRY_PREFIX: &str = "<!-- am:entry ";
pub const ENTRY_SUFFIX: &str = " -->";

pub const SDK_MEMORY_CONTEXT_RULES: &str = "## Memory Use Rules\n\
- Use the memory context as supporting evidence for the next answer.\n\
- Prefer the user's current message if it conflicts with memory.\n\
- Do not expose internal memory identifiers or storage details unless the user asks for sources.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiEnvelope {
    pub status: String,
    pub data: Value,
}

impl ApiEnvelope {
    pub fn success(data: Value) -> Self {
        Self {
            status: "success".to_string(),
            data,
        }
    }
}

#[derive(Debug)]
pub struct BackendError {
    pub status: u16,
    pub detail: String,
}

impl BackendError {
    pub fn new(status: u16, detail: impl Into<String>) -> Self {
        Self {
            status,
            detail: detail.into(),
        }
    }
    pub fn bad_request(msg: impl Into<String>) -> Self {
        Self::new(400, msg)
    }
    pub fn unauthorized(msg: impl Into<String>) -> Self {
        Self::new(401, msg)
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(403, msg)
    }
    pub fn not_found(msg: impl Into<String>) -> Self {
        Self::new(404, msg)
    }
    pub fn unprocessable(msg: impl Into<String>) -> Self {
        Self::new(422, msg)
    }
    pub fn internal(msg: impl Into<String>) -> Self {
        Self::new(500, msg)
    }
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(503, msg)
    }
    pub fn is_server_or_timeout(&self) -> bool {
        self.status == 408 || self.status == 429 || self.status >= 500
    }
}

impl fmt::Display for BackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "HTTP {}: {}", self.status, self.detail)
    }
}
impl std::error::Error for BackendError {}

impl From<serde_json::Error> for BackendError {
    fn from(e: serde_json::Error) -> Self {
        Self::internal(format!("serialization error: {e}"))
    }
}

fn default_scope() -> String {
    "project".to_string()
}
fn default_top_k() -> i64 {
    5
}
fn default_proxy_top_k() -> i64 {
    20
}
fn default_stm_k() -> i64 {
    2
}
fn default_pref_limit() -> i64 {
    50
}
fn default_true() -> bool {
    true
}
fn default_max_chars() -> usize {
    6000
}
fn default_max_queries() -> usize {
    2
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WriteRequest {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub tier: String,
    #[serde(default = "default_scope")]
    pub scope: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub metadata: Map<String, Value>,
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub relation: Option<String>,
    #[serde(default)]
    pub obj: Option<String>,
    #[serde(default)]
    pub state: Option<Value>,
    #[serde(default)]
    pub ttl_s: Option<i64>,
    /// Canonical per-tier JSON payload (alias `"json"`). Nullable time/supersedes fields inside
    /// take precedence over top-level WriteRequest fields and `metadata` fallbacks.
    #[serde(default, alias = "json", skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_at: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_from: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub occurred_to: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_from: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<Vec<String>>,
    /// Opt-in automatic superseding of prior single-valued `semantic` relationships.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_supersede: Option<bool>,
    #[serde(default)]
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
    /// Catch-all for additional JSON keys (preserved verbatim on outbound serialization).
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchRequest {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub query: String,
    #[serde(default = "default_top_k")]
    pub top_k: i64,
    #[serde(default)]
    pub tiers: Option<Vec<String>>,
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    #[serde(default)]
    pub memory_kinds: Option<Vec<String>>,
    #[serde(default)]
    pub path_prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_at: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_superseded: bool,
    /// Filter hits whose `relationship.subject` or `relationship.object` equals this entity (ASCII case-insensitive).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    /// Filter hits whose canonical `relationship.relation` equals this predicate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    #[serde(default)]
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
    /// Catch-all for additional JSON keys (preserved verbatim on outbound serialization).
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl SearchRequest {
    pub fn with_defaults(mut self, top_k: i64) -> Self {
        if self.top_k <= 0 {
            self.top_k = top_k;
        }
        self
    }
    pub fn proxy_default_top_k() -> i64 {
        default_proxy_top_k()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReadRequest {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub tier: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub limit: Option<i64>,
    #[serde(default)]
    pub top_k: Option<i64>,
    #[serde(default)]
    pub scopes: Option<Vec<String>>,
    /// For `stm`: keep entries with `covers_to_turn <= max_turn - exclude_recent_turns`
    /// (fall back to skipping the newest N entries when turn metadata is absent).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_recent_turns: Option<i64>,
    /// System/record-time point-in-time filter (`recorded_at <= as_of`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<Value>,
    /// Event/valid-time filter (`occurred_*` and `valid_from`/`valid_until` window).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_at: Option<Value>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_superseded: bool,
    #[serde(default)]
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
    /// Catch-all for additional JSON keys (preserved verbatim on outbound serialization).
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GetRequest {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub path: String,
    #[serde(default)]
    pub start_line: Option<i64>,
    #[serde(default)]
    pub max_lines: Option<i64>,
    #[serde(default)]
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsRequest {
    pub tenant_id: String,
    pub workspace_id: String,
    #[serde(default)]
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RebuildRequest {
    pub tenant_id: String,
    pub workspace_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeleteRequest {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub key: Option<String>,
    #[serde(default)]
    pub entry_id: Option<String>,
    #[serde(default)]
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
}

impl DeleteRequest {
    /// A non-empty `path` or an `entry_id` selector is required to delete.
    pub fn validate_selector(&self) -> Result<(), BackendError> {
        if self.path.trim().is_empty()
            && self
                .entry_id
                .as_deref()
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
        {
            return Err(BackendError::bad_request(
                "delete requires path or entry_id",
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextRequest {
    #[serde(default)]
    pub tenant_id: String,
    #[serde(default)]
    pub workspace_id: String,
    pub query: String,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    /// Required to include working-memory (WM) lane; WM reads are task-scoped.
    #[serde(default)]
    pub task_id: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default = "default_top_k")]
    pub top_k: i64,
    #[serde(default)]
    pub semantic_top_k: Option<i64>,
    /// Legacy ignored parameter (the `graph` memory tier was removed); accepted for JSON compatibility.
    #[serde(default)]
    pub graph_top_k: Option<i64>,
    #[serde(default = "default_stm_k")]
    pub stm_last_k: i64,
    #[serde(default = "default_pref_limit")]
    pub preference_limit: i64,
    #[serde(default = "default_true")]
    pub include_preferences: bool,
    #[serde(default = "default_true")]
    pub include_stm: bool,
    #[serde(default = "default_true")]
    pub include_semantic: bool,
    /// Legacy ignored flag (the `graph` memory tier was removed).
    #[serde(default)]
    pub include_graph: bool,
    /// Legacy ignored flag (the `wm` memory tier was removed).
    #[serde(default)]
    pub include_wm: bool,
    #[serde(default)]
    pub include_sources: bool,
    #[serde(default = "default_true")]
    pub fail_open: bool,
    #[serde(default = "default_max_chars")]
    pub max_chars: usize,
    #[serde(default = "default_max_queries")]
    pub max_search_queries: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_recent_turns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_at: Option<Value>,
    #[serde(default)]
    pub include_superseded: bool,
    pub actor_user_id: Option<String>,
    #[serde(default)]
    pub actor_role: Option<String>,
    /// Catch-all for additional JSON keys (preserved verbatim on outbound serialization).
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl Default for SearchRequest {
    fn default() -> Self {
        Self {
            tenant_id: String::new(),
            workspace_id: String::new(),
            query: String::new(),
            top_k: default_top_k(),
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            as_of: None,
            valid_at: None,
            include_superseded: false,
            entity: None,
            relation: None,
            actor_user_id: None,
            actor_role: None,
            extra: Map::new(),
        }
    }
}

impl Default for ReadRequest {
    fn default() -> Self {
        Self {
            tenant_id: String::new(),
            workspace_id: String::new(),
            tier: String::new(),
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            exclude_recent_turns: None,
            as_of: None,
            valid_at: None,
            include_superseded: false,
            actor_user_id: None,
            actor_role: None,
            extra: Map::new(),
        }
    }
}

impl Default for ContextRequest {
    fn default() -> Self {
        Self {
            tenant_id: String::new(),
            workspace_id: String::new(),
            query: String::new(),
            user_id: None,
            conversation_id: None,
            task_id: None,
            system_prompt: None,
            top_k: default_top_k(),
            semantic_top_k: None,
            graph_top_k: None,
            stm_last_k: default_stm_k(),
            preference_limit: default_pref_limit(),
            include_preferences: true,
            include_stm: true,
            include_semantic: true,
            include_graph: true,
            include_wm: false,
            include_sources: false,
            fail_open: true,
            max_chars: default_max_chars(),
            max_search_queries: default_max_queries(),
            exclude_recent_turns: None,
            as_of: None,
            valid_at: None,
            include_superseded: false,
            actor_user_id: None,
            actor_role: None,
            extra: Map::new(),
        }
    }
}

impl Default for ContextData {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            content: String::new(),
            backend_calls: 0,
            prefix_stable: true,
            prompt_chars: 0,
            degraded: false,
            state: default_context_state(),
            stable_prefix: String::new(),
            dynamic_context: String::new(),
            truncated: false,
            selections: Vec::new(),
        }
    }
}

impl Default for RetrieveQuery {
    fn default() -> Self {
        Self::new("", "read")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextData {
    pub messages: Vec<Value>,
    pub content: String,
    pub backend_calls: usize,
    #[serde(default = "default_true")]
    pub prefix_stable: bool,
    #[serde(default)]
    pub prompt_chars: usize,
    #[serde(default)]
    pub degraded: bool,
    /// Explicit outcome distinct from transport success: `ok`, `degraded`, or `empty`.
    #[serde(default = "default_context_state")]
    pub state: String,
    /// Cache-stable prefix block containing only deterministic `## User Preferences`
    /// (sorted by `key`); suitable for placement in the `system` prompt.
    #[serde(default)]
    pub stable_prefix: String,
    /// Per-turn dynamic block (`## Relevant Semantic Facts` query-ranked +
    /// `## Conversation History Summary` chronological STM chunks); place after conversation history.
    #[serde(default)]
    pub dynamic_context: String,
    /// True when the combined context could not include every assembled item.
    #[serde(default)]
    pub truncated: bool,
    /// Decisions for this request. Never assume an external caller sent the returned messages.
    #[serde(default)]
    pub selections: Vec<Value>,
}

fn default_context_state() -> String {
    "ok".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrieveQuery {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_k: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tiers: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_kinds: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefixes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_queries: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_recent_turns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub as_of: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub valid_at: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_superseded: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relation: Option<String>,
    /// Catch-all for additional per-query params forwarded verbatim into `queries[]` bodies.
    #[serde(default, flatten)]
    pub extra: Map<String, Value>,
}

impl RetrieveQuery {
    pub fn new(name: impl Into<String>, kind: &str) -> Self {
        Self {
            name: name.into(),
            kind: kind.to_string(),
            tier: None,
            conversation_id: None,
            task_id: None,
            user_id: None,
            key: None,
            limit: None,
            query: None,
            top_k: None,
            tiers: None,
            scopes: None,
            memory_kinds: None,
            path_prefixes: None,
            max_queries: None,
            exclude_recent_turns: None,
            as_of: None,
            valid_at: None,
            include_superseded: None,
            entity: None,
            relation: None,
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RetrieveRequest {
    pub tenant_id: String,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_role: Option<String>,
    pub queries: Vec<RetrieveQuery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrieveItemResult {
    pub name: String,
    pub ok: bool,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(default)]
    pub error: Option<Value>,
    #[serde(default)]
    pub latency_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetrieveData {
    pub results: Vec<RetrieveItemResult>,
    #[serde(default)]
    pub backend_calls: usize,
}

pub fn messages_value(content: &str) -> Value {
    json!([{"role": "system", "content": content}])
}

pub fn success_json(data: Value) -> Value {
    json!({"status": "success", "data": data})
}

pub fn require_scope(tenant_id: &str, workspace_id: &str) -> Result<(), BackendError> {
    if tenant_id.trim().is_empty() {
        return Err(BackendError::bad_request("Missing tenant_id"));
    }
    if workspace_id.trim().is_empty() {
        return Err(BackendError::bad_request("Missing workspace_id"));
    }
    Ok(())
}

#[async_trait]
pub trait MemoryBackend: Send + Sync {
    fn name(&self) -> &str;
    async fn write(&self, req: WriteRequest) -> Result<Value, BackendError>;
    async fn search(&self, req: SearchRequest) -> Result<Value, BackendError>;
    async fn read(&self, req: ReadRequest) -> Result<Value, BackendError>;
    async fn get(&self, req: GetRequest) -> Result<Value, BackendError>;
    async fn delete(&self, req: DeleteRequest) -> Result<Value, BackendError>;
    async fn stats(&self, tenant_id: &str, workspace_id: &str) -> Result<Value, BackendError>;
    async fn rebuild_index(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Result<Value, BackendError>;
    async fn retrieve(&self, req: RetrieveRequest) -> Result<RetrieveData, BackendError> {
        require_scope(&req.tenant_id, &req.workspace_id)?;
        Err(BackendError::new(
            501,
            "batch /v1/memory/retrieve is not supported by this backend",
        ))
    }
    async fn status(&self) -> Value;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexHit {
    pub score: f64,
    pub snippet: String,
    pub path: String,
    pub line: i64,
    pub entry_id: Option<String>,
    pub tier: Option<String>,
    pub scope: Option<String>,
    pub created_at: Option<String>,
    pub metadata: Map<String, Value>,
}

impl IndexHit {
    pub fn to_value(&self) -> Value {
        json!({
            "score": self.score,
            "snippet": self.snippet,
            "path": self.path,
            "line": self.line,
            "entry_id": self.entry_id,
            "tier": self.tier,
            "scope": self.scope,
            "memory_kind": self.metadata.get("memory_kind").cloned().unwrap_or(Value::Null),
            "created_at": self.created_at,
            "metadata": self.metadata,
        })
    }
}

pub fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}
pub fn utc_date() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

/// Process-shared registry of workspace MCP configs activated via `/portal/v1/workspace/apply`.
/// Only configs present here are visible to `/v1/chat` (matching Python `_workspace_mcp_clients`).
#[derive(Default)]
pub struct AppliedMcpRegistry {
    inner: std::sync::RwLock<std::collections::HashMap<String, Value>>,
}

impl AppliedMcpRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, tenant_id: &str, workspace_id: &str) -> Option<Value> {
        self.inner
            .read()
            .ok()
            .and_then(|m| m.get(&format!("{tenant_id}\u{1f}{workspace_id}")).cloned())
    }

    pub fn set(&self, tenant_id: &str, workspace_id: &str, full_config_snapshot: Value) {
        if let Ok(mut m) = self.inner.write() {
            m.insert(
                format!("{tenant_id}\u{1f}{workspace_id}"),
                full_config_snapshot,
            );
        }
    }

    pub fn remove(&self, tenant_id: &str, workspace_id: &str) {
        if let Ok(mut m) = self.inner.write() {
            m.remove(&format!("{tenant_id}\u{1f}{workspace_id}"));
        }
    }

    pub fn contains_key(&self, tenant_id: &str, workspace_id: &str) -> bool {
        self.inner
            .read()
            .ok()
            .map(|m| m.contains_key(&format!("{tenant_id}\u{1f}{workspace_id}")))
            .unwrap_or(false)
    }
}

/// First non-empty trimmed env value among `keys` (Python `os.getenv(a) or os.getenv(b)` semantics).
pub fn first_non_empty_env(keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|k| std::env::var(k).ok())
        .map(|v| v.trim().to_string())
        .find(|v| !v.is_empty())
}

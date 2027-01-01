use async_trait::async_trait;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{path::PathBuf, sync::Arc};

use crate::{
    crypto::{decrypt_secret_value, encrypt_secret_string},
    error::{StoreError, StoreResult},
    now_ts_s,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolPolicy {
    #[serde(default)]
    pub allowlist: Vec<String>,
    #[serde(default)]
    pub denylist: Vec<String>,
    #[serde(default = "default_overrides_object")]
    pub overrides: Map<String, Value>,
}

fn default_overrides_object() -> Map<String, Value> {
    Map::new()
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self {
            allowlist: Vec::new(),
            denylist: Vec::new(),
            overrides: Map::new(),
        }
    }
}

impl ToolPolicy {
    pub fn is_enabled(&self, tool_name: &str) -> bool {
        if let Some(v) = self.overrides.get(tool_name) {
            return v.as_bool().unwrap_or(false);
        }
        if !self.allowlist.is_empty() && !self.allowlist.iter().any(|t| t == tool_name) {
            return false;
        }
        !self.denylist.iter().any(|t| t == tool_name)
    }
}

#[async_trait]
pub trait ConfigStore: Send + Sync {
    async fn load(&self) -> StoreResult<Value>;
    async fn save(&self, cfg: Value) -> StoreResult<()>;
    async fn update(&self, updater: Box<dyn FnOnce(&mut Value) + Send>) -> StoreResult<Value>;

    async fn get_tool_policy(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> StoreResult<ToolPolicy> {
        let cfg = self.load().await?;
        Ok(tool_policy_in_config(&cfg, tenant_id, workspace_id))
    }

    async fn set_tool_policy(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        policy: &ToolPolicy,
    ) -> StoreResult<()> {
        let t = tenant_id.to_string();
        let w = workspace_id.to_string();
        let policy_val = serde_json::to_value(policy)?;
        self.update(Box::new(move |cfg| {
            ensure_object_path(cfg, &["workspace_tool_policies", &t, &w]);
            ensure_workspace_record_value(cfg, &t, &w);
            if let Some(slot) = cfg
                .get_mut("workspace_tool_policies")
                .and_then(|v| v.get_mut(&t))
                .and_then(|v| v.get_mut(&w))
            {
                *slot = policy_val;
            }
        }))
        .await?;
        Ok(())
    }
}

fn ensure_object_path(root: &mut Value, path: &[&str]) {
    if !root.is_object() {
        *root = json!({});
    }
    let mut cur = root;
    for key in &path[..path.len().saturating_sub(1)] {
        let obj = cur.as_object_mut().expect("object ensured");
        cur = obj.entry((*key).to_string()).or_insert_with(|| json!({}));
        if !cur.is_object() {
            *cur = json!({});
        }
    }
    if let Some(last) = path.last() {
        let obj = cur.as_object_mut().expect("object ensured");
        let entry = obj.entry((*last).to_string()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
    }
}

/// Python `_ensure_workspace_record` on raw JSON config.
pub fn ensure_workspace_record_value(
    cfg: &mut Value,
    tenant_id: &str,
    workspace_id: &str,
) -> Map<String, Value> {
    if !cfg.is_object() {
        *cfg = json!({});
    }
    let now = crate::iso_from_ts(crate::now_ts_s());
    let default_name = if workspace_id == "ws_default" {
        "Default Workspace".to_string()
    } else {
        format!("Workspace {workspace_id}")
    };
    let root = cfg.as_object_mut().expect("object");
    let workspaces = root
        .entry("workspaces".to_string())
        .or_insert_with(|| json!({}));
    if !workspaces.is_object() {
        *workspaces = json!({});
    }
    let tmap = workspaces
        .as_object_mut()
        .expect("object")
        .entry(tenant_id.to_string())
        .or_insert_with(|| json!({}));
    if !tmap.is_object() {
        *tmap = json!({});
    }
    let existing = tmap
        .get(workspace_id)
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    let name = existing
        .get("name")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .cloned()
        .unwrap_or_else(|| json!(default_name));
    let owner = existing
        .get("owner")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .cloned()
        .unwrap_or_else(|| json!(tenant_id));
    let created_at = existing
        .get("created_at")
        .filter(|v| !v.is_null() && v.as_str() != Some(""))
        .cloned()
        .unwrap_or_else(|| json!(now));
    let mut rec = Map::new();
    rec.insert("id".into(), json!(workspace_id));
    rec.insert("name".into(), name);
    rec.insert("owner".into(), owner);
    rec.insert("created_at".into(), created_at);
    rec.insert("status".into(), json!("active"));
    tmap.as_object_mut()
        .expect("tmap object")
        .insert(workspace_id.to_string(), Value::Object(rec.clone()));
    rec
}

pub fn save_workspace_members_value(
    cfg: &mut Value,
    tenant_id: &str,
    workspace_id: &str,
    members: Vec<Value>,
) {
    ensure_workspace_record_value(cfg, tenant_id, workspace_id);
    ensure_object_path(cfg, &["workspace_members", tenant_id, workspace_id]);
    let wm = cfg
        .get_mut("workspace_members")
        .and_then(|v| v.as_object_mut())
        .expect("workspace_members");
    if wm.get(tenant_id).map(|v| v.is_array()).unwrap_or(false) {
        let existing = wm.get(tenant_id).cloned().unwrap_or_else(|| json!([]));
        wm.insert(tenant_id.to_string(), json!({"default": existing}));
    }
    let tmap = wm
        .get_mut(tenant_id)
        .and_then(|v| v.as_object_mut())
        .expect("tenant members object");
    tmap.insert(workspace_id.to_string(), Value::Array(members));
}

pub fn workspace_members_value(
    cfg: &Value,
    tenant_id: &str,
    workspace_id: Option<&str>,
) -> Vec<Value> {
    crate::workspace_members_for_tenant(cfg, tenant_id, workspace_id)
}

pub fn tool_policy_in_config(cfg: &Value, tenant_id: &str, workspace_id: &str) -> ToolPolicy {
    let raw = cfg
        .get("workspace_tool_policies")
        .and_then(|v| v.get(tenant_id))
        .and_then(|v| v.get(workspace_id));
    match raw {
        Some(v) => serde_json::from_value(v.clone()).unwrap_or_default(),
        None => ToolPolicy::default(),
    }
}

#[derive(Clone)]
pub struct FileConfigStore {
    path: Arc<PathBuf>,
    secrets_key: Arc<[u8; 32]>,
    lock: Arc<Mutex<()>>,
}

impl FileConfigStore {
    pub fn new(path: impl Into<PathBuf>, secrets_key: [u8; 32]) -> StoreResult<Self> {
        let path = path.into();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| StoreError::Backend(format!("create config dir: {e}")))?;
        }
        Ok(Self {
            path: Arc::new(path),
            secrets_key: Arc::new(secrets_key),
            lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn from_env(path: Option<PathBuf>, is_production: bool) -> StoreResult<Self> {
        let cfg_path = path.unwrap_or_else(|| {
            std::env::var("PORTAL_CONFIG_PATH")
                .ok()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".runtime/portal_config.json"))
        });
        Self::new(
            cfg_path,
            crate::crypto::secrets_key_from_env(is_production)?,
        )
    }

    pub fn path(&self) -> &std::path::Path {
        self.path.as_ref()
    }

    pub fn secrets_key(&self) -> [u8; 32] {
        *self.secrets_key
    }

    pub async fn get_secret_map(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        include_values: bool,
    ) -> StoreResult<Map<String, Value>> {
        let cfg = self.load().await?;
        let stored = cfg
            .get("tenant_workspace_mcp_secrets")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .and_then(|v| v.as_object())
            .cloned()
            .unwrap_or_default();
        let mut out = Map::new();
        for (k, v) in stored {
            if include_values {
                out.insert(
                    k,
                    Value::String(decrypt_secret_value(&v, &self.secrets_key)),
                );
            } else {
                out.insert(k, Value::Bool(true));
            }
        }
        Ok(out)
    }

    pub async fn put_secret_values(
        &self,
        tenant_id: &str,
        workspace_id: &str,
        values: &Map<String, Value>,
        clear: &[String],
    ) -> StoreResult<()> {
        let t = tenant_id.to_string();
        let w = workspace_id.to_string();
        let vals = values.clone();
        let clear_list = clear.to_vec();
        let key = *self.secrets_key;
        let mut encrypted = Map::new();
        for (k, v) in &vals {
            if let Some(s) = v.as_str() {
                encrypted.insert(k.clone(), encrypt_secret_string(s, &key));
            }
        }
        self.update(Box::new(move |cfg| {
            ensure_object_path(cfg, &["tenant_workspace_mcp_secrets", &t, &w]);
            ensure_workspace_record_value(cfg, &t, &w);
            let slot = cfg["tenant_workspace_mcp_secrets"][&t][&w]
                .as_object_mut()
                .expect("secret map");
            for name in clear_list {
                slot.remove(&name);
            }
            for (k, v) in encrypted {
                slot.insert(k, v);
            }
            if slot.is_empty() {
                if let Some(tmap) = cfg
                    .get_mut("tenant_workspace_mcp_secrets")
                    .and_then(|v| v.get_mut(&t))
                    .and_then(|v| v.as_object_mut())
                {
                    tmap.remove(&w);
                }
            }
        }))
        .await?;
        let _ = now_ts_s();
        Ok(())
    }

    pub async fn get_workspace_config(
        &self,
        tenant_id: &str,
        workspace_id: &str,
    ) -> StoreResult<Value> {
        let cfg = self.load().await?;
        let prompt = cfg
            .get("tenant_workspace_system_prompts")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let mcp = cfg
            .get("tenant_workspace_mcp")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .cloned()
            .unwrap_or_else(|| json!({}));
        Ok(json!({
            "system_prompt": prompt,
            "mcp": mcp,
        }))
    }
}

#[async_trait]
impl ConfigStore for FileConfigStore {
    async fn load(&self) -> StoreResult<Value> {
        let _guard = self.lock.lock();
        let text = match std::fs::read_to_string(self.path.as_ref()) {
            Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({}))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(e) => Err(StoreError::Backend(format!("read portal config: {e}"))),
        };
        text
    }

    async fn save(&self, cfg: Value) -> StoreResult<()> {
        let _guard = self.lock.lock();
        let _flock = FlockGuard::acquire(&self.path, true)?;
        write_atomic(&self.path, &cfg)
    }

    async fn update(&self, updater: Box<dyn FnOnce(&mut Value) + Send>) -> StoreResult<Value> {
        let _guard = self.lock.lock();
        let _flock = FlockGuard::acquire(&self.path, true)?;
        let mut cfg = match std::fs::read_to_string(self.path.as_ref()) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| json!({})),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => json!({}),
            Err(e) => return Err(StoreError::Backend(format!("read portal config: {e}"))),
        };
        updater(&mut cfg);
        write_atomic(&self.path, &cfg)?;
        Ok(cfg)
    }
}

struct FlockGuard {
    file: Option<std::fs::File>,
}

#[cfg(unix)]
impl FlockGuard {
    fn acquire(path: &std::path::Path, exclusive: bool) -> StoreResult<Self> {
        use std::os::unix::io::AsRawFd;
        let parent = path.parent().unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(parent)
            .map_err(|e| StoreError::Backend(format!("create config dir: {e}")))?;
        let mut name = path
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_else(|| "portal_config.json".into());
        name.push(".lock");
        let lock_path = parent.join(name);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| StoreError::Backend(format!("open config lock: {e}")))?;
        let op: i32 = if exclusive { 2 } else { 1 };
        let rc = unsafe { flock(file.as_raw_fd(), op) };
        if rc != 0 {
            return Err(StoreError::Backend("flock failed".into()));
        }
        Ok(Self { file: Some(file) })
    }
}

#[cfg(unix)]
impl Drop for FlockGuard {
    fn drop(&mut self) {
        use std::os::unix::io::AsRawFd;
        if let Some(ref f) = self.file {
            unsafe { flock(f.as_raw_fd(), 8) };
        }
    }
}

#[cfg(not(unix))]
impl FlockGuard {
    fn acquire(_path: &std::path::Path, _exclusive: bool) -> StoreResult<Self> {
        Ok(Self { file: None })
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn flock(fd: std::os::unix::io::RawFd, operation: i32) -> i32;
}

fn write_atomic(path: &std::path::Path, cfg: &Value) -> StoreResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| StoreError::Backend(format!("create config dir: {e}")))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let body = serde_json::to_string_pretty(cfg)
        .map_err(|e| StoreError::Backend(format!("serialize portal config: {e}")))?;
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| StoreError::Backend(format!("create portal config tmp: {e}")))?;
        f.write_all(format!("{body}\n").as_bytes())
            .map_err(|e| StoreError::Backend(format!("write portal config tmp: {e}")))?;
        let _ = f.sync_all();
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        StoreError::Backend(format!("rename portal config: {e}"))
    })
}

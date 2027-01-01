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
    #[serde(default)]
    pub overrides: Map<String, Value>,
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
    for key in path {
        let obj = cur.as_object_mut().expect("object ensured");
        cur = obj.entry((*key).to_string()).or_insert_with(|| json!({}));
        if !cur.is_object() {
            *cur = json!({});
        }
    }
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
            let slot = cfg["tenant_workspace_mcp_secrets"][&t][&w]
                .as_object_mut()
                .expect("secret map");
            for name in clear_list {
                slot.remove(&name);
            }
            for (k, v) in encrypted {
                slot.insert(k, v);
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
        match std::fs::read_to_string(self.path.as_ref()) {
            Ok(text) => Ok(serde_json::from_str(&text).unwrap_or_else(|_| json!({}))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(json!({})),
            Err(e) => Err(StoreError::Backend(format!("read portal config: {e}"))),
        }
    }

    async fn save(&self, cfg: Value) -> StoreResult<()> {
        let _guard = self.lock.lock();
        write_atomic(&self.path, &cfg)
    }

    async fn update(&self, updater: Box<dyn FnOnce(&mut Value) + Send>) -> StoreResult<Value> {
        let _guard = self.lock.lock();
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

fn write_atomic(path: &std::path::Path, cfg: &Value) -> StoreResult<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| StoreError::Backend(format!("create config dir: {e}")))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4().simple()));
    let body = serde_json::to_string_pretty(cfg)
        .map_err(|e| StoreError::Backend(format!("serialize portal config: {e}")))?;
    std::fs::write(&tmp, format!("{body}\n"))
        .map_err(|e| StoreError::Backend(format!("write portal config tmp: {e}")))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        StoreError::Backend(format!("rename portal config: {e}"))
    })
}

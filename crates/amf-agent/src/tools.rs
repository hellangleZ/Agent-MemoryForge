use async_trait::async_trait;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::{collections::BTreeMap, sync::Arc};

type RegisteredTool = (ToolDefinition, Arc<dyn ToolHandler>);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub input_schema: Map<String, Value>,
    #[serde(default)]
    pub namespace: String,
}

#[async_trait]
pub trait ToolHandler: Send + Sync {
    async fn call(&self, args: Value) -> anyhow::Result<Value>;
}

pub struct ToolRegistry {
    tools: RwLock<BTreeMap<String, RegisteredTool>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self {
            tools: RwLock::new(BTreeMap::new()),
        }
    }

    pub fn register(&self, def: ToolDefinition, handler: Arc<dyn ToolHandler>) {
        self.tools.write().insert(def.name.clone(), (def, handler));
    }

    pub fn get(&self, name: &str) -> Option<(ToolDefinition, Arc<dyn ToolHandler>)> {
        self.tools.read().get(name).cloned()
    }

    pub fn list(&self) -> Vec<ToolDefinition> {
        self.tools.read().values().map(|(d, _)| d.clone()).collect()
    }

    pub fn filter_by_policy(&self, policy: &amf_store::ToolPolicy) -> Vec<ToolDefinition> {
        self.list()
            .into_iter()
            .filter(|d| policy.is_enabled(&d.name))
            .collect()
    }
}

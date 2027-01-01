use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentDefinition {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub spec: String,
    pub system_prompt: String,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub custom: bool,
    #[serde(default)]
    pub workspace_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredAgent {
    pub key: String,
    pub spec: String,
}

pub fn builtin_agent_definitions() -> BTreeMap<String, AgentDefinition> {
    let mut map = BTreeMap::new();
    map.insert(
        "pm-minimal".into(),
        AgentDefinition {
            id: "pm-minimal".into(),
            name: "pm-minimal".into(),
            description: Some("Minimal demo agent template".into()),
            spec: "agent_runtime.product.templates.minimal_demo:MyBusinessAgent".into(),
            system_prompt: "You are a helpful business agent.".into(),
            tools: Vec::new(),
            custom: false,
            workspace_id: None,
        },
    );
    map.insert(
        "code-assistant".into(),
        AgentDefinition {
            id: "code-assistant".into(),
            name: "code-assistant".into(),
            description: Some("Gateway-runnable code assistant".into()),
            spec: "agent_runtime.product.templates.code_assistant:CodeAssistantDemoAgent".into(),
            system_prompt: "You are an expert software engineering assistant. Help the user write, review, debug, and explain code. Prefer precise, working examples, call out risks and edge cases, and ask clarifying questions when requirements are ambiguous.".into(),
            tools: Vec::new(),
            custom: false,
            workspace_id: None,
        },
    );
    map.insert(
        "code_team".into(),
        AgentDefinition {
            id: "code_team".into(),
            name: "code_team".into(),
            description: Some("Multi-agent coding team template".into()),
            spec: "agent_runtime.product.templates.code_team:CodeTeamAgent".into(),
            system_prompt:
                "You are a multi-agent coding team coordinator. Produce a plan and delegate tasks."
                    .into(),
            tools: Vec::new(),
            custom: false,
            workspace_id: None,
        },
    );
    map
}

pub struct AgentRegistry {
    templates: RwLock<BTreeMap<String, AgentDefinition>>,
}

impl Default for AgentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self {
            templates: RwLock::new(builtin_agent_definitions()),
        }
    }

    /// Python `discover_product_agents()` public DemoAgent map (exact 2 entries).
    pub fn builtin_map(&self) -> BTreeMap<String, DiscoveredAgent> {
        BTreeMap::from([
            (
                "code-assistant".into(),
                DiscoveredAgent {
                    key: "code-assistant".into(),
                    spec: "agent_runtime.product.templates.code_assistant:CodeAssistantDemoAgent"
                        .into(),
                },
            ),
            (
                "pm-minimal".into(),
                DiscoveredAgent {
                    key: "pm-minimal".into(),
                    spec: "agent_runtime.product.templates.minimal_demo:MyBusinessAgent".into(),
                },
            ),
        ])
    }

    pub fn load_portal_config_custom_agents(
        &self,
        cfg: &serde_json::Value,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Vec<AgentDefinition> {
        let mut out = BTreeMap::new();
        for (k, def) in self.templates.read().iter() {
            if k != "code_team" {
                out.insert(k.clone(), def.clone());
            }
        }
        if let Some(custom) = cfg
            .get("custom_agents")
            .and_then(|v| v.get(tenant_id))
            .and_then(|v| v.get(workspace_id))
            .and_then(|v| v.as_object())
        {
            for (id, val) in custom {
                let Some(obj) = val.as_object() else {
                    continue;
                };
                out.insert(
                    id.clone(),
                    AgentDefinition {
                        id: id.clone(),
                        name: obj
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or(id)
                            .to_string(),
                        description: obj
                            .get("description")
                            .and_then(|v| v.as_str())
                            .map(str::to_string),
                        spec: String::new(),
                        system_prompt: obj
                            .get("system_prompt")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        tools: obj
                            .get("tools")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|t| t.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        custom: true,
                        workspace_id: Some(workspace_id.to_string()),
                    },
                );
            }
        }
        out.into_values().collect()
    }

    pub fn resolve(
        &self,
        name_or_spec: &str,
        cfg: &serde_json::Value,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Option<AgentDefinition> {
        self.load_portal_config_custom_agents(cfg, tenant_id, workspace_id)
            .into_iter()
            .find(|d| d.id == name_or_spec)
            .or_else(|| {
                self.templates
                    .read()
                    .values()
                    .find(|d| d.spec == name_or_spec)
                    .cloned()
            })
    }
}

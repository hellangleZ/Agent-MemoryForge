use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;

pub const PM_MINIMAL_SPEC: &str = "agent_runtime.product.templates.minimal_demo:MyBusinessAgent";
pub const PM_MINIMAL_ALIAS_SPEC: &str =
    "agent_runtime.product.templates.minimal_demo:PmMinimalAgent";
pub const CODE_ASSISTANT_SPEC: &str =
    "agent_runtime.product.templates.code_assistant:CodeAssistantDemoAgent";
pub const CODE_ASSISTANT_AGENT_SPEC: &str =
    "agent_runtime.product.templates.code_assistant:CodeAssistantAgent";
pub const CODE_TEAM_SPEC: &str = "agent_runtime.product.templates.code_team:CodeTeamAgent";

pub const PM_MINIMAL_SYSTEM_PROMPT: &str = "You are a helpful business agent.";
pub const CODE_ASSISTANT_SYSTEM_PROMPT: &str =
    "You are an expert software engineering assistant. Help the user write, review, debug, and explain code. Prefer precise, working examples, call out risks and edge cases, and ask clarifying questions when requirements are ambiguous.";
pub const CODE_ASSISTANT_SDK_SYSTEM_PROMPT: &str =
    "You are a helpful code assistant. Be concise, propose safe changes, and ask clarifying questions when needed.";
pub const CODE_TEAM_SYSTEM_PROMPT: &str =
    "You are a multi-agent coding team coordinator. Produce a plan and delegate tasks. (Collaboration runtime is not enabled yet.)";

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub memory_config: Map<String, Value>,
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "type")]
    pub agent_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredAgent {
    pub key: String,
    pub spec: String,
}

pub fn builtin_agent_definitions() -> BTreeMap<String, AgentDefinition> {
    BTreeMap::from([
        (
            "code-assistant".into(),
            AgentDefinition {
                id: "code-assistant".into(),
                name: "code-assistant".into(),
                description: Some("Gateway-runnable code assistant".into()),
                spec: CODE_ASSISTANT_SPEC.into(),
                system_prompt: CODE_ASSISTANT_SYSTEM_PROMPT.into(),
                tools: Vec::new(),
                custom: false,
                workspace_id: None,
                model: None,
                memory_config: Map::new(),
                agent_type: Some("demo".into()),
            },
        ),
        (
            "pm-minimal".into(),
            AgentDefinition {
                id: "pm-minimal".into(),
                name: "pm-minimal".into(),
                description: Some("Minimal demo business agent template".into()),
                spec: PM_MINIMAL_SPEC.into(),
                system_prompt: PM_MINIMAL_SYSTEM_PROMPT.into(),
                tools: Vec::new(),
                custom: false,
                workspace_id: None,
                model: None,
                memory_config: Map::new(),
                agent_type: Some("demo".into()),
            },
        ),
    ])
}

pub struct AgentRegistry {
    templates: RwLock<BTreeMap<String, AgentDefinition>>,
    extra_loadable_specs: RwLock<BTreeMap<String, AgentDefinition>>,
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
            extra_loadable_specs: RwLock::new(BTreeMap::new()),
        }
    }

    /// Python `discover_product_agents()` public `DemoAgent` map:
    /// `code-assistant` and `pm-minimal` (minimal_demo also defines `PmMinimalAgent` as an alias,
    /// but `setdefault` preserves `MyBusinessAgent` because alphabetical `My...` < `Pm...`).
    pub fn builtin_map(&self) -> BTreeMap<String, DiscoveredAgent> {
        BTreeMap::from([
            (
                "code-assistant".into(),
                DiscoveredAgent {
                    key: "code-assistant".into(),
                    spec: CODE_ASSISTANT_SPEC.into(),
                },
            ),
            (
                "pm-minimal".into(),
                DiscoveredAgent {
                    key: "pm-minimal".into(),
                    spec: PM_MINIMAL_SPEC.into(),
                },
            ),
        ])
    }

    pub fn register_template(&self, def: AgentDefinition) {
        self.templates.write().insert(def.id.clone(), def);
    }

    /// Register an in-process custom agent spec (`module:ClassName` or alias) that
    /// Rust callers can instantiate via `resolve` without Python dynamic import (M-15).
    pub fn register_custom_product_spec(&self, key_or_spec: &str, def: AgentDefinition) {
        self.templates
            .write()
            .insert(key_or_spec.to_string(), def.clone());
        self.extra_loadable_specs
            .write()
            .insert(key_or_spec.to_string(), def);
    }

    pub fn load_portal_config_custom_agents(
        &self,
        cfg: &Value,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Vec<AgentDefinition> {
        custom_agents_for_tenant(cfg, tenant_id, workspace_id)
            .into_iter()
            .map(|(id, val)| custom_agent_definition(&id, &val, workspace_id))
            .collect()
    }

    pub fn resolve(
        &self,
        name_or_spec: &str,
        cfg: &Value,
        tenant_id: &str,
        workspace_id: &str,
    ) -> Option<AgentDefinition> {
        let custom = custom_agents_for_tenant(cfg, tenant_id, workspace_id)
            .into_iter()
            .find(|(k, _)| k == name_or_spec);
        if let Some((id, val)) = custom {
            return Some(custom_agent_definition(&id, &val, workspace_id));
        }
        if let Some(b) = self.templates.read().get(name_or_spec) {
            return Some(b.clone());
        }
        if let Some(b) = self.extra_loadable_specs.read().get(name_or_spec) {
            return Some(b.clone());
        }
        match name_or_spec {
            PM_MINIMAL_ALIAS_SPEC => Some(AgentDefinition {
                id: "pm-minimal".into(),
                name: "pm-minimal".into(),
                description: None,
                spec: PM_MINIMAL_ALIAS_SPEC.into(),
                system_prompt: PM_MINIMAL_SYSTEM_PROMPT.into(),
                tools: Vec::new(),
                custom: false,
                workspace_id: None,
                model: None,
                memory_config: Map::new(),
                agent_type: Some("demo".into()),
            }),
            CODE_ASSISTANT_AGENT_SPEC => Some(AgentDefinition {
                id: "code-assistant".into(),
                name: "code-assistant".into(),
                description: None,
                spec: CODE_ASSISTANT_AGENT_SPEC.into(),
                system_prompt: CODE_ASSISTANT_SDK_SYSTEM_PROMPT.into(),
                tools: Vec::new(),
                custom: false,
                workspace_id: None,
                model: None,
                memory_config: Map::new(),
                agent_type: Some("sdk".into()),
            }),
            CODE_TEAM_SPEC => Some(AgentDefinition {
                id: "code_team".into(),
                name: "code_team".into(),
                description: Some("Multi-agent coding team template".into()),
                spec: CODE_TEAM_SPEC.into(),
                system_prompt: CODE_TEAM_SYSTEM_PROMPT.into(),
                tools: Vec::new(),
                custom: false,
                workspace_id: None,
                model: None,
                memory_config: Map::new(),
                agent_type: Some("team".into()),
            }),
            _ => None,
        }
    }

    /// Resolves the class `load_product_agent` in Python: key, `module:Class`, or unknown.
    pub fn is_loadable_product_agent(&self, name_or_spec: &str) -> bool {
        if self.builtin_map().contains_key(name_or_spec)
            || matches!(
                name_or_spec,
                PM_MINIMAL_ALIAS_SPEC | CODE_ASSISTANT_SPEC | PM_MINIMAL_SPEC
            )
        {
            return true;
        }
        self.extra_loadable_specs.read().contains_key(name_or_spec)
    }
}

fn custom_agent_definition(id: &str, val: &Value, workspace_id: &str) -> AgentDefinition {
    let obj = val.as_object();
    let get_str = |k: &str| {
        obj.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    let tools = obj
        .and_then(|m| m.get("tools"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|t| t.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    let memory_config = obj
        .and_then(|m| m.get("memory_config"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let ws = obj
        .and_then(|m| m.get("workspace_id"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| Some(workspace_id.to_string()));
    AgentDefinition {
        id: id.to_string(),
        name: get_str("name").unwrap_or_else(|| id.to_string()),
        description: get_str("description"),
        spec: get_str("spec").unwrap_or_default(),
        system_prompt: get_str("system_prompt").unwrap_or_default(),
        tools,
        custom: true,
        workspace_id: ws,
        model: get_str("model"),
        memory_config,
        agent_type: get_str("type"),
    }
}

/// Exact mirror of Python `_custom_agents_for_tenant` + `_get_custom_agent_spec` scoping.
pub fn custom_agents_for_tenant(
    cfg: &Value,
    tenant_id: &str,
    workspace_id: &str,
) -> BTreeMap<String, Value> {
    let mut out = BTreeMap::new();
    let Some(tenant_agents) = cfg
        .get("custom_agents")
        .and_then(Value::as_object)
        .and_then(|m| m.get(tenant_id))
        .and_then(Value::as_object)
    else {
        return out;
    };
    if let Some(by_ws) = tenant_agents.get(workspace_id).and_then(Value::as_object) {
        for (k, v) in by_ws {
            if v.is_object() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    for (k, v) in tenant_agents {
        let Some(obj) = v.as_object() else { continue };
        let has_nested_dict = obj.values().any(Value::is_object) && !obj.contains_key("id");
        if has_nested_dict {
            continue;
        }
        let ws_ok = obj
            .get("workspace_id")
            .and_then(Value::as_str)
            .map(|w| !w.is_empty() && w != workspace_id)
            .map(|bad| !bad)
            .unwrap_or(true);
        if ws_ok {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

pub fn is_custom_agent(
    cfg: &Value,
    tenant_id: &str,
    workspace_id: &str,
    agent_id: &str,
) -> Option<AgentDefinition> {
    let map = custom_agents_for_tenant(cfg, tenant_id, workspace_id);
    let val = map.get(agent_id)?;
    Some(custom_agent_definition(agent_id, val, workspace_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_persona_prompts_match_python_templates_exactly() {
        assert_eq!(
            PM_MINIMAL_SYSTEM_PROMPT,
            "You are a helpful business agent."
        );
        assert_eq!(
            CODE_ASSISTANT_SYSTEM_PROMPT,
            "You are an expert software engineering assistant. Help the user write, review, debug, and explain code. Prefer precise, working examples, call out risks and edge cases, and ask clarifying questions when requirements are ambiguous."
        );
        assert_eq!(
            CODE_ASSISTANT_SDK_SYSTEM_PROMPT,
            "You are a helpful code assistant. Be concise, propose safe changes, and ask clarifying questions when needed."
        );
        let map = builtin_agent_definitions();
        assert_eq!(
            map["code-assistant"].system_prompt,
            CODE_ASSISTANT_SYSTEM_PROMPT
        );
        assert_eq!(map["pm-minimal"].system_prompt, PM_MINIMAL_SYSTEM_PROMPT);
    }

    #[test]
    fn registry_resolve_builtin_keys_and_aliases() {
        let reg = AgentRegistry::new();
        let cfg = serde_json::json!({});
        for key in ["code-assistant", "pm-minimal"] {
            let def = reg.resolve(key, &cfg, "t", "w").unwrap();
            assert!(!def.custom);
            assert!(!def.system_prompt.trim().is_empty());
            assert!(reg.is_loadable_product_agent(key));
        }
        let alias = reg.resolve(PM_MINIMAL_ALIAS_SPEC, &cfg, "t", "w").unwrap();
        assert_eq!(alias.system_prompt, PM_MINIMAL_SYSTEM_PROMPT);
        let sdk = reg
            .resolve(CODE_ASSISTANT_AGENT_SPEC, &cfg, "t", "w")
            .unwrap();
        assert_eq!(sdk.system_prompt, CODE_ASSISTANT_SDK_SYSTEM_PROMPT);
    }
}

#[cfg(test)]
mod custom_spec_tests {
    use super::*;

    #[test]
    fn host_registered_custom_product_spec_is_resolvable_and_loadable() {
        let reg = AgentRegistry::new();
        let spec = "my_crate.agents:CustomSupportAgent";
        assert!(!reg.is_loadable_product_agent(spec));
        reg.register_custom_product_spec(
            spec,
            AgentDefinition {
                id: "custom-support".into(),
                name: "custom-support".into(),
                description: None,
                spec: spec.into(),
                system_prompt: "Custom support persona".into(),
                tools: vec![],
                custom: false,
                workspace_id: None,
                model: None,
                memory_config: Map::new(),
                agent_type: Some("demo".into()),
            },
        );
        assert!(reg.is_loadable_product_agent(spec));
        let resolved = reg
            .resolve(spec, &serde_json::json!({}), "t1", "w1")
            .unwrap();
        assert_eq!(resolved.system_prompt, "Custom support persona");
    }
}

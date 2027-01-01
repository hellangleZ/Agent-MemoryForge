use async_trait::async_trait;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub type ToolFuture = std::pin::Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>;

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

impl ToolDefinition {
    pub fn parameters(&self) -> Value {
        if self.input_schema.is_empty() {
            serde_json::json!({"type": "object", "properties": {}})
        } else {
            Value::Object(self.input_schema.clone())
        }
    }

    pub fn to_responses_tool(&self) -> Value {
        serde_json::json!({
            "type": "function",
            "name": self.name,
            "description": self.description,
            "parameters": self.parameters(),
        })
    }
}

#[async_trait]
pub trait ToolHandler: Send + Sync {
    async fn call(&self, args: Value) -> anyhow::Result<Value>;
}

pub struct ClosureToolHandler {
    f: Arc<dyn Fn(Value) -> ToolFuture + Send + Sync>,
}

impl ClosureToolHandler {
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        Self {
            f: Arc::new(move |args| Box::pin(f(args))),
        }
    }
}

#[async_trait]
impl ToolHandler for ClosureToolHandler {
    async fn call(&self, args: Value) -> anyhow::Result<Value> {
        (self.f)(args).await
    }
}

struct CircuitState {
    consecutive_failures: u32,
    opened_at: Option<Instant>,
}

pub struct ToolRegistry {
    tools: RwLock<BTreeMap<String, RegisteredTool>>,
    breakers: Mutex<HashMap<String, CircuitState>>,
    timeout_s: f64,
    breaker_threshold: u32,
    breaker_cooldown_s: f64,
}

type RegisteredTool = (ToolDefinition, Arc<dyn ToolHandler>);

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl Clone for ToolRegistry {
    fn clone(&self) -> Self {
        Self {
            tools: RwLock::new(self.tools.read().clone()),
            breakers: Mutex::new(HashMap::new()),
            timeout_s: self.timeout_s,
            breaker_threshold: self.breaker_threshold,
            breaker_cooldown_s: self.breaker_cooldown_s,
        }
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        let timeout_s = std::env::var("AGENT_TOOL_TIMEOUT_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30.0);
        let breaker_threshold = std::env::var("AGENT_TOOL_CIRCUIT_BREAKER_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);
        let breaker_cooldown_s = std::env::var("AGENT_TOOL_CIRCUIT_BREAKER_COOLDOWN_S")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(30.0);
        Self {
            tools: RwLock::new(BTreeMap::new()),
            breakers: Mutex::new(HashMap::new()),
            timeout_s,
            breaker_threshold,
            breaker_cooldown_s,
        }
    }

    pub fn register(&self, def: ToolDefinition, handler: Arc<dyn ToolHandler>) {
        self.tools.write().insert(def.name.clone(), (def, handler));
    }

    pub fn register_fn<F, Fut>(
        &self,
        name: &str,
        category: &str,
        description: &str,
        input_schema: Value,
        f: F,
    ) where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<Value>> + Send + 'static,
    {
        let def = ToolDefinition {
            name: name.to_string(),
            description: description.to_string(),
            input_schema: input_schema.as_object().cloned().unwrap_or_default(),
            namespace: category.to_string(),
        };
        self.register(def, Arc::new(ClosureToolHandler::new(f)));
    }

    pub fn get(&self, name: &str) -> Option<(ToolDefinition, Arc<dyn ToolHandler>)> {
        self.tools.read().get(name).cloned()
    }

    pub fn get_handler(&self, name: &str) -> Option<Arc<dyn ToolHandler>> {
        self.tools.read().get(name).map(|(_, h)| h.clone())
    }

    pub fn get_schema(&self, name: &str) -> Option<Value> {
        self.tools.read().get(name).map(|(d, _)| {
            let mut m = d.input_schema.clone();
            m.insert("name".into(), Value::String(d.name.clone()));
            m.insert("description".into(), Value::String(d.description.clone()));
            Value::Object(m)
        })
    }

    pub fn list(&self) -> Vec<ToolDefinition> {
        self.tools.read().values().map(|(d, _)| d.clone()).collect()
    }

    pub fn list_tools(&self, category: Option<&str>) -> Vec<Value> {
        self.tools
            .read()
            .values()
            .filter(|(d, _)| category.map(|c| d.namespace == c).unwrap_or(true))
            .map(|(d, _)| {
                let mut m = d.input_schema.clone();
                m.insert("name".into(), Value::String(d.name.clone()));
                m.insert("description".into(), Value::String(d.description.clone()));
                Value::Object(m)
            })
            .collect()
    }

    pub fn filter_by_policy(&self, policy: &amf_store::ToolPolicy) -> Vec<ToolDefinition> {
        self.list()
            .into_iter()
            .filter(|d| policy.is_enabled(&d.name))
            .collect()
    }

    pub fn filter_names_by_policy(
        &self,
        policy: &amf_store::ToolPolicy,
        extra_allowlist: Option<&[String]>,
    ) -> Vec<ToolDefinition> {
        self.list()
            .into_iter()
            .filter(|d| tool_policy_allows(&d.name, policy, extra_allowlist))
            .collect()
    }

    pub async fn execute(&self, name: &str, args: Value) -> anyhow::Result<Value> {
        self.execute_with_timeout(name, args, self.timeout_s).await
    }

    pub async fn execute_with_timeout(
        &self,
        name: &str,
        args: Value,
        timeout_s: f64,
    ) -> anyhow::Result<Value> {
        self.check_circuit(name)?;
        let handler = self
            .get_handler(name)
            .ok_or_else(|| anyhow::anyhow!("Tool not found: {name}"))?;
        let dur = Duration::from_secs_f64(if timeout_s > 0.0 {
            timeout_s
        } else {
            self.timeout_s
        });
        let res = tokio::time::timeout(dur, handler.call(args)).await;
        match res {
            Ok(Ok(v)) => {
                self.record_result(name, true);
                Ok(v)
            }
            Ok(Err(e)) => {
                self.record_result(name, false);
                Err(anyhow::anyhow!("Tool execution failed: {name}: {e}"))
            }
            Err(_) => {
                self.record_result(name, false);
                Err(anyhow::anyhow!(
                    "Tool timed out after {}s: {name}",
                    dur.as_secs_f64()
                ))
            }
        }
    }

    fn check_circuit(&self, name: &str) -> anyhow::Result<()> {
        let mut guard = self.breakers.lock();
        let state = guard.entry(name.to_string()).or_insert(CircuitState {
            consecutive_failures: 0,
            opened_at: None,
        });
        if let Some(opened) = state.opened_at {
            if opened.elapsed().as_secs_f64() < self.breaker_cooldown_s {
                return Err(anyhow::anyhow!(
                    "Circuit breaker open for tool {name}: too many recent failures"
                ));
            }
            state.opened_at = None;
            state.consecutive_failures = 0;
        }
        Ok(())
    }

    fn record_result(&self, name: &str, ok: bool) {
        if self.breaker_threshold == 0 {
            return;
        }
        let mut guard = self.breakers.lock();
        let state = guard.entry(name.to_string()).or_insert(CircuitState {
            consecutive_failures: 0,
            opened_at: None,
        });
        if ok {
            state.consecutive_failures = 0;
            state.opened_at = None;
        } else {
            state.consecutive_failures += 1;
            if state.consecutive_failures >= self.breaker_threshold {
                state.opened_at = Some(Instant::now());
            }
        }
    }
}

pub fn tool_policy_allows(
    name: &str,
    policy: &amf_store::ToolPolicy,
    extra_allowlist: Option<&[String]>,
) -> bool {
    if let Some(over) = policy.overrides.get(name).and_then(Value::as_bool) {
        return over;
    }
    let allow: Vec<&str> = policy
        .allowlist
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let deny: Vec<&str> = policy
        .denylist
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let effective_allow: Vec<&str> = match extra_allowlist {
        Some(extra) if !extra.is_empty() => {
            let extra_clean: Vec<&str> = extra
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            if allow.is_empty() {
                extra_clean
            } else {
                allow
                    .into_iter()
                    .filter(|a| extra_clean.contains(a))
                    .collect()
            }
        }
        _ => allow,
    };
    if !effective_allow.is_empty() && !effective_allow.contains(&name) {
        return false;
    }
    !deny.contains(&name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn registry_init_and_register_tool() {
        let registry = ToolRegistry::new();
        assert_eq!(registry.list().len(), 0);
        registry.register_fn("dummy", "general", "Dummy function", json!({}), |_| async {
            Ok(Value::String("test".into()))
        });
        assert!(registry.get("dummy").is_some());
        assert!(registry.get_handler("dummy").is_some());
        assert!(registry.get("nonexistent").is_none());
        assert_eq!(registry.get_schema("dummy").unwrap()["name"], "dummy");
    }

    #[test]
    fn register_with_category_and_list_tools_filtered() {
        let registry = ToolRegistry::new();
        registry.register_fn("tool1", "cat1", "", json!({}), |_| async {
            Ok(json!(null))
        });
        registry.register_fn("tool2", "cat2", "", json!({}), |_| async {
            Ok(json!(null))
        });
        registry.register_fn("tool3", "cat1", "", json!({}), |_| async {
            Ok(json!(null))
        });

        assert_eq!(registry.list_tools(None).len(), 3);
        assert_eq!(registry.list_tools(Some("cat1")).len(), 2);
        assert_eq!(registry.list_tools(Some("cat2")).len(), 1);
        assert_eq!(registry.list_tools(Some("missing")).len(), 0);
        // namespace (category) preserved in ToolDefinition
        assert_eq!(registry.get("tool2").unwrap().0.namespace, "cat2");
    }

    #[tokio::test]
    async fn get_handler_executes_and_duplicate_register_overwrites() {
        let registry = ToolRegistry::new();
        registry.register_fn("add", "test", "", json!({}), |args| async move {
            let x = args["x"].as_i64().unwrap_or(0);
            let y = args["y"].as_i64().unwrap_or(0);
            Ok(json!(x + y))
        });
        let h = registry.get_handler("add").unwrap();
        assert_eq!(h.call(json!({"x": 1, "y": 2})).await.unwrap(), json!(3));
        assert_eq!(
            registry
                .execute("add", json!({"x": 5, "y": 7}))
                .await
                .unwrap(),
            json!(12)
        );

        registry.register_fn("add", "other", "replaced", json!({}), |_| async {
            Ok(json!("second"))
        });
        assert_eq!(registry.list().len(), 1);
        assert_eq!(registry.get("add").unwrap().0.namespace, "other");
        assert_eq!(
            registry.execute("add", json!({})).await.unwrap(),
            json!("second")
        );
    }

    #[tokio::test]
    async fn execute_nonexistent_and_failing_tool_error() {
        let registry = ToolRegistry::new();
        let missing = registry
            .execute("nonexistent", json!({}))
            .await
            .unwrap_err();
        assert!(missing.to_string().contains("Tool not found: nonexistent"));

        registry.register_fn("error", "test", "", json!({}), |_| async {
            anyhow::bail!("Test error")
        });
        let err = registry.execute("error", json!({})).await.unwrap_err();
        assert!(err.to_string().contains("Tool execution failed: error"));
    }
}

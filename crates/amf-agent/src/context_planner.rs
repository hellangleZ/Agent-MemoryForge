//! LLM Context Planner (`memory_runtime/context_planner.py`, `context_planner_settings.py`,
//! `openai_like_llm.py`).
//!
//! Self-contained in `amf-agent` (never calls TypeSafe `/v1/systemone` or A102 `/decide`).

use serde_json::{json, Map, Value};
use std::time::Duration;

pub const PLANNER_SYSTEM_PROMPT: &str = "You are a context planning module for a long-running agent.\n\nGoal: decide what memories to retrieve and how to assemble a compact context.\n\nReturn STRICT JSON only (no markdown, no code fences) with schema:\n{\n  \"include\": {\n    \"preferences\": {\"enabled\": true, \"keys\": [\"...\"]},\n    \"stm\": {\"enabled\": true, \"last_k\": 15},\n    \"semantic\": {\"enabled\": true, \"top_k\": 5}\n  },\n  \"notes\": \"short rationale\"\n}\n\nRules:\n- Prefer fewer items; avoid token bloat.\n- Use the provided defaults unless there is a clear need to change.\n";

#[derive(Debug, Clone, PartialEq)]
pub struct ContextPlannerSettings {
    pub enabled: bool,
    pub provider: String,
    pub model: String,
    pub temperature: f64,
    pub max_output_tokens: i64,
    pub openai_api_key: Option<String>,
    pub openai_base_url: Option<String>,
    pub api_style: String,
    pub azure_api_key: Option<String>,
    pub azure_endpoint: Option<String>,
    pub azure_deployment: Option<String>,
    pub azure_api_version: String,
    pub max_attempts: i64,
    pub retry_base_sleep_s: f64,
}

impl Default for ContextPlannerSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "openai-like".into(),
            model: "gpt-4o-mini".into(),
            temperature: 0.1,
            max_output_tokens: 600,
            openai_api_key: None,
            openai_base_url: None,
            api_style: "auto".into(),
            azure_api_key: None,
            azure_endpoint: None,
            azure_deployment: None,
            azure_api_version: "2024-02-15-preview".into(),
            max_attempts: 6,
            retry_base_sleep_s: 0.5,
        }
    }
}

fn env_str_or(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_opt_raw(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

impl ContextPlannerSettings {
    pub fn from_env() -> Self {
        let defaults = Self::default();
        let enabled = std::env::var("CONTEXT_PLANNER_ENABLED")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "1" | "true" | "yes" | "y" | "on"
                )
            })
            .unwrap_or(false);
        let env_i64 = |name: &str, default: i64| -> i64 {
            std::env::var(name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(default)
        };
        let env_f64 = |name: &str, default: f64| -> f64 {
            std::env::var(name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(default)
        };
        let api_style = env_str_or(
            "CONTEXT_PLANNER_OPENAI_API_STYLE",
            &std::env::var("OPENAI_API_STYLE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    std::env::var("LLM_API_STYLE")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or_else(|| defaults.api_style.clone()),
        );
        Self {
            enabled,
            provider: env_str_or("CONTEXT_PLANNER_PROVIDER", &defaults.provider),
            model: env_str_or("CONTEXT_PLANNER_MODEL", &defaults.model),
            temperature: env_f64("CONTEXT_PLANNER_TEMPERATURE", defaults.temperature),
            max_output_tokens: env_i64(
                "CONTEXT_PLANNER_MAX_OUTPUT_TOKENS",
                defaults.max_output_tokens,
            ),
            openai_api_key: env_opt_raw("CONTEXT_PLANNER_OPENAI_API_KEY"),
            openai_base_url: env_opt_raw("CONTEXT_PLANNER_OPENAI_BASE_URL"),
            api_style,
            azure_api_key: env_opt_raw("CONTEXT_PLANNER_AZURE_OPENAI_API_KEY"),
            azure_endpoint: env_opt_raw("CONTEXT_PLANNER_AZURE_OPENAI_ENDPOINT"),
            azure_deployment: env_opt_raw("CONTEXT_PLANNER_AZURE_OPENAI_DEPLOYMENT"),
            azure_api_version: env_str_or(
                "CONTEXT_PLANNER_AZURE_OPENAI_API_VERSION",
                &defaults.azure_api_version,
            ),
            max_attempts: env_i64("CONTEXT_PLANNER_MAX_ATTEMPTS", defaults.max_attempts),
            retry_base_sleep_s: env_f64(
                "CONTEXT_PLANNER_RETRY_BASE_SLEEP_S",
                defaults.retry_base_sleep_s,
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatContextPlan {
    /// Legacy accepted-but-ignored flag. There is no `wm` memory tier; planner
    /// output containing `"wm"` is ignored and this field is always `false`
    /// after planning.
    pub include_wm: bool,
    pub preference_keys: Vec<String>,
    pub stm_last_k: i64,
    pub semantic_top_k: i64,
    pub notes: String,
    pub include_preferences: bool,
}

pub type ContextPlan = ChatContextPlan;

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn py_str_value(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(b) => {
            if *b {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn safe_int(value: Option<&Value>, default: i64) -> i64 {
    let n: Option<i64> = match value {
        Some(Value::Number(num)) => num
            .as_i64()
            .or_else(|| num.as_f64().map(|f| f.trunc() as i64)),
        Some(Value::Bool(b)) => Some(if *b { 1 } else { 0 }),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    };
    match n {
        Some(v) if v > 0 => v,
        _ => default,
    }
}

/// Exact port of `_parse_plan` from `context_planner.py`.
pub fn parse_plan(raw_text: &str, defaults: &ChatContextPlan) -> ChatContextPlan {
    let Ok(data) = serde_json::from_str::<Value>(raw_text.trim()) else {
        return defaults.clone();
    };
    let Some(include) = data.get("include").and_then(Value::as_object) else {
        return defaults.clone();
    };

    // Legacy `"wm"` key in planner JSON is ignored: working memory is not a
    // memory tier (step-mode state lives in conversation metadata).

    let pref = include.get("preferences");
    let mut include_preferences = defaults.include_preferences;
    let mut preference_keys = defaults.preference_keys.clone();
    if let Some(obj) = pref.and_then(Value::as_object) {
        let enabled_is_false = obj.get("enabled") == Some(&Value::Bool(false));
        if !enabled_is_false {
            if include_preferences {
                if let Some(keys) = obj.get("keys").and_then(Value::as_array) {
                    preference_keys = keys
                        .iter()
                        .map(py_str_value)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                }
            }
        } else {
            include_preferences = false;
            preference_keys = Vec::new();
        }
    }

    let stm = include.get("stm");
    let mut stm_last_k = defaults.stm_last_k;
    if defaults.stm_last_k > 0
        && stm
            .and_then(Value::as_object)
            .map(|o| o.get("enabled") != Some(&Value::Bool(false)))
            .unwrap_or(false)
    {
        if let Some(o) = stm.and_then(Value::as_object) {
            stm_last_k = safe_int(o.get("last_k"), defaults.stm_last_k);
        }
    } else if let Some(o) = stm.and_then(Value::as_object) {
        if o.get("enabled") == Some(&Value::Bool(false)) {
            stm_last_k = 0;
        }
    }

    let semantic = include.get("semantic");
    let mut semantic_top_k = defaults.semantic_top_k;
    if defaults.semantic_top_k > 0
        && semantic
            .and_then(Value::as_object)
            .map(|o| o.get("enabled") != Some(&Value::Bool(false)))
            .unwrap_or(false)
    {
        if let Some(o) = semantic.and_then(Value::as_object) {
            semantic_top_k = safe_int(o.get("top_k"), defaults.semantic_top_k);
        }
    } else if let Some(o) = semantic.and_then(Value::as_object) {
        if o.get("enabled") == Some(&Value::Bool(false)) {
            semantic_top_k = 0;
        }
    }

    let notes = match data.get("notes") {
        Some(v) if py_truthy(v) => py_str_value(v),
        _ => String::new(),
    };

    ChatContextPlan {
        include_wm: false,
        preference_keys,
        stm_last_k,
        semantic_top_k,
        notes,
        include_preferences,
    }
}

fn normalize_api_style(value: &str) -> anyhow::Result<String> {
    let s = value.trim().to_ascii_lowercase().replace('_', "-");
    let norm = match s.as_str() {
        "chat-completions" | "chat-completion" | "completions" => "chat",
        "response" | "response-api" | "responses-api" => "responses",
        "chat" => "chat",
        "responses" => "responses",
        "auto" | "" => "auto",
        other => anyhow::bail!(
            "Unsupported OpenAI-compatible API style {other:?}. Use auto, responses, or chat."
        ),
    };
    Ok(norm.to_string())
}

fn extract_response_text(val: &Value) -> String {
    if let Some(t) = val.get("output_text").and_then(Value::as_str) {
        return t.to_string();
    }
    if let Some(msg) = val
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
    {
        if let Some(s) = msg.get("content").and_then(Value::as_str) {
            return s.to_string();
        }
        if let Some(arr) = msg.get("content").and_then(Value::as_array) {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect();
            if !parts.is_empty() {
                return parts.join("");
            }
        }
    }
    if let Some(out) = val.get("output").and_then(Value::as_array) {
        let mut parts: Vec<String> = Vec::new();
        for item in out {
            if let Some(arr) = item.get("content").and_then(Value::as_array) {
                for b in arr {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        parts.push(t.to_string());
                    }
                }
            } else if let Some(t) = item.get("text").and_then(Value::as_str) {
                parts.push(t.to_string());
            }
        }
        if !parts.is_empty() {
            return parts.concat();
        }
    }
    val.to_string()
}

#[derive(Clone)]
pub struct LlmContextPlanner {
    pub settings: ContextPlannerSettings,
    pub http: reqwest::Client,
}

pub type LLMContextPlanner = LlmContextPlanner;

fn warn_missing_creds_once(msg: &str) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::warn!(reason = %msg, "context planner enabled but credentials/config incomplete; using default context plan");
    });
}

fn non_empty_str(s: Option<&String>) -> Option<&str> {
    s.map(String::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

impl LlmContextPlanner {
    pub fn from_env() -> Self {
        Self::with_settings(ContextPlannerSettings::from_env())
    }

    pub fn new(settings: ContextPlannerSettings) -> Self {
        Self::with_settings(settings)
    }

    pub fn with_settings(settings: ContextPlannerSettings) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(1200))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { settings, http }
    }

    fn openai_key(&self) -> Option<String> {
        non_empty_str(self.settings.openai_api_key.as_ref())
            .map(str::to_string)
            .or_else(|| {
                std::env::var("OPENAI_API_KEY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
    }

    fn credentials_present(&self) -> bool {
        let provider = self.settings.provider.trim().to_ascii_lowercase();
        match provider.as_str() {
            "openai" | "openai-like" | "openai_like" => self.openai_key().is_some(),
            "azure" | "azure-openai" | "azure_openai" => {
                non_empty_str(self.settings.azure_api_key.as_ref()).is_some()
                    && non_empty_str(self.settings.azure_endpoint.as_ref()).is_some()
                    && non_empty_str(self.settings.azure_deployment.as_ref()).is_some()
            }
            _ => false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        if !self.settings.enabled {
            return false;
        }
        if !self.credentials_present() {
            warn_missing_creds_once(
                "missing provider credentials for configured CONTEXT_PLANNER_PROVIDER",
            );
            return false;
        }
        true
    }

    pub async fn plan(&self, user_query: &str, defaults: &ChatContextPlan) -> ChatContextPlan {
        if !self.settings.enabled {
            return defaults.clone();
        }
        if !self.credentials_present() {
            warn_missing_creds_once(
                "missing provider credentials for configured CONTEXT_PLANNER_PROVIDER",
            );
            return defaults.clone();
        }
        match self.call_llm(user_query, defaults).await {
            Ok(raw) => parse_plan(&raw, defaults),
            Err(e) => {
                tracing::warn!(error = %e, "context planner failed; using defaults");
                defaults.clone()
            }
        }
    }

    async fn call_llm(
        &self,
        user_query: &str,
        defaults: &ChatContextPlan,
    ) -> anyhow::Result<String> {
        let provider = self.settings.provider.trim().to_ascii_lowercase();
        let payload = json!({
            "user_query": user_query,
            "defaults": {
                "include_preferences": defaults.include_preferences,
                "preference_keys": defaults.preference_keys,
                "stm_last_k": defaults.stm_last_k,
                "semantic_top_k": defaults.semantic_top_k,
            }
        });
        let messages = vec![
            json!({"role": "system", "content": PLANNER_SYSTEM_PROMPT}),
            json!({"role": "user", "content": payload.to_string()}),
        ];

        let is_azure = matches!(provider.as_str(), "azure" | "azure-openai" | "azure_openai");
        let (base_or_endpoint, model_name, api_key, api_version) = if is_azure {
            (
                self.settings
                    .azure_endpoint
                    .as_deref()
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_string(),
                self.settings.azure_deployment.clone().unwrap_or_default(),
                self.settings.azure_api_key.clone().unwrap_or_default(),
                self.settings.azure_api_version.clone(),
            )
        } else {
            let base = non_empty_str(self.settings.openai_base_url.as_ref())
                .map(str::to_string)
                .or_else(|| {
                    std::env::var("OPENAI_BASE_URL")
                        .ok()
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_else(|| "https://api.openai.com/v1".into());
            (
                base.trim_end_matches('/').to_string(),
                self.settings.model.clone(),
                self.openai_key().unwrap_or_default(),
                String::new(),
            )
        };

        let url_for = |is_responses: bool| -> String {
            let sub = if is_responses {
                "responses"
            } else {
                "chat/completions"
            };
            if is_azure {
                format!(
                    "{base_or_endpoint}/openai/deployments/{model_name}/{sub}?api-version={api_version}"
                )
            } else {
                format!("{base_or_endpoint}/{sub}")
            }
        };

        let api_style = normalize_api_style(&self.settings.api_style)?;
        let mut use_responses_api = api_style != "chat";
        let mut allow_temperature = true;
        let max_attempts = self.settings.max_attempts.max(1) as usize;
        let base_sleep = self.settings.retry_base_sleep_s.max(0.0);
        let mut total_slept = 0.0_f64;
        let mut last_err = String::new();

        for attempt in 1..=max_attempts {
            let mut body_map = Map::new();
            body_map.insert("model".into(), json!(model_name));
            if use_responses_api {
                body_map.insert("input".into(), Value::Array(messages.clone()));
                body_map.insert(
                    "max_output_tokens".into(),
                    json!(self.settings.max_output_tokens),
                );
            } else {
                body_map.insert("messages".into(), Value::Array(messages.clone()));
                body_map.insert("max_tokens".into(), json!(self.settings.max_output_tokens));
            }
            if allow_temperature {
                body_map.insert("temperature".into(), json!(self.settings.temperature));
            }
            let body = Value::Object(body_map);
            let url = url_for(use_responses_api);
            let mut req = self
                .http
                .post(&url)
                .header("Content-Type", "application/json");
            if is_azure {
                req = req.header("api-key", &api_key);
            } else {
                req = req.bearer_auth(&api_key);
            }
            let send_res = req.json(&body).send().await;
            match send_res {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    let retry_after = resp
                        .headers()
                        .get("retry-after")
                        .and_then(|v| v.to_str().ok())
                        .and_then(|s| s.trim().parse::<f64>().ok());
                    if (200..300).contains(&status) {
                        let val: Value = resp.json().await?;
                        return Ok(extract_response_text(&val));
                    }
                    let text = resp.text().await.unwrap_or_default();
                    let lower = format!("{} {}", status, text).to_ascii_lowercase();
                    last_err = format!("LLM HTTP {status}: {text}");

                    if allow_temperature
                        && lower.contains("temperature")
                        && (lower.contains("not supported")
                            || lower.contains("unsupported parameter"))
                    {
                        allow_temperature = false;
                        continue;
                    }
                    if api_style == "auto"
                        && use_responses_api
                        && (status == 404
                            || (lower.contains("404")
                                && (lower.contains("not found")
                                    || lower.contains("page not found")
                                    || lower.contains("no route"))))
                    {
                        use_responses_api = false;
                        continue;
                    }
                    let rate_limited = status == 429
                        || lower.contains("429")
                        || lower.contains("too many requests")
                        || lower.contains("rate limit");
                    if rate_limited && attempt < max_attempts {
                        let raw_sleep = match retry_after.filter(|r| *r > 0.0) {
                            Some(ra) => ra,
                            None => (base_sleep * 2_f64.powi((attempt as i32) - 1)).min(20.0),
                        };
                        let budget_left = (60.0 - total_slept).max(0.0);
                        let sleep_s = raw_sleep.min(budget_left);
                        if sleep_s > 0.0 {
                            total_slept += sleep_s;
                            tokio::time::sleep(Duration::from_secs_f64(sleep_s)).await;
                        }
                        continue;
                    }
                    break;
                }
                Err(e) => {
                    last_err = format!("LLM request error: {e}");
                    if attempt < max_attempts {
                        let raw_sleep = (base_sleep * 2_f64.powi((attempt as i32) - 1)).min(20.0);
                        let sleep_s = raw_sleep.min((60.0 - total_slept).max(0.0));
                        if sleep_s > 0.0 {
                            total_slept += sleep_s;
                            tokio::time::sleep(Duration::from_secs_f64(sleep_s)).await;
                        }
                        continue;
                    }
                    break;
                }
            }
        }
        anyhow::bail!("LLM failed after retries: {last_err}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::post, Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::net::TcpListener;

    struct EnvGuard {
        saved: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        fn new(keys: &[&'static str]) -> Self {
            let mut saved = Vec::new();
            for &k in keys {
                saved.push((k, std::env::var(k).ok()));
                std::env::remove_var(k);
            }
            Self { saved }
        }
        fn set(&self, k: &str, v: &str) {
            std::env::set_var(k, v);
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    fn defaults() -> ChatContextPlan {
        ChatContextPlan {
            include_wm: false,
            preference_keys: vec!["a".into()],
            stm_last_k: 15,
            semantic_top_k: 5,
            notes: String::new(),
            include_preferences: true,
        }
    }

    #[test]
    fn context_planner_parse_accepts_strict_json() {
        let raw = "{\"include\":{\"preferences\":{\"enabled\":true,\"keys\":[\"x\",\"y\"]},\"stm\":{\"enabled\":true,\"last_k\":7},\"semantic\":{\"enabled\":true,\"top_k\":3}},\"notes\":\"ok\"}";
        let out = parse_plan(raw, &defaults());
        assert!(!out.include_wm);
        assert!(out.include_preferences);
        assert_eq!(out.preference_keys, vec!["x", "y"]);
        assert_eq!(out.stm_last_k, 7);
        assert_eq!(out.semantic_top_k, 3);
        assert_eq!(out.notes, "ok");
    }

    #[test]
    fn context_planner_parse_fallback_on_garbage() {
        let d = defaults();
        assert_eq!(parse_plan("not json", &d), d);
        assert_eq!(parse_plan("[]", &d), d);
        assert_eq!(parse_plan("{\"foo\": 1}", &d), d);
    }

    #[test]
    fn context_planner_parse_preserves_explicit_preference_opt_out() {
        let mut d = defaults();
        d.preference_keys = vec![];
        let out = parse_plan("{\"include\":{\"preferences\":{\"enabled\":false}}}", &d);
        assert!(!out.include_preferences);
        assert!(out.preference_keys.is_empty());
    }

    #[test]
    fn context_planner_cannot_override_disabled_preference_policy() {
        let mut d = defaults();
        d.preference_keys = vec![];
        d.include_preferences = false;
        let out = parse_plan(
            "{\"include\":{\"preferences\":{\"enabled\":true,\"keys\":[\"secret\"]}}}",
            &d,
        );
        assert!(!out.include_preferences);
        assert!(out.preference_keys.is_empty());
    }

    #[test]
    fn context_planner_cannot_widen_disabled_memory_limits() {
        let mut d = defaults();
        d.preference_keys = vec![];
        d.stm_last_k = 0;
        d.semantic_top_k = 0;
        let out = parse_plan(
            "{\"include\":{\"stm\":{\"enabled\":true,\"last_k\":10},\"semantic\":{\"enabled\":true,\"top_k\":10}}}",
            &d,
        );
        assert_eq!(out.stm_last_k, 0);
        assert_eq!(out.semantic_top_k, 0);
        // Explicit disable also yields 0
        let out2 = parse_plan(
            "{\"include\":{\"stm\":{\"enabled\":false},\"semantic\":{\"enabled\":false}}}",
            &ChatContextPlan {
                stm_last_k: 15,
                semantic_top_k: 5,
                ..d
            },
        );
        assert_eq!(out2.stm_last_k, 0);
        assert_eq!(out2.semantic_top_k, 0);
    }

    #[test]
    fn parse_plan_safe_int_and_is_not_false_semantics() {
        let d = defaults();
        // float 7.9 truncates toward zero; string "8" parses; "8.5" fails -> default
        let out = parse_plan(
            r#"{"include":{"stm":{"last_k":7.9},"semantic":{"last_k":5,"top_k":"8.5"},"preferences":{"enabled":0}}}"#,
            &d,
        );
        assert_eq!(out.stm_last_k, 7);
        assert_eq!(
            out.semantic_top_k, 5,
            "string '8.5' unparseable by int() -> default"
        );
        assert!(
            out.include_preferences,
            "0 is not False in Python `is False` check"
        );
        // Legacy `wm` key in planner JSON is ignored (never enables a memory lane).
        let out2 = parse_plan(r#"{"include":{"wm":true,"semantic":{"top_k":2}}}"#, &d);
        assert!(!out2.include_wm);
        assert_eq!(out2.semantic_top_k, 2);
        let out3 = parse_plan(r#"{"include":{"wm":"yes"}}"#, &d);
        assert!(!out3.include_wm);
        assert!(!PLANNER_SYSTEM_PROMPT.contains("\"wm\""));
    }

    #[test]
    fn settings_from_env_defaults_and_overrides() {
        let _guard = crate::test_env_lock().blocking_lock();
        let env = EnvGuard::new(&[
            "CONTEXT_PLANNER_ENABLED",
            "CONTEXT_PLANNER_PROVIDER",
            "CONTEXT_PLANNER_MODEL",
            "CONTEXT_PLANNER_TEMPERATURE",
            "CONTEXT_PLANNER_MAX_OUTPUT_TOKENS",
            "CONTEXT_PLANNER_MAX_ATTEMPTS",
            "CONTEXT_PLANNER_RETRY_BASE_SLEEP_S",
            "CONTEXT_PLANNER_OPENAI_API_KEY",
            "CONTEXT_PLANNER_OPENAI_BASE_URL",
            "CONTEXT_PLANNER_OPENAI_API_STYLE",
            "OPENAI_API_STYLE",
            "LLM_API_STYLE",
            "CONTEXT_PLANNER_AZURE_OPENAI_API_KEY",
            "CONTEXT_PLANNER_AZURE_OPENAI_ENDPOINT",
            "CONTEXT_PLANNER_AZURE_OPENAI_DEPLOYMENT",
            "CONTEXT_PLANNER_AZURE_OPENAI_API_VERSION",
        ]);
        let s = ContextPlannerSettings::from_env();
        assert!(!s.enabled);
        assert_eq!(s.provider, "openai-like");
        assert_eq!(s.model, "gpt-4o-mini");
        assert!((s.temperature - 0.1).abs() < 1e-9);
        assert_eq!(s.max_output_tokens, 600);
        assert_eq!(s.max_attempts, 6);
        assert!((s.retry_base_sleep_s - 0.5).abs() < 1e-9);
        assert_eq!(s.api_style, "auto");
        assert_eq!(s.azure_api_version, "2024-02-15-preview");

        env.set("CONTEXT_PLANNER_ENABLED", "YES");
        env.set("LLM_API_STYLE", "responses");
        env.set("CONTEXT_PLANNER_MODEL", "  custom-model  ");
        let s2 = ContextPlannerSettings::from_env();
        assert!(s2.enabled);
        assert_eq!(s2.api_style, "responses");
        assert_eq!(s2.model, "custom-model");
        drop(env);
        // cleanup EnvGuard by letting drop restore
    }

    #[tokio::test]
    async fn planner_disabled_makes_zero_http_requests() {
        let _lock = crate::test_env_lock().lock().await;
        let env = EnvGuard::new(&[
            "CONTEXT_PLANNER_ENABLED",
            "CONTEXT_PLANNER_OPENAI_API_KEY",
            "CONTEXT_PLANNER_OPENAI_BASE_URL",
            "CONTEXT_PLANNER_OPENAI_API_STYLE",
            "CONTEXT_PLANNER_MODEL",
        ]);

        let hits = Arc::new(AtomicUsize::new(0));
        let bodies = Arc::new(Mutex::new(Vec::<Value>::new()));
        let app = Router::new()
            .route(
                "/chat/completions",
                post({
                    let hits = hits.clone();
                    let bodies = bodies.clone();
                    move |Json(body): Json<Value>| {
                        let hits = hits.clone();
                        let bodies = bodies.clone();
                        async move {
                            hits.fetch_add(1, Ordering::SeqCst);
                            bodies.lock().unwrap().push(body);
                            Json(json!({
                                "choices": [{"message": {"content": "{\"include\":{\"stm\":{\"enabled\":false}},\"notes\":\"mock\"}"}}]
                            }))
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        env.set("CONTEXT_PLANNER_OPENAI_BASE_URL", &format!("http://{addr}"));
        env.set("CONTEXT_PLANNER_OPENAI_API_KEY", "test-key");
        env.set("CONTEXT_PLANNER_OPENAI_API_STYLE", "chat");
        env.set("CONTEXT_PLANNER_MODEL", "planner-test-model");

        // Unset CONTEXT_PLANNER_ENABLED -> disabled
        let planner = LlmContextPlanner::from_env();
        assert!(!planner.is_enabled());
        let d = defaults();
        let out = planner.plan("anything", &d).await;
        assert_eq!(out, d);
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Explicit "0" / "false" -> disabled
        for falsy in ["0", "false", "no", "off"] {
            env.set("CONTEXT_PLANNER_ENABLED", falsy);
            let p = LlmContextPlanner::from_env();
            assert!(!p.is_enabled());
            assert_eq!(p.plan("anything", &d).await, d);
        }
        assert_eq!(hits.load(Ordering::SeqCst), 0);

        // Now enable with "1" -> calls local mock and parses plan
        env.set("CONTEXT_PLANNER_ENABLED", "1");
        let p2 = LlmContextPlanner::from_env();
        assert!(p2.is_enabled());
        let out2 = p2.plan("turn off stm and wm", &d).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        assert!(!out2.include_wm);
        assert_eq!(out2.stm_last_k, 0);
        assert_eq!(out2.notes, "mock");
        let recorded = bodies.lock().unwrap();
        assert_eq!(recorded[0]["model"], "planner-test-model");
        assert_eq!(recorded[0]["messages"][0]["content"], PLANNER_SYSTEM_PROMPT);
        assert!(recorded[0].get("temperature").is_some());
        drop(env);
    }

    #[tokio::test]
    async fn planner_auto_falls_back_on_404() {
        let _lock = crate::test_env_lock().lock().await;
        let env = EnvGuard::new(&[
            "CONTEXT_PLANNER_ENABLED",
            "CONTEXT_PLANNER_PROVIDER",
            "CONTEXT_PLANNER_OPENAI_API_KEY",
            "CONTEXT_PLANNER_OPENAI_BASE_URL",
            "CONTEXT_PLANNER_OPENAI_API_STYLE",
            "CONTEXT_PLANNER_MAX_ATTEMPTS",
            "CONTEXT_PLANNER_RETRY_BASE_SLEEP_S",
            "OPENAI_BASE_URL",
        ]);
        env.set("CONTEXT_PLANNER_ENABLED", "1");
        env.set("CONTEXT_PLANNER_OPENAI_API_KEY", "k");
        env.set("CONTEXT_PLANNER_OPENAI_API_STYLE", "auto");

        let paths = Arc::new(Mutex::new(Vec::<String>::new()));
        let app = Router::new()
            .route(
                "/responses",
                post({
                    let paths = paths.clone();
                    move |uri: axum::http::Uri| {
                        let paths = paths.clone();
                        async move {
                            paths.lock().unwrap().push(uri.to_string());
                            (axum::http::StatusCode::NOT_FOUND, "not found")
                        }
                    }
                }),
            )
            .route(
                "/chat/completions",
                post({
                    let paths = paths.clone();
                    move |uri: axum::http::Uri, Json(_body): Json<Value>| {
                        let paths = paths.clone();
                        async move {
                            paths.lock().unwrap().push(uri.to_string());
                            Json(json!({"output_text": "{\"include\":{\"semantic\":{\"top_k\":2}}}"}))
                        }
                    }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        env.set("CONTEXT_PLANNER_OPENAI_BASE_URL", &format!("http://{addr}"));
        let planner = LlmContextPlanner::from_env();
        let out = planner.plan("q", &defaults()).await;
        assert_eq!(out.semantic_top_k, 2);
        let p = paths.lock().unwrap();
        assert_eq!(p.len(), 2);
        assert_eq!(p[0], "/responses");
        assert_eq!(p[1], "/chat/completions");
        drop(env);
    }

    #[tokio::test]
    async fn planner_azure_uses_deployment_url_and_api_key_header() {
        use axum::http::HeaderMap;
        let _lock = crate::test_env_lock().lock().await;
        let env = EnvGuard::new(&[
            "CONTEXT_PLANNER_ENABLED",
            "CONTEXT_PLANNER_PROVIDER",
            "CONTEXT_PLANNER_MODEL",
            "CONTEXT_PLANNER_OPENAI_API_KEY",
            "CONTEXT_PLANNER_AZURE_OPENAI_API_KEY",
            "CONTEXT_PLANNER_AZURE_OPENAI_ENDPOINT",
            "CONTEXT_PLANNER_AZURE_OPENAI_DEPLOYMENT",
            "CONTEXT_PLANNER_AZURE_OPENAI_API_VERSION",
            "CONTEXT_PLANNER_OPENAI_API_STYLE",
        ]);
        type SeenReq = (String, Option<String>, Value);
        let seen: Arc<Mutex<Vec<SeenReq>>> = Arc::new(Mutex::new(Vec::new()));
        let app = Router::new().route(
            "/openai/deployments/dep-1/chat/completions",
            post({
                let seen = seen.clone();
                move |uri: axum::http::Uri, headers: HeaderMap, Json(body): Json<Value>| {
                    let seen = seen.clone();
                    async move {
                        let api_key = headers
                            .get("api-key")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_string);
                        seen.lock()
                            .unwrap()
                            .push((uri.to_string(), api_key, body));
                        Json(json!({"choices": [{"message": {"content": "{\"include\":{\"semantic\":{\"enabled\":true}}}"}}]}))
                    }
                }
            })
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        env.set("CONTEXT_PLANNER_ENABLED", "1");
        env.set("CONTEXT_PLANNER_PROVIDER", "azure");
        env.set("CONTEXT_PLANNER_AZURE_OPENAI_API_KEY", "azure-secret");
        env.set(
            "CONTEXT_PLANNER_AZURE_OPENAI_ENDPOINT",
            &format!("http://{addr}/"),
        );
        env.set("CONTEXT_PLANNER_AZURE_OPENAI_DEPLOYMENT", "dep-1");
        env.set("CONTEXT_PLANNER_OPENAI_API_STYLE", "chat");
        let planner = LlmContextPlanner::from_env();
        assert!(planner.is_enabled());
        let out = planner.plan("q", &defaults()).await;
        assert!(!out.include_wm);
        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(
            s[0].0,
            "/openai/deployments/dep-1/chat/completions?api-version=2024-02-15-preview"
        );
        assert_eq!(s[0].1.as_deref(), Some("azure-secret"));
        assert_eq!(s[0].2["model"], "dep-1");
        drop(env);
    }
}

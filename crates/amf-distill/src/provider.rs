use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistillLLMConfig {
    pub provider: String,
    pub model: String,
    pub temperature: f32,
    pub max_output_tokens: u32,
    pub openai_api_key: Option<String>,
    pub openai_base_url: Option<String>,
    pub api_style: String,
    pub azure_api_key: Option<String>,
    pub azure_endpoint: Option<String>,
    pub azure_deployment: Option<String>,
    pub azure_api_version: String,
    pub max_attempts: usize,
    pub retry_base_sleep_s: f64,
    pub timeout_s: f64,
}

impl Default for DistillLLMConfig {
    fn default() -> Self {
        crate::settings::DistillSettings::default().llm_config()
    }
}

#[async_trait]
pub trait DistillProvider: Send + Sync {
    async fn complete(
        &self,
        messages: Vec<serde_json::Map<String, Value>>,
    ) -> anyhow::Result<String>;
}

#[derive(Clone)]
pub struct HttpDistillProvider {
    pub cfg: DistillLLMConfig,
    pub client: reqwest::Client,
}

impl HttpDistillProvider {
    pub fn new(cfg: DistillLLMConfig) -> Self {
        let timeout = Duration::from_secs_f64(cfg.timeout_s.max(1.0));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { cfg, client }
    }
}

#[async_trait]
impl DistillProvider for HttpDistillProvider {
    async fn complete(
        &self,
        messages: Vec<serde_json::Map<String, Value>>,
    ) -> anyhow::Result<String> {
        call_distill_llm(&self.cfg, messages).await
    }
}

pub async fn call_distill_llm(
    cfg: &DistillLLMConfig,
    messages: Vec<serde_json::Map<String, Value>>,
) -> anyhow::Result<String> {
    let provider = cfg.provider.trim().to_ascii_lowercase();
    let is_azure = matches!(provider.as_str(), "azure" | "azure-openai" | "azure_openai");
    let is_openai = matches!(provider.as_str(), "openai" | "openai-like" | "openai_like");
    if !is_azure && !is_openai {
        anyhow::bail!(
            "Unsupported MEMORY_DISTILL_PROVIDER={:?}. Use openai-like or azure.",
            cfg.provider
        );
    }

    let style_raw = cfg.api_style.trim().to_ascii_lowercase().replace('_', "-");
    let api_style = match style_raw.as_str() {
        "" | "auto" => "auto",
        "chat" | "chat-completions" | "chat-completion" | "completions" => "chat",
        "responses" | "response" | "response-api" | "responses-api" => "responses",
        other => anyhow::bail!("Unsupported distill LLM API style {other:?}"),
    };

    let (base_url, api_key, model, azure_qs) = if is_azure {
        let key = cfg.azure_api_key.clone().filter(|s| !s.is_empty());
        let endpoint = cfg.azure_endpoint.clone().filter(|s| !s.is_empty());
        let deployment = cfg.azure_deployment.clone().filter(|s| !s.is_empty());
        let (Some(key), Some(endpoint), Some(model)) = (key, endpoint, deployment) else {
            anyhow::bail!("Azure distill config is incomplete");
        };
        (
            endpoint.trim_end_matches('/').to_string(),
            key,
            model,
            format!(
                "?api-version={}",
                urlencoding_encode(&cfg.azure_api_version)
            ),
        )
    } else {
        let key = cfg
            .openai_api_key
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_default();
        let base = cfg
            .openai_base_url
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        (
            base.trim_end_matches('/').to_string(),
            key,
            cfg.model.clone(),
            String::new(),
        )
    };

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(cfg.timeout_s.max(1.0)))
        .build()?;

    let max_attempts = cfg.max_attempts.max(1);
    let mut use_responses = api_style != "chat";
    let mut allow_temperature = true;
    let mut last_err: Option<anyhow::Error> = None;

    for attempt in 1..=max_attempts {
        let url = if is_azure {
            if use_responses {
                format!("{base_url}/openai/deployments/{model}/responses{azure_qs}")
            } else {
                format!("{base_url}/openai/deployments/{model}/chat/completions{azure_qs}")
            }
        } else if use_responses {
            format!("{base_url}/responses")
        } else {
            format!("{base_url}/chat/completions")
        };
        let body = if use_responses {
            let mut b = json!({
                "model": model,
                "input": messages,
                "max_output_tokens": cfg.max_output_tokens,
            });
            if allow_temperature {
                b["temperature"] = json!(cfg.temperature);
            }
            b
        } else {
            let mut b = json!({
                "model": model,
                "messages": messages,
                "max_tokens": cfg.max_output_tokens,
            });
            if allow_temperature {
                b["temperature"] = json!(cfg.temperature);
            }
            b
        };
        let mut req = client.post(&url).json(&body);
        if is_azure {
            req = req.header("api-key", &api_key);
        } else if !api_key.is_empty() {
            req = req.bearer_auth(&api_key);
        }
        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let retry_after = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<f64>().ok());
                let text = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    return Ok(extract_text(&text));
                }
                let lower = text.to_ascii_lowercase();
                let err = anyhow::anyhow!("distill LLM HTTP {}: {}", status.as_u16(), text);
                if allow_temperature
                    && lower.contains("temperature")
                    && (lower.contains("not supported") || lower.contains("unsupported parameter"))
                {
                    allow_temperature = false;
                    last_err = Some(err);
                    continue;
                }
                if api_style == "auto" && use_responses && status.as_u16() == 404 {
                    use_responses = false;
                    last_err = Some(err);
                    continue;
                }
                if status.as_u16() == 429 && attempt < max_attempts {
                    let backoff = cfg.llm_retry_sleep(attempt, retry_after);
                    tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
            Err(e) => {
                if attempt < max_attempts {
                    tokio::time::sleep(Duration::from_secs_f64(
                        (cfg.retry_base_sleep_s * 2f64.powi((attempt - 1) as i32)).min(20.0),
                    ))
                    .await;
                    last_err = Some(e.into());
                    continue;
                }
                return Err(e.into());
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("distill llm failed after retries")))
}

trait RetryBackoff {
    fn llm_retry_sleep(&self, attempt: usize, retry_after: Option<f64>) -> f64;
}
impl RetryBackoff for DistillLLMConfig {
    fn llm_retry_sleep(&self, attempt: usize, retry_after: Option<f64>) -> f64 {
        if let Some(ra) = retry_after.filter(|v| *v > 0.0) {
            return ra;
        }
        (self.retry_base_sleep_s * 2f64.powi((attempt.saturating_sub(1)) as i32)).min(20.0)
    }
}

fn extract_text(body: &str) -> String {
    let val: Value = match serde_json::from_str(body) {
        Ok(v) => v,
        Err(_) => return body.to_string(),
    };
    if let Some(t) = val.get("output_text").and_then(|v| v.as_str()) {
        return t.to_string();
    }
    if let Some(arr) = val.get("output").and_then(|v| v.as_array()) {
        let mut parts = Vec::new();
        for item in arr {
            if let Some(content) = item.get("content").and_then(|c| c.as_array()) {
                for c in content {
                    if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
            }
        }
        if !parts.is_empty() {
            return parts.join("");
        }
    }
    val.get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string())
}

fn urlencoding_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

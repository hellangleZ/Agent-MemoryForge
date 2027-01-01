use reqwest::Client;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct MuseConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout_s: u64,
}

pub struct MuseClient {
    client: Client,
    config: MuseConfig,
}

impl MuseClient {
    pub fn from_env(client: Client) -> Self {
        let base_url = std::env::var("MUSE_BASE_URL")
            .or_else(|_| std::env::var("MUSE_API_BASE"))
            .unwrap_or_else(|_| {
                std::env::var("OPENAI_BASE_URL")
                    .unwrap_or_else(|_| "http://127.0.0.1:8000/v1".into())
            });
        Self {
            client,
            config: MuseConfig {
                base_url: base_url.trim_end_matches('/').to_string(),
                api_key: std::env::var("MUSE_API_KEY")
                    .ok()
                    .or_else(|| std::env::var("OPENAI_API_KEY").ok())
                    .filter(|s| !s.trim().is_empty()),
                model: std::env::var("MUSE_MODEL").unwrap_or_else(|_| "muse".into()),
                timeout_s: 1200,
            },
        }
    }

    pub fn from_config(client: Client, config: MuseConfig) -> Self {
        Self { client, config }
    }

    pub fn endpoint_for(&self, kind: &str) -> String {
        let b = &self.config.base_url;
        if b.ends_with("/chat/completions") || b.ends_with("/responses") {
            return b.clone();
        }
        if kind == "responses" {
            format!("{b}/responses")
        } else {
            format!("{b}/chat/completions")
        }
    }

    pub async fn chat(&self, messages: &[Value]) -> anyhow::Result<Value> {
        let mut req = self
            .client
            .post(self.endpoint_for("chat"))
            .json(&json!({
                "model": self.config.model,
                "messages": messages,
                "reasoning": {"effort": "low"},
                "stream": false,
            }))
            .timeout(Duration::from_secs(self.config.timeout_s));
        if let Some(k) = &self.config.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("muse chat HTTP {}", resp.status());
        }
        Ok(resp.json().await?)
    }

    pub async fn responses(
        &self,
        input: &Value,
        instructions: Option<&str>,
    ) -> anyhow::Result<Value> {
        let mut body = json!({
            "model": self.config.model,
            "input": input,
            "reasoning": {"effort": "low"},
            "store": false,
        });
        if let Some(inst) = instructions {
            body["instructions"] = Value::String(inst.to_string());
        }
        let mut req = self
            .client
            .post(self.endpoint_for("responses"))
            .json(&body)
            .timeout(Duration::from_secs(self.config.timeout_s));
        if let Some(k) = &self.config.api_key {
            req = req.bearer_auth(k);
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("muse responses HTTP {}", resp.status());
        }
        Ok(resp.json().await?)
    }
}

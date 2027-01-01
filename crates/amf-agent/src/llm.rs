use async_trait::async_trait;
use serde_json::{json, Map, Value};
use std::time::Duration;

use crate::runtime::{LlmClient, TokenStream};

#[derive(Clone)]
pub struct OpenAICompatLlmClient {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub api_style: String,
    pub api_version: Option<String>,
    pub client: reqwest::Client,
}

impl OpenAICompatLlmClient {
    pub fn from_env() -> Option<Self> {
        let provider = std::env::var("LLM_PROVIDER")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let env_opt = |name: &str| std::env::var(name).ok().filter(|s| !s.trim().is_empty());
        let (base_url, api_key) = match provider.as_str() {
            "openai-like" | "openai_like" | "openai" => {
                (env_opt("OPENAI_BASE_URL"), env_opt("OPENAI_API_KEY"))
            }
            "azure" | "azure-openai" | "azure_openai" => (
                env_opt("AZURE_OPENAI_ENDPOINT"),
                env_opt("AZURE_OPENAI_API_KEY"),
            ),
            _ => (
                env_opt("OPENAI_BASE_URL").or_else(|| env_opt("AZURE_OPENAI_ENDPOINT")),
                env_opt("OPENAI_API_KEY").or_else(|| env_opt("AZURE_OPENAI_API_KEY")),
            ),
        };
        let (Some(base_url), Some(api_key)) = (base_url, api_key) else {
            return None;
        };
        let model = env_opt("OPENAI_MODEL")
            .or_else(|| env_opt("AZURE_OPENAI_DEPLOYMENT"))
            .or_else(|| env_opt("AZURE_OPENAI_MODEL"))
            .unwrap_or_else(|| "gpt-4o-mini".into());
        let api_style = std::env::var("OPENAI_API_STYLE")
            .or_else(|_| std::env::var("AZURE_OPENAI_API_STYLE"))
            .or_else(|_| std::env::var("LLM_API_STYLE"))
            .unwrap_or_else(|_| "auto".into())
            .trim()
            .to_ascii_lowercase();
        let api_version = std::env::var("AZURE_OPENAI_API_VERSION")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("OPENAI_API_VERSION")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .ok()?;
        Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            model,
            api_style,
            api_version,
            client,
        })
    }

    fn chat_url(&self) -> String {
        let base = &self.base_url;
        let path = if base.ends_with("/chat/completions") {
            ""
        } else {
            "/chat/completions"
        };
        match &self.api_version {
            Some(v) => format!("{base}{path}?api-version={v}"),
            None => format!("{base}{path}"),
        }
    }

    fn responses_url(&self) -> String {
        let base = &self.base_url;
        let path = if base.ends_with("/responses") {
            ""
        } else {
            "/responses"
        };
        match &self.api_version {
            Some(v) => format!("{base}{path}?api-version={v}"),
            None => format!("{base}{path}"),
        }
    }

    async fn send_chat(
        &self,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        temperature: f64,
        stream: bool,
    ) -> anyhow::Result<reqwest::Response> {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "temperature": temperature,
        });
        if stream {
            body["stream"] = Value::Bool(true);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(
                tools
                    .iter()
                    .map(|t| {
                        if t.get("type").and_then(|v| v.as_str()) == Some("function")
                            && t.get("function").is_some()
                        {
                            t.clone()
                        } else {
                            json!({
                                "type": "function",
                                "function": {
                                    "name": t.get("name").and_then(|v| v.as_str()).unwrap_or("tool"),
                                    "description": t.get("description").and_then(|v| v.as_str()).unwrap_or(""),
                                    "parameters": t.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                                }
                            })
                        }
                    })
                    .collect(),
            );
            body["tool_choice"] = json!("auto");
        }
        let resp = self
            .client
            .post(self.chat_url())
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("LLM HTTP {}: {}", status.as_u16(), text);
        }
        Ok(resp)
    }

    async fn send_responses(
        &self,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        temperature: f64,
        stream: bool,
    ) -> anyhow::Result<reqwest::Response> {
        let mut body = json!({
            "model": model,
            "input": messages,
            "temperature": temperature,
        });
        if stream {
            body["stream"] = Value::Bool(true);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(tools.to_vec());
            body["tool_choice"] = json!("auto");
        }
        let resp = self
            .client
            .post(self.responses_url())
            .bearer_auth(&self.api_key)
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!("LLM HTTP {}: {}", status.as_u16(), text);
        }
        Ok(resp)
    }

    pub async fn complete_raw(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: f64,
    ) -> anyhow::Result<Value> {
        if self.api_style == "chat" {
            let resp = self
                .send_chat(model, &messages, tools, temperature, false)
                .await?;
            return Ok(resp.json::<Value>().await?);
        }
        match self
            .send_responses(model, &messages, tools, temperature, false)
            .await
        {
            Ok(resp) => {
                let val: Value = resp.json().await?;
                Ok(normalize_responses_to_chat(val))
            }
            Err(e) if self.api_style == "auto" => {
                let msg = e.to_string();
                if msg.contains("404") || msg.contains("Not Found") || msg.contains("405") {
                    let resp = self
                        .send_chat(model, &messages, tools, temperature, false)
                        .await?;
                    return Ok(resp.json().await?);
                }
                Err(e)
            }
            Err(e) => Err(e),
        }
    }
}

fn normalize_responses_to_chat(val: Value) -> Value {
    if val.get("choices").is_some() {
        return val;
    }
    if let Some(text) = val.get("output_text").and_then(|v| v.as_str()) {
        return json!({"choices": [{"message": {"role": "assistant", "content": text}}]});
    }
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    if let Some(arr) = val.get("output").and_then(|v| v.as_array()) {
        for item in arr {
            match item.get("type").and_then(|t| t.as_str()) {
                Some("function_call") => {
                    tool_calls.push(json!({
                        "id": item.get("call_id").or_else(|| item.get("id")).cloned().unwrap_or_else(|| json!(uuid::Uuid::new_v4().simple().to_string())),
                        "type": "function",
                        "function": {
                            "name": item.get("name").and_then(|n| n.as_str()).unwrap_or(""),
                            "arguments": item.get("arguments").and_then(|a| a.as_str()).unwrap_or("{}"),
                        }
                    }));
                }
                _ => {
                    if let Some(content) = item.get("content").and_then(|c| c.as_array()) {
                        for c in content {
                            if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
                                text_parts.push(t.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    let mut msg = Map::new();
    msg.insert("role".into(), json!("assistant"));
    msg.insert("content".into(), json!(text_parts.join("")));
    if !tool_calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    json!({"choices": [{"message": Value::Object(msg)}]})
}

#[async_trait]
impl LlmClient for OpenAICompatLlmClient {
    async fn complete(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: f64,
    ) -> anyhow::Result<Value> {
        self.complete_raw(model, messages, tools, temperature).await
    }

    async fn stream(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: f64,
    ) -> anyhow::Result<TokenStream> {
        let resp = if self.api_style == "chat" {
            self.send_chat(model, &messages, tools, temperature, true)
                .await?
        } else {
            match self
                .send_responses(model, &messages, tools, temperature, true)
                .await
            {
                Ok(r) => r,
                Err(e) if self.api_style == "auto" => {
                    let msg = e.to_string();
                    if msg.contains("404") || msg.contains("405") {
                        self.send_chat(model, &messages, tools, temperature, true)
                            .await?
                    } else {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<anyhow::Result<String>>(128);
        let mut resp = resp;
        tokio::spawn(async move {
            let mut buf = String::new();
            while let Ok(Some(chunk)) = resp.chunk().await {
                buf.push_str(&String::from_utf8_lossy(&chunk));
                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim().to_string();
                    buf = buf[pos + 1..].to_string();
                    if !line.starts_with("data:") {
                        continue;
                    }
                    let payload = line[5..].trim();
                    if payload == "[DONE]" {
                        return;
                    }
                    if let Ok(val) = serde_json::from_str::<Value>(payload) {
                        let delta = val
                            .get("choices")
                            .and_then(|c| c.get(0))
                            .and_then(|c| c.get("delta"))
                            .and_then(|d| d.get("content"))
                            .and_then(|v| v.as_str())
                            .or_else(|| {
                                if matches!(
                                    val.get("type").and_then(|t| t.as_str()),
                                    Some("response.output_text.delta" | "response.text.delta")
                                ) {
                                    val.get("delta").and_then(|v| v.as_str())
                                } else {
                                    None
                                }
                            });
                        if let Some(t) = delta {
                            if !t.is_empty() && tx.send(Ok(t.to_string())).await.is_err() {
                                return;
                            }
                        }
                    }
                }
            }
        });
        use tokio_stream::wrappers::ReceiverStream;
        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

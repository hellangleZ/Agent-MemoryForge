//! OpenAI-compatible LLM client supporting Responses API, Chat Completions,
//! `api_style` aliases, streaming deltas, `previous_response_id`, and function tools.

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

pub fn normalize_api_style(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().replace('_', "-").as_str() {
        "chat-completions" | "chat-completion" | "completions" | "chat" => "chat".into(),
        "response" | "response-api" | "responses-api" | "responses" => "responses".into(),
        _ => "auto".into(),
    }
}

fn build_http_client() -> reqwest::Client {
    let timeout_s = std::env::var("AGENT_LLM_TIMEOUT_S")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1200);
    reqwest::Client::builder()
        .timeout(Duration::from_secs(timeout_s))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

impl OpenAICompatLlmClient {
    pub fn from_env() -> Option<Self> {
        let provider = std::env::var("LLM_PROVIDER")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let env_opt = |name: &str| {
            std::env::var(name)
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let (base_url, api_key, _is_azure) = match provider.as_str() {
            "openai-like" | "openai_like" | "openai" => {
                (env_opt("OPENAI_BASE_URL"), env_opt("OPENAI_API_KEY"), false)
            }
            "azure" | "azure-openai" | "azure_openai" => (
                env_opt("AZURE_OPENAI_ENDPOINT"),
                env_opt("AZURE_OPENAI_API_KEY"),
                true,
            ),
            _ => {
                if env_opt("AZURE_OPENAI_API_KEY").is_some()
                    && env_opt("AZURE_OPENAI_ENDPOINT").is_some()
                    && env_opt("OPENAI_API_KEY").is_none()
                {
                    (
                        env_opt("AZURE_OPENAI_ENDPOINT"),
                        env_opt("AZURE_OPENAI_API_KEY"),
                        true,
                    )
                } else {
                    (
                        env_opt("OPENAI_BASE_URL").or_else(|| env_opt("AZURE_OPENAI_ENDPOINT")),
                        env_opt("OPENAI_API_KEY").or_else(|| env_opt("AZURE_OPENAI_API_KEY")),
                        false,
                    )
                }
            }
        };
        let (Some(base_url), Some(api_key)) = (base_url, api_key) else {
            return None;
        };
        let model = env_opt("OPENAI_MODEL")
            .or_else(|| env_opt("AZURE_OPENAI_DEPLOYMENT"))
            .or_else(|| env_opt("AZURE_OPENAI_MODEL"))
            .unwrap_or_else(|| "gpt-4o-mini".into());
        let raw_style = env_opt("OPENAI_API_STYLE")
            .or_else(|| env_opt("AZURE_OPENAI_API_STYLE"))
            .or_else(|| env_opt("LLM_API_STYLE"))
            .unwrap_or_else(|| "auto".into());
        let api_style = normalize_api_style(&raw_style);
        let api_version =
            env_opt("AZURE_OPENAI_API_VERSION").or_else(|| env_opt("OPENAI_API_VERSION"));
        Some(Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            api_key,
            model,
            api_style,
            api_version,
            client: build_http_client(),
        })
    }

    pub fn is_azure(&self) -> bool {
        self.api_version.is_some()
            || self.base_url.contains("openai.azure.com")
            || std::env::var("LLM_PROVIDER")
                .map(|v| v.trim().eq_ignore_ascii_case("azure"))
                .unwrap_or(false)
    }

    pub fn chat_url(&self) -> String {
        endpoint_url(
            &self.base_url,
            "chat/completions",
            self.api_version.as_deref(),
        )
    }

    pub fn responses_url(&self) -> String {
        endpoint_url(&self.base_url, "responses", self.api_version.as_deref())
    }

    fn post(&self, url: String, body: &Value) -> reqwest::RequestBuilder {
        let mut req = self
            .client
            .post(url)
            .header("Content-Type", "application/json");
        if self.is_azure() {
            req = req.header("api-key", &self.api_key);
        } else {
            req = req.bearer_auth(&self.api_key);
        }
        req.json(body)
    }
}

impl OpenAICompatLlmClient {
    async fn send_chat(
        &self,
        model: &str,
        messages: &[Value],
        tools: &[Value],
        temperature: Option<f64>,
        stream: bool,
    ) -> anyhow::Result<reqwest::Response> {
        let mut body = json!({
            "model": model,
            "messages": clean_chat_messages(messages),
        });
        if let Some(t) = temperature {
            body["temperature"] = json!(t);
        }
        if stream {
            body["stream"] = Value::Bool(true);
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(to_chat_tools(tools));
            body["tool_choice"] = json!("auto");
        }
        let resp = self
            .post(self.chat_url(), &body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("LLM request error: {e}"))?;
        let status = resp.status();
        if !status.is_success() {
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "LLM HTTP {}: {}",
                status.as_u16(),
                sanitize_error_text(&text)
            );
        }
        Ok(resp)
    }

    async fn send_responses(
        &self,
        model: &str,
        input: &[Value],
        tools: &[Value],
        temperature: Option<f64>,
        stream: bool,
        previous_response_id: Option<&str>,
    ) -> anyhow::Result<reqwest::Response> {
        let mut body = json!({
            "model": model,
            "input": input,
        });
        if let Some(t) = temperature {
            body["temperature"] = json!(t);
        }
        if stream {
            body["stream"] = Value::Bool(true);
        }
        if let Some(pid) = previous_response_id.filter(|s| !s.is_empty()) {
            body["previous_response_id"] = Value::String(pid.to_string());
        }
        if !tools.is_empty() {
            body["tools"] = Value::Array(to_responses_tools(tools));
            body["tool_choice"] = json!("auto");
        }
        let resp = self
            .post(self.responses_url(), &body)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("LLM request error: {e}"))?;
        if !resp.status().is_success() {
            let status = resp.status();
            let text = resp.text().await.unwrap_or_default();
            anyhow::bail!(
                "LLM HTTP {}: {}",
                status.as_u16(),
                sanitize_error_text(&text)
            );
        }
        Ok(resp)
    }

    pub async fn complete_with_prev(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: Option<f64>,
        previous_response_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let style = normalize_api_style(&self.api_style);
        if style == "chat" {
            match self
                .send_chat(model, &messages, tools, temperature, false)
                .await
            {
                Ok(resp) => return Ok(resp.json::<Value>().await?),
                Err(e) if temperature.is_some() && temperature_error(&e.to_string()) => {
                    let resp = self.send_chat(model, &messages, tools, None, false).await?;
                    return Ok(resp.json::<Value>().await?);
                }
                Err(e) => return Err(e),
            }
        }
        match self
            .send_responses(
                model,
                &messages,
                tools,
                temperature,
                false,
                previous_response_id,
            )
            .await
        {
            Ok(resp) => {
                let val: Value = resp.json().await?;
                Ok(normalize_responses_to_chat(val))
            }
            Err(e) if temperature.is_some() && temperature_error(&e.to_string()) => {
                let resp = self
                    .send_responses(model, &messages, tools, None, false, previous_response_id)
                    .await?;
                let val: Value = resp.json().await?;
                Ok(normalize_responses_to_chat(val))
            }
            Err(e) if style == "auto" && responses_unavailable(&e.to_string()) => {
                let resp = self
                    .send_chat(model, &messages, tools, temperature, false)
                    .await?;
                Ok(resp.json::<Value>().await?)
            }
            Err(e) => Err(e),
        }
    }

    pub async fn complete_raw(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: f64,
    ) -> anyhow::Result<Value> {
        self.complete_with_prev(model, messages, tools, Some(temperature), None)
            .await
    }

    pub async fn stream_with_options(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: Option<f64>,
    ) -> anyhow::Result<TokenStream> {
        let style = normalize_api_style(&self.api_style);
        let resp = if style == "chat" {
            self.send_chat(model, &messages, tools, temperature, true)
                .await?
        } else {
            match self
                .send_responses(model, &messages, tools, temperature, true, None)
                .await
            {
                Ok(r) => r,
                Err(e) if style == "auto" && responses_unavailable(&e.to_string()) => {
                    self.send_chat(model, &messages, tools, temperature, true)
                        .await?
                }
                Err(e) => return Err(e),
            }
        };
        let (tx, rx) = tokio::sync::mpsc::channel::<anyhow::Result<String>>(128);
        tokio::spawn(async move {
            consume_sse_text(resp, tx).await;
        });
        use tokio_stream::wrappers::ReceiverStream;
        Ok(Box::pin(ReceiverStream::new(rx)))
    }
}

async fn consume_sse_text(
    mut resp: reqwest::Response,
    tx: tokio::sync::mpsc::Sender<anyhow::Result<String>>,
) {
    let mut buf = String::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        buf.push_str(&String::from_utf8_lossy(&chunk));
        while let Some(pos) = buf.find('\n') {
            let raw_line = buf[..pos].to_string();
            buf = buf[pos + 1..].to_string();
            let line = raw_line.trim();
            let Some(payload) = line.strip_prefix("data:").map(str::trim) else {
                continue;
            };
            if payload.is_empty() {
                continue;
            }
            if payload == "[DONE]" {
                return;
            }
            let Ok(val) = serde_json::from_str::<Value>(payload) else {
                continue;
            };
            if let Some(t) = val
                .get("choices")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(|c| c.get("delta"))
                .and_then(|d| d.get("content"))
                .and_then(Value::as_str)
            {
                if !t.is_empty() && tx.send(Ok(t.to_string())).await.is_err() {
                    return;
                }
                continue;
            }
            if matches!(
                val.get("type").and_then(Value::as_str),
                Some("response.output_text.delta" | "response.text.delta")
            ) {
                if let Some(t) = val.get("delta").and_then(Value::as_str) {
                    if !t.is_empty() && tx.send(Ok(t.to_string())).await.is_err() {
                        return;
                    }
                }
            }
        }
    }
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
        _messages: Vec<Value>,
        _tools: &[Value],
        _temperature: f64,
    ) -> anyhow::Result<TokenStream> {
        self.stream_with_options(model, _messages, _tools, Some(_temperature))
            .await
    }

    async fn complete_with_prev(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: Option<f64>,
        previous_response_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        self.complete_with_prev(model, messages, tools, temperature, previous_response_id)
            .await
    }
}

fn endpoint_url(base: &str, sub: &str, version: Option<&str>) -> String {
    let target = if base.ends_with(&format!("/{sub}")) {
        base.to_string()
    } else if sub == "responses" && base.ends_with("/chat/completions") {
        format!("{}/responses", base.trim_end_matches("/chat/completions"))
    } else {
        format!("{}/{}", base.trim_end_matches('/'), sub)
    };
    match version {
        Some(v) if !v.trim().is_empty() => format!("{target}?api-version={v}"),
        _ => target,
    }
}

pub fn to_chat_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|t| {
            if t.get("type").and_then(Value::as_str) == Some("function") {
                if let Some(f) = t.get("function").and_then(Value::as_object) {
                    return Some(json!({"type": "function", "function": f}));
                }
                let mut fn_obj = Map::new();
                fn_obj.insert("name".into(), t.get("name").cloned().unwrap_or(Value::Null));
                fn_obj.insert(
                    "description".into(),
                    t.get("description").cloned().unwrap_or(json!("")),
                );
                fn_obj.insert(
                    "parameters".into(),
                    t.get("parameters")
                        .cloned()
                        .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                );
                return Some(json!({"type": "function", "function": Value::Object(fn_obj)}));
            }
            None
        })
        .collect()
}

fn to_responses_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            if let Some(f) = t.get("function").and_then(Value::as_object) {
                return json!({
                    "type": "function",
                    "name": f.get("name").cloned().unwrap_or(Value::Null),
                    "description": f.get("description").cloned().unwrap_or(json!("")),
                    "parameters": f.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                });
            }
            t.clone()
        })
        .collect()
}

fn clean_chat_messages(messages: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for m in messages {
        let ty = m.get("type").and_then(Value::as_str).unwrap_or("");
        if ty == "function_call_output" {
            out.push(json!({
                "role": "tool",
                "tool_call_id": m.get("call_id").cloned().unwrap_or(Value::String(String::new())),
                "content": m.get("output").cloned().unwrap_or(Value::String(String::new())),
            }));
            continue;
        }
        if ty == "function_call" {
            out.push(json!({
                "role": "assistant",
                "content": "",
                "tool_calls": [{
                    "id": m.get("call_id").or_else(|| m.get("id")).cloned().unwrap_or(value_id()),
                    "type": "function",
                    "function": {
                        "name": m.get("name").cloned().unwrap_or(Value::Null),
                        "arguments": m.get("arguments").cloned().unwrap_or(json!("{}")),
                    }
                }]
            }));
            continue;
        }
        let role = m.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role, "system" | "user" | "assistant" | "tool" | "developer") {
            continue;
        }
        let mut obj = Map::new();
        obj.insert("role".into(), json!(role));
        obj.insert(
            "content".into(),
            m.get("content").cloned().unwrap_or(Value::Null),
        );
        if let Some(tcs) = m.get("tool_calls") {
            obj.insert("tool_calls".into(), tcs.clone());
        }
        if let Some(id) = m.get("tool_call_id") {
            obj.insert("tool_call_id".into(), id.clone());
        }
        out.push(Value::Object(obj));
    }
    out
}

fn value_id() -> Value {
    Value::String(format!("call_{}", uuid::Uuid::new_v4().simple()))
}

fn normalize_responses_to_chat(val: Value) -> Value {
    if val.get("choices").is_some() {
        return val;
    }
    let mut text_parts: Vec<String> = Vec::new();
    if let Some(t) = val.get("output_text").and_then(Value::as_str) {
        if !t.is_empty() {
            text_parts.push(t.to_string());
        }
    }
    let mut tool_calls = Vec::new();
    if let Some(arr) = val.get("output").and_then(Value::as_array) {
        for item in arr {
            match item.get("type").and_then(Value::as_str) {
                Some("function_call") => {
                    let id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("tc_{}", uuid::Uuid::new_v4().simple()));
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": item.get("name").and_then(Value::as_str).unwrap_or(""),
                            "arguments": item.get("arguments").and_then(Value::as_str).unwrap_or("{}"),
                        }
                    }));
                }
                Some("message") => {
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for c in content {
                            if let Some(t) = c.get("text").and_then(Value::as_str) {
                                if !text_parts.iter().any(|x| x == t) {
                                    text_parts.push(t.to_string());
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut msg = Map::new();
    msg.insert("role".into(), json!("assistant"));
    if !text_parts.is_empty() {
        msg.insert("content".into(), json!(text_parts.join("")));
    } else if tool_calls.is_empty() {
        msg.insert("content".into(), json!(""));
    } else {
        msg.insert("content".into(), Value::Null);
    }
    if !tool_calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    let mut out = json!({"choices": [{"message": Value::Object(msg)}]});
    if let Some(id) = val.get("id").and_then(Value::as_str) {
        out["id"] = Value::String(id.to_string());
    }
    out
}

fn responses_unavailable(msg: &str) -> bool {
    let l = msg.to_lowercase();
    [
        "404",
        "405",
        "501",
        "not supported",
        "unsupported",
        "unknown endpoint",
        "not found",
        "no route",
    ]
    .iter()
    .any(|m| l.contains(m))
}

fn temperature_error(msg: &str) -> bool {
    let l = msg.to_lowercase();
    l.contains("temperature") && (l.contains("not supported") || l.contains("unsupported"))
}

fn sanitize_error_text(raw: &str) -> String {
    static SK_RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\bsk-[A-Za-z0-9_-]{8,}\b").unwrap());
    let s = SK_RE.replace_all(raw, "[REDACTED]").to_string();
    s.chars().take(500).collect()
}

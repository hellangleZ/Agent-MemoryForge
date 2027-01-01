use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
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
    async fn complete(&self, messages: Vec<Map<String, Value>>) -> anyhow::Result<String>;
}

#[derive(Clone)]
pub struct HttpDistillProvider {
    pub cfg: DistillLLMConfig,
    pub client: reqwest::Client,
}

impl HttpDistillProvider {
    pub fn new(cfg: DistillLLMConfig) -> Self {
        let client = build_client(cfg.timeout_s);
        Self { cfg, client }
    }

    pub async fn complete_with_client(
        &self,
        client: &reqwest::Client,
        messages: Vec<Map<String, Value>>,
    ) -> anyhow::Result<String> {
        call_distill_llm_with_client(&self.cfg, client, messages).await
    }
}

fn build_client(timeout_s: f64) -> reqwest::Client {
    let timeout = Duration::from_secs_f64(if timeout_s.is_finite() {
        timeout_s.clamp(0.5, 600.0)
    } else {
        45.0
    });
    reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

#[async_trait]
impl DistillProvider for HttpDistillProvider {
    async fn complete(&self, messages: Vec<Map<String, Value>>) -> anyhow::Result<String> {
        call_distill_llm_with_client(&self.cfg, &self.client, messages).await
    }
}

pub fn normalize_api_style(value: &str) -> anyhow::Result<String> {
    let style = value.trim().to_ascii_lowercase().replace('_', "-");
    let mapped = match style.as_str() {
        "" | "auto" => "auto",
        "chat" | "chat-completions" | "chat-completion" | "completions" => "chat",
        "responses" | "response" | "response-api" | "responses-api" => "responses",
        other => anyhow::bail!(
            "Unsupported distill LLM API style {other:?}. Use auto, responses, or chat."
        ),
    };
    Ok(mapped.to_string())
}

pub async fn call_distill_llm(
    cfg: &DistillLLMConfig,
    messages: Vec<Map<String, Value>>,
) -> anyhow::Result<String> {
    let client = build_client(cfg.timeout_s);
    call_distill_llm_with_client(cfg, &client, messages).await
}

fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    let raw = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(secs) = raw.parse::<f64>() {
        if secs.is_finite() && secs > 0.0 {
            return Some(secs.min(60.0));
        }
    }
    None
}

fn backoff_sleep_s(
    cfg: &DistillLLMConfig,
    attempt: usize,
    retry_after: Option<f64>,
    jitter: bool,
) -> f64 {
    if let Some(ra) = retry_after.filter(|v| *v > 0.0) {
        return ra.min(60.0);
    }
    let base = if cfg.retry_base_sleep_s.is_finite() {
        cfg.retry_base_sleep_s.max(0.0)
    } else {
        0.5
    };
    let exp = base * 2f64.powi(attempt.saturating_sub(1).min(16) as i32);
    let capped = exp.min(20.0);
    if jitter {
        let frac = (uuid::Uuid::new_v4().as_u128() % 1000) as f64 / 1000.0;
        capped * (0.8 + 0.4 * frac)
    } else {
        capped
    }
}

pub async fn call_distill_llm_with_client(
    cfg: &DistillLLMConfig,
    client: &reqwest::Client,
    messages: Vec<Map<String, Value>>,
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
    let api_style = normalize_api_style(&cfg.api_style)?;

    let (base_url, api_key, model, azure_qs) = if is_azure {
        let key = cfg.azure_api_key.clone().filter(|s| !s.trim().is_empty());
        let endpoint = cfg.azure_endpoint.clone().filter(|s| !s.trim().is_empty());
        let deployment = cfg
            .azure_deployment
            .clone()
            .filter(|s| !s.trim().is_empty());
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
            .or_else(|| std::env::var("OPENAI_API_KEY").ok())
            .unwrap_or_default();
        let base = cfg
            .openai_base_url
            .clone()
            .or_else(|| std::env::var("OPENAI_BASE_URL").ok())
            .unwrap_or_else(|| "https://api.openai.com/v1".into());
        (
            base.trim_end_matches('/').to_string(),
            key,
            cfg.model.clone(),
            String::new(),
        )
    };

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

        let mut body = if use_responses {
            json!({
                "model": model,
                "input": messages,
                "max_output_tokens": cfg.max_output_tokens,
            })
        } else {
            json!({
                "model": model,
                "messages": messages,
                "max_tokens": cfg.max_output_tokens,
            })
        };
        if allow_temperature {
            body["temperature"] = json!(cfg.temperature);
        }

        let mut req = client.post(&url).json(&body);
        if is_azure {
            req = req.header("api-key", &api_key);
        } else if !api_key.is_empty() {
            req = req.bearer_auth(&api_key);
        }

        match req.send().await {
            Ok(resp) => {
                let status = resp.status();
                let retry_after = parse_retry_after(resp.headers());
                let text = resp.text().await.unwrap_or_default();
                if status.is_success() {
                    return Ok(extract_response_text(&text));
                }
                let lower = text.to_ascii_lowercase();
                // Non-retryable auth errors get surfaced immediately with status code so worker
                // dead-letters 401/403/404 without retrying.
                let err = anyhow::anyhow!("distill LLM HTTP {}: {}", status.as_u16(), text);
                if allow_temperature
                    && lower.contains("temperature")
                    && (lower.contains("not supported") || lower.contains("unsupported parameter"))
                {
                    allow_temperature = false;
                    last_err = Some(err);
                    continue;
                }
                if api_style == "auto"
                    && use_responses
                    && (status.as_u16() == 404
                        || (lower.contains("not found") && lower.contains("404")))
                {
                    use_responses = false;
                    last_err = Some(err);
                    continue;
                }
                let rate_limited = status.as_u16() == 429
                    || lower.contains("rate limit")
                    || lower.contains("too many requests");
                let server_error = status.as_u16() >= 500 && status.as_u16() <= 599;
                let retryable = rate_limited || server_error;
                if retryable && attempt < max_attempts {
                    let sleep_s = backoff_sleep_s(cfg, attempt, retry_after, !server_error);
                    tracing::warn!(
                        attempt,
                        max_attempts,
                        status = status.as_u16(),
                        "retryable LLM status"
                    );
                    if sleep_s > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(sleep_s)).await;
                    }
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
            Err(e) => {
                let is_timeout = e.is_timeout();
                let is_connect = e.is_connect();
                let err = anyhow::anyhow!("distill LLM request failed: {e}");
                if (is_timeout || is_connect) && attempt < max_attempts {
                    let sleep_s = backoff_sleep_s(cfg, attempt, None, false).min(20.0);
                    if sleep_s > 0.0 {
                        tokio::time::sleep(Duration::from_secs_f64(sleep_s)).await;
                    }
                    last_err = Some(err);
                    continue;
                }
                return Err(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("distill llm failed after retries")))
}

pub fn extract_response_text(body: &str) -> String {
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
    if let Some(content) = val
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
    {
        if let Some(s) = content.as_str() {
            return s.to_string();
        }
        if let Some(arr) = content.as_array() {
            let joined: Vec<&str> = arr
                .iter()
                .filter_map(|v| v.get("text").and_then(|t| t.as_str()))
                .collect();
            if !joined.is_empty() {
                return joined.join("");
            }
        }
    }
    body.to_string()
}

fn urlencoding_encode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    struct MockServer {
        addr: std::net::SocketAddr,
        requests: Arc<std::sync::atomic::AtomicUsize>,
        seen_bodies: Arc<Mutex<Vec<Value>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }

    async fn spawn_mock(statuses: Vec<u16>, bodies: Vec<String>) -> MockServer {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen_bodies = Arc::new(Mutex::new(Vec::new()));
        let reqs_c = requests.clone();
        let bodies_c = seen_bodies.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                let idx = reqs_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let statuses = statuses.clone();
                let bodies = bodies.clone();
                let bodies_c = bodies_c.clone();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = Vec::new();
                    let mut tmp = [0u8; 4096];
                    loop {
                        let n = match sock.read(&mut tmp).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => n,
                        };
                        buf.extend_from_slice(&tmp[..n]);
                        let Some(hdr_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        let headers = String::from_utf8_lossy(&buf[..hdr_end]).to_string();
                        let len = headers
                            .lines()
                            .filter_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(str::to_string)
                            })
                            .next()
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= hdr_end + 4 + len {
                            if let Ok(v) = serde_json::from_slice::<Value>(
                                &buf[hdr_end + 4..hdr_end + 4 + len],
                            ) {
                                bodies_c.lock().unwrap().push(v);
                            }
                            break;
                        }
                    }
                    let path = statuses.len();
                    let status = statuses
                        .get(idx.min(path.saturating_sub(1)))
                        .copied()
                        .unwrap_or(200);
                    let body = bodies
                        .get(idx.min(bodies.len().saturating_sub(1)))
                        .cloned()
                        .unwrap_or_default();
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let resp = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\nRetry-After: 0.01\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = sock.write_all(resp.as_bytes()).await;
                });
            }
        });
        MockServer {
            addr,
            requests,
            seen_bodies,
            handle,
        }
    }

    fn chat_body(text: &str) -> String {
        json!({"choices": [{"message": {"role": "assistant", "content": text}}]}).to_string()
    }

    #[tokio::test]
    async fn retries_429_and_500_and_succeeds() {
        let srv = spawn_mock(
            vec![429, 500, 200],
            vec![
                json!({"error": {"message": "rate limit"}}).to_string(),
                json!({"error": {"message": "boom"}}).to_string(),
                chat_body("recovered"),
            ],
        )
        .await;
        let cfg = DistillLLMConfig {
            openai_base_url: Some(format!("http://{}/v1", srv.addr)),
            openai_api_key: Some("k".into()),
            api_style: "chat".into(),
            max_attempts: 5,
            retry_base_sleep_s: 0.01,
            ..Default::default()
        };
        let out = call_distill_llm(
            &cfg,
            vec![json!({"role": "user", "content": "hi"})
                .as_object()
                .unwrap()
                .clone()],
        )
        .await
        .unwrap();
        assert_eq!(out, "recovered");
        assert_eq!(srv.requests.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn auto_falls_back_to_chat_on_404_and_chat_drops_temperature() {
        let srv = spawn_mock(
            vec![404, 400, 200],
            vec![
                "{\"error\":{\"message\":\"404 page not found\"}}".into(),
                "{\"error\":{\"message\":\"Unsupported parameter: temperature is not supported\"}}"
                    .into(),
                chat_body("chat_ok"),
            ],
        )
        .await;
        let mut cfg = DistillLLMConfig {
            openai_base_url: Some(format!("http://{}/v1", srv.addr)),
            openai_api_key: Some("k".into()),
            api_style: "auto".into(),
            max_attempts: 4,
            retry_base_sleep_s: 0.0,
            ..Default::default()
        };
        let seen = srv.seen_bodies.clone();
        let out = call_distill_llm(
            &cfg,
            vec![json!({"role": "user", "content": "hi"})
                .as_object()
                .unwrap()
                .clone()],
        )
        .await
        .unwrap();
        assert_eq!(out, "chat_ok");
        {
            let bodies = seen.lock().unwrap();
            assert_eq!(bodies.len(), 3);
            assert!(bodies[0].get("temperature").is_some());
            assert!(bodies[1].get("temperature").is_some());
            assert!(bodies[2].get("temperature").is_none());
        }

        let srv2 = spawn_mock(
            vec![400, 200],
            vec![
                "{\"error\":{\"message\":\"temperature is not supported with this model\"}}".into(),
                chat_body("chat_drop_ok"),
            ],
        )
        .await;
        cfg.openai_base_url = Some(format!("http://{}/v1", srv2.addr));
        cfg.api_style = "chat".into();
        let out2 = call_distill_llm(
            &cfg,
            vec![json!({"role": "user", "content": "hi"})
                .as_object()
                .unwrap()
                .clone()],
        )
        .await
        .unwrap();
        assert_eq!(out2, "chat_drop_ok");
    }
}

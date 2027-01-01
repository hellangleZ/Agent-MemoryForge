use crate::provider::DistillLLMConfig;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DistillSettings {
    pub enabled: bool,
    pub redis_host: String,
    pub redis_port: u16,
    pub redis_db: i64,
    pub redis_max_connections: usize,
    pub queue_key: String,
    pub dedupe_set_key: String,
    pub dedupe_ttl_s: i64,
    pub job_result_prefix: String,
    pub job_result_ttl_s: i64,
    pub max_attempts: i64,
    pub worker_lease_ttl_s: i64,
    pub llm_max_attempts: usize,
    pub llm_retry_base_sleep_s: f64,
    pub timeout_s: f64,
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
}

pub type MemoryDistillSettings = DistillSettings;

impl Default for DistillSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            redis_host: "localhost".into(),
            redis_port: 6379,
            redis_db: 0,
            redis_max_connections: 20,
            queue_key: "am:distill:queue".into(),
            dedupe_set_key: "am:distill:dedupe".into(),
            dedupe_ttl_s: 7 * 24 * 3600,
            job_result_prefix: "am:distill:job:".into(),
            job_result_ttl_s: 7 * 24 * 3600,
            max_attempts: 5,
            worker_lease_ttl_s: 900,
            llm_max_attempts: 8,
            llm_retry_base_sleep_s: 0.8,
            timeout_s: 45.0,
            provider: "openai-like".into(),
            model: "gpt-4o-mini".into(),
            temperature: 0.2,
            max_output_tokens: 800,
            openai_api_key: None,
            openai_base_url: None,
            api_style: "auto".into(),
            azure_api_key: None,
            azure_endpoint: None,
            azure_deployment: None,
            azure_api_version: "2024-02-15-preview".into(),
        }
    }
}

impl DistillSettings {
    pub fn from_env() -> Self {
        let def = Self::default();
        Self {
            enabled: env_bool("MEMORY_DISTILL_ENABLED", def.enabled),
            redis_host: env_str("REDIS_HOST", &def.redis_host),
            redis_port: env_parse("REDIS_PORT", def.redis_port),
            redis_db: env_parse("REDIS_DB", def.redis_db),
            redis_max_connections: env_parse("REDIS_MAX_CONNECTIONS", def.redis_max_connections),
            queue_key: env_str("MEMORY_DISTILL_QUEUE_KEY", &def.queue_key),
            dedupe_set_key: env_str("MEMORY_DISTILL_DEDUPE_SET_KEY", &def.dedupe_set_key),
            dedupe_ttl_s: env_parse("MEMORY_DISTILL_DEDUPE_TTL_S", def.dedupe_ttl_s),
            job_result_prefix: env_str("MEMORY_DISTILL_JOB_RESULT_PREFIX", &def.job_result_prefix),
            job_result_ttl_s: env_parse("MEMORY_DISTILL_JOB_RESULT_TTL_S", def.job_result_ttl_s),
            max_attempts: env_parse("MEMORY_DISTILL_MAX_ATTEMPTS", def.max_attempts),
            worker_lease_ttl_s: env_parse(
                "MEMORY_DISTILL_WORKER_LEASE_TTL_S",
                def.worker_lease_ttl_s,
            )
            .max(30),
            llm_max_attempts: std::env::var("MEMORY_DISTILL_LLM_MAX_ATTEMPTS")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or_else(|| env_parse("MEMORY_DISTILL_MAX_ATTEMPTS", def.llm_max_attempts)),
            llm_retry_base_sleep_s: env_parse(
                "MEMORY_DISTILL_RETRY_BASE_SLEEP_S",
                def.llm_retry_base_sleep_s,
            ),
            timeout_s: env_parse("MEMORY_DISTILL_TIMEOUT_S", def.timeout_s),
            provider: std::env::var("MEMORY_DISTILL_PROVIDER")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| env_str("LLM_PROVIDER", &def.provider)),
            model: std::env::var("MEMORY_DISTILL_MODEL")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| {
                    std::env::var("OPENAI_MODEL")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                })
                .or_else(|| {
                    std::env::var("AZURE_OPENAI_DEPLOYMENT")
                        .ok()
                        .filter(|s| !s.trim().is_empty())
                })
                .unwrap_or(def.model),
            temperature: env_parse("MEMORY_DISTILL_TEMPERATURE", def.temperature),
            max_output_tokens: env_parse("MEMORY_DISTILL_MAX_OUTPUT_TOKENS", def.max_output_tokens),
            openai_api_key: std::env::var("MEMORY_DISTILL_OPENAI_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("OPENAI_API_KEY")
                        .ok()
                        .filter(|s| !s.is_empty())
                }),
            openai_base_url: std::env::var("MEMORY_DISTILL_OPENAI_BASE_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("OPENAI_BASE_URL")
                        .ok()
                        .filter(|s| !s.is_empty())
                }),
            api_style: env_str(
                "MEMORY_DISTILL_OPENAI_API_STYLE",
                &std::env::var("OPENAI_API_STYLE")
                    .or_else(|_| std::env::var("LLM_API_STYLE"))
                    .unwrap_or(def.api_style),
            ),
            azure_api_key: std::env::var("MEMORY_DISTILL_AZURE_OPENAI_API_KEY")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("AZURE_OPENAI_API_KEY")
                        .ok()
                        .filter(|s| !s.is_empty())
                }),
            azure_endpoint: std::env::var("MEMORY_DISTILL_AZURE_OPENAI_ENDPOINT")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("AZURE_OPENAI_ENDPOINT")
                        .ok()
                        .filter(|s| !s.is_empty())
                }),
            azure_deployment: std::env::var("MEMORY_DISTILL_AZURE_OPENAI_DEPLOYMENT")
                .ok()
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    std::env::var("AZURE_OPENAI_DEPLOYMENT")
                        .ok()
                        .filter(|s| !s.is_empty())
                }),
            azure_api_version: env_str(
                "MEMORY_DISTILL_AZURE_OPENAI_API_VERSION",
                &std::env::var("AZURE_OPENAI_API_VERSION")
                    .unwrap_or_else(|_| def.azure_api_version.clone()),
            ),
        }
    }

    pub fn redis_url(&self) -> String {
        let host = self.redis_host.trim();
        let host_fmt = if host.contains(':') && !host.starts_with('[') {
            format!("[{host}]")
        } else {
            host.to_string()
        };
        let mut base = format!(
            "redis://{}:{}/{}",
            host_fmt, self.redis_port, self.redis_db
        );
        if let Ok(pw) = std::env::var("REDIS_PASSWORD") {
            let pw = pw.trim();
            if !pw.is_empty() {
                if let Ok(mut u) = url::Url::parse(&base) {
                    if u.set_password(Some(pw)).is_ok() {
                        base = u.to_string();
                    }
                }
            }
        }
        base
    }

    pub fn llm_config(&self) -> DistillLLMConfig {
        DistillLLMConfig {
            provider: self.provider.clone(),
            model: self.model.clone(),
            temperature: self.temperature,
            max_output_tokens: self.max_output_tokens,
            openai_api_key: self.openai_api_key.clone(),
            openai_base_url: self.openai_base_url.clone(),
            api_style: self.api_style.clone(),
            azure_api_key: self.azure_api_key.clone(),
            azure_endpoint: self.azure_endpoint.clone(),
            azure_deployment: self.azure_deployment.clone(),
            azure_api_version: self.azure_api_version.clone(),
            max_attempts: self.llm_max_attempts,
            retry_base_sleep_s: self.llm_retry_base_sleep_s,
            timeout_s: self.timeout_s,
        }
    }
}

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name)
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
    {
        Some(v) if ["1", "true", "yes", "y", "on"].contains(&v.as_str()) => true,
        Some(v) if ["0", "false", "no", "n", "off"].contains(&v.as_str()) => false,
        _ => default,
    }
}

fn env_str(name: &str, default: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

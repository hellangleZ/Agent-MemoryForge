//! Opt-in AMF -> BY_RAG user synchronization & deactivation bridge.
//!
//! Disabled by default (`AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED` unset/false). When enabled,
//! pushes `{external_tenant_id, workspace_id?, users: [{external_user_id, role, is_active}]}`
//! to `byrag-rag` `POST /api/tenant/sync/users` using `X-Byrag-Tenant-Key`.
//! Secrets are redacted in `Debug` and never included in error strings.

use serde_json::{json, Value};
use std::time::Duration;

pub const ENV_USER_SYNC_ENABLED: &str = "AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED";
pub const ENV_RAG_URL: &str = "AGENT_MEMORY_BYRAG_RAG_URL";
pub const ENV_DOCS_URL_FALLBACK: &str = "AGENT_MEMORY_BYRAG_DOCS_URL";
pub const ENV_PROJECTION_KEY: &str = "AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY";
pub const ENV_USER_SYNC_TIMEOUT_MS: &str = "AGENT_MEMORY_BYRAG_USER_SYNC_TIMEOUT_MS";

pub const DEFAULT_USER_SYNC_TIMEOUT_MS: u64 = 2000;
pub const MAX_USER_SYNC_TIMEOUT_MS: u64 = 15_000;
pub const MAX_SYNC_BATCH: usize = 500;

fn truthy(raw: Option<&str>) -> bool {
    raw.map(|s| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
    .unwrap_or(false)
}

fn non_empty(v: Option<String>) -> Option<String> {
    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

#[derive(Clone)]
pub struct ByragUserSyncConfig {
    pub enabled: bool,
    pub enabled_flag: bool,
    pub base_url: String,
    pub projection_key: String,
    pub timeout: Duration,
}

impl std::fmt::Debug for ByragUserSyncConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ByragUserSyncConfig")
            .field("enabled", &self.enabled)
            .field("enabled_flag", &self.enabled_flag)
            .field("base_url", &self.base_url)
            .field("projection_key", &"<redacted>")
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl ByragUserSyncConfig {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup<F>(get: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let enabled_flag = truthy(get(ENV_USER_SYNC_ENABLED).as_deref());
        let base_url = non_empty(get(ENV_RAG_URL))
            .or_else(|| non_empty(get(ENV_DOCS_URL_FALLBACK)))
            .unwrap_or_default()
            .trim_end_matches('/')
            .to_string();
        let projection_key = non_empty(get(ENV_PROJECTION_KEY)).unwrap_or_default();
        let timeout_ms = get(ENV_USER_SYNC_TIMEOUT_MS)
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(DEFAULT_USER_SYNC_TIMEOUT_MS)
            .clamp(100, MAX_USER_SYNC_TIMEOUT_MS);
        let enabled = enabled_flag && !base_url.is_empty() && !projection_key.is_empty();
        Self {
            enabled,
            enabled_flag,
            base_url,
            projection_key,
            timeout: Duration::from_millis(timeout_ms),
        }
    }

    /// True when `enabled` env was set to true but URL/key were missing (misconfiguration).
    pub fn is_misconfigured(&self) -> bool {
        self.enabled_flag && !self.enabled
    }

    pub fn misconfiguration_hint(&self) -> &'static str {
        "set AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true, AGENT_MEMORY_BYRAG_RAG_URL (or AGENT_MEMORY_BYRAG_DOCS_URL), and AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY"
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncUserEntry {
    pub external_user_id: String,
    pub role: String,
    pub is_active: bool,
}

#[derive(Debug, Clone)]
pub struct SyncBatchOutcome {
    pub ok: bool,
    pub detail: String,
    pub body: Option<Value>,
}

pub struct ByragUserSyncClient {
    config: ByragUserSyncConfig,
    http: reqwest::Client,
}

impl ByragUserSyncClient {
    pub fn from_env() -> Self {
        Self::new(ByragUserSyncConfig::from_env())
    }

    pub fn new(config: ByragUserSyncConfig) -> Self {
        let timeout = config.timeout;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(1500).min(timeout))
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { config, http }
    }

    pub fn config(&self) -> &ByragUserSyncConfig {
        &self.config
    }

    /// Push a single batch (<= 500 users) to BY_RAG `/api/tenant/sync/users`.
    pub async fn push_batch(
        &self,
        external_tenant_id: &str,
        workspace_id: Option<&str>,
        users: &[SyncUserEntry],
    ) -> SyncBatchOutcome {
        if users.is_empty() {
            return SyncBatchOutcome {
                ok: true,
                detail: "no users".into(),
                body: None,
            };
        }
        if !self.config.enabled {
            return SyncBatchOutcome {
                ok: false,
                detail: "BY_RAG user sync bridge is not enabled or missing URL/key".into(),
                body: None,
            };
        }
        let url = format!("{}/api/tenant/sync/users", self.config.base_url);
        let users_json: Vec<Value> = users
            .iter()
            .map(|u| {
                json!({
                    "external_user_id": u.external_user_id,
                    "role": u.role,
                    "is_active": u.is_active,
                })
            })
            .collect();
        let mut body = json!({
            "external_tenant_id": external_tenant_id.trim(),
            "users": users_json,
        });
        if let Some(ws) = workspace_id.map(str::trim).filter(|s| !s.is_empty()) {
            body["workspace_id"] = json!(ws);
        }

        let fut = self
            .http
            .post(&url)
            .header("X-Byrag-Tenant-Key", &self.config.projection_key)
            .header("X-Tenant-Id", external_tenant_id.trim())
            .header("Content-Type", "application/json")
            .json(&body)
            .send();

        let resp = match tokio::time::timeout(self.config.timeout, fut).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let detail = if e.is_timeout() {
                    "timeout"
                } else {
                    "connection error"
                };
                return SyncBatchOutcome {
                    ok: false,
                    detail: format!("BY_RAG sync {detail}"),
                    body: None,
                };
            }
            Err(_) => {
                return SyncBatchOutcome {
                    ok: false,
                    detail: "BY_RAG sync timeout".into(),
                    body: None,
                };
            }
        };
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return SyncBatchOutcome {
                ok: false,
                detail: format!("BY_RAG sync HTTP {status}"),
                body: None,
            };
        }
        let val: Option<Value> = resp.json().await.ok();
        let internal_tenant_id = val
            .as_ref()
            .and_then(|v| v.get("internal_tenant_id").and_then(Value::as_str))
            .unwrap_or("");
        SyncBatchOutcome {
            ok: true,
            detail: if internal_tenant_id.is_empty() {
                "ok".into()
            } else {
                format!("ok (internal_tenant_id={internal_tenant_id})")
            },
            body: val,
        }
    }

    /// Sync a list of users in chunks of <= MAX_SYNC_BATCH. Never fails partially silently.
    pub async fn push_all(
        &self,
        external_tenant_id: &str,
        workspace_id: Option<&str>,
        users: &[SyncUserEntry],
    ) -> (bool, usize, usize, Vec<String>, Option<Value>) {
        let mut batches = 0usize;
        let mut ok_batches = 0usize;
        let mut errors = Vec::new();
        let mut last_body: Option<Value> = None;
        for chunk in users.chunks(MAX_SYNC_BATCH) {
            batches += 1;
            let outcome = self
                .push_batch(external_tenant_id, workspace_id, chunk)
                .await;
            if outcome.ok {
                ok_batches += 1;
                if outcome.body.is_some() {
                    last_body = outcome.body;
                }
            } else {
                errors.push(format!("batch {batches}: {}", outcome.detail));
            }
        }
        (
            errors.is_empty() && (batches == 0 || ok_batches == batches),
            batches,
            ok_batches,
            errors,
            last_body,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_sync_config_is_off_by_default_and_url_fallback_works() {
        let off = ByragUserSyncConfig::from_lookup(|_| None);
        assert!(!off.enabled);
        let partial = ByragUserSyncConfig::from_lookup(|k| match k {
            ENV_USER_SYNC_ENABLED => Some("true".into()),
            _ => None,
        });
        assert!(
            !partial.enabled,
            "enabled=true without URL/key must be disabled"
        );

        let cfg = ByragUserSyncConfig::from_lookup(|k| match k {
            ENV_USER_SYNC_ENABLED => Some("1".into()),
            ENV_DOCS_URL_FALLBACK => Some("http://docs-rag:8000/".into()),
            ENV_PROJECTION_KEY => Some("secret-key".into()),
            _ => None,
        });
        assert!(cfg.enabled);
        assert_eq!(cfg.base_url, "http://docs-rag:8000");
        assert_eq!(
            cfg.timeout,
            Duration::from_millis(DEFAULT_USER_SYNC_TIMEOUT_MS)
        );
        assert!(!format!("{cfg:?}").contains("secret-key"));
    }
}

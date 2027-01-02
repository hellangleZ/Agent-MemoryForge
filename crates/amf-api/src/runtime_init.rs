//! Scaffold-owned glue that builds shared store handles and sub-router states for `build_router`.
//!
//! Workers B1/B2/D should read states from their own crate's `State` struct and avoid editing
//! this file unless adding a new cross-crate dependency injection point.

use amf_agent::{AgentRuntime, AgentRuntimeDeps};
use amf_chat_http::ChatHttpState;
use amf_fullchain::FullChainState;
use amf_memory_core::MemoryBackendHandle;
use amf_portal::PortalState;
use amf_store::{
    AuthStore, ConfigStore, ConversationStore, FileConfigStore, InMemoryObsStore, ObsStore,
    RedisConversationStore, RedisObsStore, ResilientConversationStore, SqliteAuthStore,
    SqliteUsageStore, UsageStore,
};
use std::{path::PathBuf, sync::Arc};

use crate::{ApiConfig, GatewayUpstream};

#[derive(Clone)]
pub struct RuntimeStores {
    pub(crate) journal: Arc<crate::journal::Journal>,
    pub runtime_dir: PathBuf,
    pub auth: Arc<dyn AuthStore>,
    pub usage: Arc<dyn UsageStore>,
    pub obs: Arc<dyn ObsStore>,
    pub config: Arc<FileConfigStore>,
    pub conversations: Arc<dyn ConversationStore>,
    pub agent_runtime: Arc<AgentRuntime>,
    pub portal_state: Arc<PortalState>,
    pub chat_http_state: Arc<ChatHttpState>,
    pub full_chain_state: Arc<FullChainState>,
}

impl RuntimeStores {
    pub fn build(
        backend: &MemoryBackendHandle,
        upstream: Option<&GatewayUpstream>,
        config: &ApiConfig,
    ) -> Self {
        let explicit_runtime = std::env::var("AMF_RUNTIME_DIR")
            .ok()
            .map(PathBuf::from)
            .filter(|p| !p.as_os_str().is_empty());
        let runtime_dir = config
            .gateway_parity
            .runtime_dir
            .clone()
            .or(explicit_runtime)
            .unwrap_or_else(|| PathBuf::from(".runtime"));
        let _ = std::fs::create_dir_all(&runtime_dir);

        let auth_db = std::env::var("PORTAL_AUTH_DB")
            .or_else(|_| std::env::var("PORTAL_AUTH_DB_PATH"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| runtime_dir.join("portal_auth.db"));
        let usage_db = std::env::var("USAGE_DB")
            .or_else(|_| std::env::var("PORTAL_USAGE_DB"))
            .map(PathBuf::from)
            .unwrap_or_else(|_| runtime_dir.join("usage.db"));
        let config_path = std::env::var("PORTAL_CONFIG_PATH")
            .ok()
            .map(PathBuf::from)
            .or_else(|| {
                config
                    .portal_config_path
                    .clone()
                    .filter(|p| p.parent().is_some())
            })
            .unwrap_or_else(|| runtime_dir.join("portal_config.json"));

        let auth_store: Arc<dyn AuthStore> = match SqliteAuthStore::open(&auth_db) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!(error = %e, path = %auth_db.display(), "SQLite auth store open failed; using in-memory auth");
                Arc::new(amf_store::InMemoryAuthStore::new())
            }
        };
        let usage_store: Arc<dyn UsageStore> = match SqliteUsageStore::open(&usage_db) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!(error = %e, path = %usage_db.display(), "SQLite usage store open failed");
                Arc::new(SqliteUsageStore::open_in_memory().expect("in-memory usage store"))
            }
        };
        let obs_store: Arc<dyn ObsStore> = if env_truthy("AGENT_OBSERVABILITY_REDIS_ENABLED") {
            match RedisObsStore::from_env() {
                Ok(s) => Arc::new(s),
                Err(_) => Arc::new(InMemoryObsStore::default()),
            }
        } else {
            Arc::new(InMemoryObsStore::default())
        };
        let secrets_key =
            amf_store::secrets_key_from_env_pub(config.is_production).unwrap_or_else(|_| {
                let material = if config.is_production {
                    config.jwt.secret.as_str()
                } else {
                    "dev-secret"
                };
                amf_store::derive_secrets_key(material)
            });
        let config_store = Arc::new(
            FileConfigStore::new(config_path.clone(), secrets_key)
                .expect("file config store creation"),
        );
        let config_trait: Arc<dyn ConfigStore> = config_store.clone();

        let redis_host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "localhost".into());
        let redis_port = std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".into());
        let redis_db = std::env::var("REDIS_DB").unwrap_or_else(|_| "0".into());
        let conv_ttl = std::env::var("AGENT_CONVERSATION_TTL_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(86_400);
        let conversations: Arc<dyn ConversationStore> = match RedisConversationStore::new(
            &format!("redis://{redis_host}:{redis_port}/{redis_db}"),
            conv_ttl,
        ) {
            Ok(r) => Arc::new(ResilientConversationStore::new(r)),
            Err(_) => Arc::new(amf_store::InMemoryConversationStore::default()),
        };

        // For HTTP upstream deployments, agent memory writes/reads should target the configured memory service.
        let memory_backend: Arc<dyn amf_contract::MemoryBackend> =
            if let Some(GatewayUpstream::Http {
                client,
                base_url,
                service_key,
                ..
            }) = upstream
            {
                let mut mb = amf_distill::writer::HttpMemoryBackend::new(base_url)
                    .expect("http memory backend");
                if let Some(k) = service_key {
                    mb.set_service_key(Some(k.clone()));
                }
                let _ = client;
                Arc::new(mb)
            } else {
                backend.as_backend()
            };

        let journal = Arc::new(crate::journal::Journal::open(
            &runtime_dir.join("memory-control.sqlite"),
        ));
        // A remote AMF service runs the same write controls next to its own data.
        let memory_backend: Arc<dyn amf_contract::MemoryBackend> =
            if matches!(upstream, Some(GatewayUpstream::Http { .. })) {
                memory_backend
            } else {
                Arc::new(crate::control::ManagedBackend {
                    inner: memory_backend,
                    journal: journal.clone(),
                })
            };
        let applied_mcp = Arc::new(amf_contract::AppliedMcpRegistry::new());
        let mut state = crate::AppState::new(backend.clone(), config.clone());
        state.upstream = upstream.cloned();
        let mut agent_rt = AgentRuntime::new(AgentRuntimeDeps {
            memory_backend,
            conversation_store: conversations.clone(),
            auth_store: auth_store.clone(),
            usage_store: usage_store.clone(),
            obs_store: obs_store.clone(),
            config_store: config_trait.clone(),
        })
        .with_context_hook(Arc::new(crate::evidence::AgentEvidence {
            state,
            journal: journal.clone(),
        }))
        .with_env_llm();
        agent_rt.applied_mcp = applied_mcp.clone();
        let runtime = Arc::new(agent_rt);

        let mut portal_cfg = PortalState::from_env(
            auth_store.clone(),
            usage_store.clone(),
            obs_store.clone(),
            config_trait.clone(),
            conversations.clone(),
        );
        portal_cfg.jwt_secret = config.jwt.secret.clone();
        portal_cfg.jwt_alg = config.jwt.algorithm.clone();
        portal_cfg.jwt_audience = config.jwt.audience.clone();
        portal_cfg.is_production = config.is_production;
        portal_cfg.default_memory_service_url = config.default_memory_service_url.clone();
        portal_cfg.memory_url_allowlist = config.memory_url_allowlist.clone();
        portal_cfg.service_api_key = config.service_api_key.clone();
        portal_cfg.portal_config_path = Some(config_path);
        portal_cfg.applied_mcp = applied_mcp.clone();
        let portal_state = Arc::new(portal_cfg);

        let mut chat_cfg = ChatHttpState::new(runtime.clone(), obs_store.clone());
        chat_cfg.jwt_secret = config.jwt.secret.clone();
        chat_cfg.jwt_alg = config.jwt.algorithm.clone();
        chat_cfg.jwt_audience = config.jwt.audience.clone();
        chat_cfg.applied_mcp = applied_mcp;
        let chat_http_state = Arc::new(chat_cfg);

        let mut full_chain_inner = FullChainState::from_env();
        full_chain_inner.jwt_secret = config.jwt.secret.clone();
        full_chain_inner.jwt_alg = config.jwt.algorithm.clone();
        full_chain_inner.jwt_audience = config.jwt.audience.clone();
        full_chain_inner.auth = Some(auth_store.clone());
        full_chain_inner.obs = Some(obs_store.clone());
        let full_chain_state = Arc::new(full_chain_inner);

        Self {
            journal,
            runtime_dir,
            auth: auth_store,
            usage: usage_store,
            obs: obs_store,
            config: config_store,
            conversations,
            agent_runtime: runtime,
            portal_state,
            chat_http_state,
            full_chain_state,
        }
    }

    pub async fn bootstrap_admin_from_env(&self) {
        let Some(username) = std::env::var("AMF_BOOTSTRAP_ADMIN_USERNAME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let Some(password) = std::env::var("AMF_BOOTSTRAP_ADMIN_PASSWORD")
            .ok()
            .filter(|s| !s.is_empty())
        else {
            tracing::warn!(
                "AMF_BOOTSTRAP_ADMIN_USERNAME set without AMF_BOOTSTRAP_ADMIN_PASSWORD; skipping"
            );
            return;
        };
        let tenant_id = std::env::var("AMF_BOOTSTRAP_ADMIN_TENANT")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "admin".into());
        if let Ok(Some(user)) = self.auth.get_user(&username).await {
            if user.role != "admin" || user.tenant_id != tenant_id {
                if let Ok(updated) = self
                    .auth
                    .update_user(&username, Some(&tenant_id), Some("admin"))
                    .await
                {
                    let _ = updated;
                }
            }
        } else if let Err(e) = self
            .auth
            .create_user(&username, &password, &tenant_id, Some("admin"))
            .await
        {
            tracing::warn!(error = %e, "bootstrap admin user creation failed");
        } else {
            tracing::info!(username = %username, tenant_id = %tenant_id, "bootstrap admin user created");
        }
    }
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

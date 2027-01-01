mod byrag;
pub mod canonical;
pub mod byrag_docs;
pub mod byrag_user_sync;
mod context;
mod local;
mod planner;

pub use byrag::ByragHttpBackend;
pub use context::{
    build_context_for, build_context_for_with_timeout_ms, build_degraded_shell,
    clamp_context_retrieve_timeout_ms, clean_context_text_public, context_retrieve_timeout_ms,
    context_retrieve_timeout_ms_from, format_context, DEFAULT_BYRAG_RETRIEVE_TIMEOUT_MS,
    MAX_BYRAG_RETRIEVE_TIMEOUT_MS, MIN_BYRAG_RETRIEVE_TIMEOUT_MS,
};
pub use local::key_mapping;
pub use local::pgvector;
pub use local::text_proc;
pub use local::{
    build_neo4j_graph_statement, dual_profile_configured, embedding_timeout_ms_from, entry_expired,
    format_memory_search_event, normalize_pref_key, normalize_vector_query, LocalConfig,
    LocalFileBackend,
};
pub use planner::{
    planner_budget_ms_from, planner_enabled_from, ContextPlan, ContextPlanner,
    DEFAULT_PLANNER_BUDGET_MS, MAX_PLANNER_BUDGET_MS,
};

use amf_contract::{BackendError, ContextRequest, MemoryBackend};
use std::sync::Arc;

#[derive(Clone)]
pub enum MemoryBackendHandle {
    Local(Arc<LocalFileBackend>),
    Byrag(Arc<ByragHttpBackend>),
}

impl MemoryBackendHandle {
    pub fn as_backend(&self) -> Arc<dyn MemoryBackend> {
        match self {
            Self::Local(b) => b.clone(),
            Self::Byrag(b) => b.clone(),
        }
    }
    pub async fn build_context(
        &self,
        req: ContextRequest,
    ) -> Result<amf_contract::ContextData, BackendError> {
        build_context_for(self.as_backend().as_ref(), req).await
    }

    pub async fn build_context_with_planner(
        &self,
        mut req: ContextRequest,
        planner: &ContextPlanner,
    ) -> Result<amf_contract::ContextData, BackendError> {
        let total_budget = std::time::Duration::from_millis(context_retrieve_timeout_ms());
        let deadline = std::time::Instant::now() + total_budget;
        planner.apply(&mut req).await;
        let remaining_ms = deadline
            .checked_duration_since(std::time::Instant::now())
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        if remaining_ms < 100 {
            return Ok(build_degraded_shell(
                &req,
                "context_budget_exhausted_by_planner",
            ));
        }
        build_context_for_with_timeout_ms(self.as_backend().as_ref(), req, remaining_ms).await
    }
}

/// Resolves the effective AMF profile:
/// explicit `--profile` > `AMF_PROFILE` > `AGENT_MEMORY_BACKEND` alias > `simple`.
/// Conflicts between profile and `AGENT_MEMORY_BACKEND` warn and honor profile.
pub fn resolve_profile(cli_profile: Option<&str>) -> Result<String, String> {
    let parse = |raw: &str| -> Option<&'static str> {
        match raw.trim().to_lowercase().as_str() {
            "simple" | "file_first" | "file-first" | "file" => Some("simple"),
            "byrag" | "byrag_http" | "by_rag" | "by_rag_http" => Some("byrag"),
            _ => None,
        }
    };

    let legacy_raw = std::env::var("AGENT_MEMORY_BACKEND").ok();
    let legacy = legacy_raw
        .as_deref()
        .map(|s| parse(s).ok_or_else(|| format!("Unsupported AGENT_MEMORY_BACKEND={s:?}")))
        .transpose()?;

    let explicit = cli_profile.map(str::to_string).or_else(|| {
        std::env::var("AMF_PROFILE")
            .ok()
            .filter(|s| !s.trim().is_empty())
    });
    if let Some(exp) = explicit {
        let chosen = parse(&exp).ok_or_else(|| {
            format!("Unsupported AMF_PROFILE/--profile={exp:?} (expected simple or byrag)")
        })?;
        if let Some(l) = legacy {
            if l != chosen {
                tracing::warn!(
                    profile = chosen,
                    legacy_backend = l,
                    "AMF_PROFILE/--profile overrides conflicting AGENT_MEMORY_BACKEND"
                );
            }
        }
        return Ok(chosen.to_string());
    }

    Ok(legacy.unwrap_or("simple").to_string())
}

pub fn backend_from_env() -> Result<MemoryBackendHandle, String> {
    backend_from_profile(None)
}

/// Runtime guard for the single-authoritative-backend rule.
/// Both local `file_root` and BY_RAG HTTP settings may appear in a deployment,
/// but only one backend may be authoritative and receive writes.
pub fn ensure_single_authoritative_profile(cli_profile: Option<&str>) -> Result<String, String> {
    if dual_profile_configured() {
        tracing::warn!(
            "both local file_root and BY_RAG HTTP storage settings are configured; \
             exactly one backend is authoritative per deployment and simultaneous writes are prohibited"
        );
    }
    resolve_profile(cli_profile)
}

pub fn backend_from_profile(cli_profile: Option<&str>) -> Result<MemoryBackendHandle, String> {
    match resolve_profile(cli_profile)?.as_str() {
        "byrag" => {
            let b = ByragHttpBackend::from_env()?;
            Ok(MemoryBackendHandle::Byrag(Arc::new(b)))
        }
        _ => Ok(MemoryBackendHandle::Local(Arc::new(
            LocalFileBackend::from_env()?,
        ))),
    }
}

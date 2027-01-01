use amf_contract::{ContextData, ContextRequest, MemoryBackend};
use async_trait::async_trait;
use serde_json::Map;
use std::sync::Arc;

use crate::models::ChatRequest;

#[async_trait]
#[allow(clippy::too_many_arguments)]
pub trait ContextAssemblyHook: Send + Sync {
    async fn assemble_context(
        &self,
        backend: Arc<dyn MemoryBackend>,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        conversation_id: &str,
        last_user: &str,
        req: &ChatRequest,
        extra: &Map<String, serde_json::Value>,
    ) -> anyhow::Result<ContextData>;
}

#[derive(Default)]
pub struct DefaultContextAssembler;

#[async_trait]
impl ContextAssemblyHook for DefaultContextAssembler {
    async fn assemble_context(
        &self,
        backend: Arc<dyn MemoryBackend>,
        tenant_id: &str,
        workspace_id: &str,
        user_id: &str,
        conversation_id: &str,
        last_user: &str,
        req: &ChatRequest,
        _extra: &Map<String, serde_json::Value>,
    ) -> anyhow::Result<ContextData> {
        let ctx_req = ContextRequest {
            tenant_id: tenant_id.to_string(),
            workspace_id: workspace_id.to_string(),
            query: last_user.to_string(),
            user_id: Some(user_id.to_string()),
            conversation_id: Some(conversation_id.to_string()),
            task_id: None,
            system_prompt: req.system_prompt.clone(),
            top_k: req.stm_top_k.clamp(1, 50),
            semantic_top_k: None,
            graph_top_k: None,
            stm_last_k: 2,
            preference_limit: 50,
            include_preferences: true,
            include_stm: true,
            include_semantic: true,
            include_graph: true,
            include_wm: false,
            include_sources: false,
            fail_open: true,
            max_chars: 6000,
            max_search_queries: 2,
            actor_user_id: Some(user_id.to_string()),
            actor_role: Some("user".into()),
        };
        amf_memory_core::build_context_for(backend.as_ref(), ctx_req)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

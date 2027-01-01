use amf_contract::{ContextData, MemoryBackend};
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
        // Delegate full multi-lane assembly (WM, prefs, STM, semantic fallback queries, graph)
        // to the Python-compatible context_builder.
        let actor_role = _extra
            .get("actor_role")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        let scope = crate::context_builder::MemoryContextScope {
            tenant_id: tenant_id.to_string(),
            workspace_id: workspace_id.to_string(),
            user_id: user_id.to_string(),
            actor_id: user_id.to_string(),
            actor_role: actor_role.clone(),
            conversation_id: conversation_id.to_string(),
            stm_max_summaries: req.stm_max_summaries,
            stm_top_k: req.stm_top_k,
            stm_relevance_threshold: req.stm_relevance_threshold,
            include_semantic: true,
        };
        let scope = crate::context_builder::MemoryContextScope {
            actor_role: actor_role.clone(),
            ..scope
        };
        let cfg = serde_json::json!({"include_preferences": true});
        let history_before_last: Vec<serde_json::Value> = Vec::new();
        let mut messages = crate::context_builder::build_enhanced_context(
            backend.as_ref(),
            &scope,
            last_user,
            &history_before_last,
            req.system_prompt.as_deref().unwrap_or(""),
            &cfg,
        )
        .await;
        messages.push(serde_json::json!({"role": "user", "content": last_user}));
        let content = messages
            .iter()
            .filter(|m| m.get("role").and_then(|r| r.as_str()) == Some("system"))
            .filter_map(|m| {
                m.get("content")
                    .and_then(|c| c.as_str())
                    .map(str::to_string)
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        Ok(amf_contract::ContextData {
            messages,
            content,
            backend_calls: 0,
            prefix_stable: false,
            prompt_chars: 0,
            degraded: false,
            state: "ok".into(),
        })
    }
}

use amf_contract::{ContextData, MemoryBackend};
use async_trait::async_trait;
use serde_json::Map;
use std::sync::Arc;

use crate::models::ChatRequest;

#[async_trait]
#[allow(clippy::too_many_arguments)]
pub trait ContextAssemblyHook: Send + Sync {
    /// Runtime gateways may reuse the authenticated /context policy for a chat turn.
    async fn prepare_evidence(&self, _request: serde_json::Value) -> Option<serde_json::Value> {
        None
    }
    /// The model call completed with this assembly. Previews and failed calls have no receipt.
    async fn confirm_delivery(&self, _tenant: &str, _workspace: &str, _actor: &str, _trace: &str) {}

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
        // Three-tier assembly only (`preferences`, `semantic`, `stm`): there is
        // no `wm` or `graph` memory tier, and step-mode state lives in
        // conversation metadata. Cache-friendly order: `[persona, rules,
        // stable preferences] + [volatile semantic facts]`.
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
            ..Default::default()
        };
        let cfg = serde_json::json!({});
        let history_before_last: Vec<serde_json::Value> = Vec::new();
        // The hook has no conversation history: always the `initial` recall
        // phase (preferences + query-ranked semantic, no STM read).
        let plan = crate::context_planner::ChatContextPlan {
            include_wm: false,
            include_preferences: scope.effective_include_preferences(&cfg),
            preference_keys: Vec::new(),
            stm_last_k: scope.stm_max_summaries,
            semantic_top_k: scope.semantic_top_k,
            notes: String::new(),
        };
        let assembled = crate::context_builder::build_enhanced_context_cache_friendly(
            backend.as_ref(),
            &scope,
            last_user,
            &history_before_last,
            req.system_prompt.as_deref().unwrap_or(""),
            &cfg,
            &plan,
            crate::context_builder::TurnMemoryPhase::Initial,
            0,
        )
        .await;
        let mut messages = assembled.messages;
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
            prefix_stable: true,
            prompt_chars: 0,
            degraded: false,
            state: "ok".into(),
            stable_prefix: assembled.stable_prefix,
            dynamic_context: assembled.dynamic_context,
            ..Default::default()
        })
    }
}

#[derive(Default)]
pub struct DefaultContextAssembler;

#[async_trait]
impl ContextAssemblyHook for DefaultContextAssembler {}

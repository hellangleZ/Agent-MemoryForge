use amf_contract::MemoryBackend;
use async_trait::async_trait;
use futures::Stream;
use serde_json::Value;
use std::collections::HashMap;
use std::{pin::Pin, sync::Arc, time::Duration};
use tokio::sync::mpsc;

use crate::{
    context::{ContextAssemblyHook, DefaultContextAssembler},
    llm::OpenAICompatLlmClient,
    models::{ChatRequest, ChatResponse, ChatStreamEvent},
    registry::AgentRegistry,
    tools::ToolRegistry,
};

pub const CHAT_LLM_NOT_CONFIGURED_MESSAGE: &str =
    "LLM provider is not configured for this deployment. Ask an administrator to configure provider credentials and restart the gateway.";

pub type TokenStream = Pin<Box<dyn Stream<Item = anyhow::Result<String>> + Send>>;
pub type WorkspaceMcpCacheEntry = (String, HashMap<String, Arc<dyn crate::mcp::McpClient>>);
pub type WorkspaceMcpCacheMap = HashMap<String, WorkspaceMcpCacheEntry>;
pub type RunOwnerCacheMap = HashMap<String, Vec<(String, String)>>;

#[async_trait]
pub trait LlmClient: Send + Sync {
    async fn complete(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: f64,
    ) -> anyhow::Result<Value>;

    async fn stream(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: f64,
    ) -> anyhow::Result<TokenStream>;

    async fn complete_with_prev(
        &self,
        model: &str,
        messages: Vec<Value>,
        tools: &[Value],
        temperature: Option<f64>,
        previous_response_id: Option<&str>,
    ) -> anyhow::Result<Value> {
        let _ = (previous_response_id, temperature.is_none());
        self.complete(model, messages, tools, temperature.unwrap_or(0.2))
            .await
    }
}

#[derive(Clone)]
pub struct AgentRuntimeDeps {
    pub memory_backend: Arc<dyn MemoryBackend>,
    pub conversation_store: Arc<dyn amf_store::ConversationStore>,
    pub auth_store: Arc<dyn amf_store::AuthStore>,
    pub usage_store: Arc<dyn amf_store::UsageStore>,
    pub obs_store: Arc<dyn amf_store::ObsStore>,
    pub config_store: Arc<dyn amf_store::ConfigStore>,
}

pub struct AgentRuntime {
    pub deps: AgentRuntimeDeps,
    pub agents: Arc<AgentRegistry>,
    pub tools: Arc<ToolRegistry>,
    pub context_hook: Arc<dyn ContextAssemblyHook>,
    pub llm: Option<Arc<dyn LlmClient>>,
    pub http: reqwest::Client,
    /// Workspace MCP server client cache keyed by `(tenant_id, workspace_id)` and config fingerprint.
    pub workspace_mcp_cache: Arc<parking_lot::Mutex<WorkspaceMcpCacheMap>>,
    /// Custom workspace tool handlers registered programmatically (used by tests and custom callers).
    pub run_owner_cache: Arc<parking_lot::Mutex<RunOwnerCacheMap>>,
    /// Non-streaming LLM invoker for explicit `run_turn_with_call` callers.
    pub conversation_store: Arc<crate::conversation::CompatConversationStore>,
    /// Workspace MCP configs activated via `/portal/v1/workspace/apply`.
    pub applied_mcp: Arc<amf_contract::AppliedMcpRegistry>,
}

impl Clone for AgentRuntime {
    fn clone(&self) -> Self {
        Self {
            deps: self.deps.clone(),
            agents: self.agents.clone(),
            tools: self.tools.clone(),
            context_hook: self.context_hook.clone(),
            llm: self.llm.clone(),
            http: self.http.clone(),
            workspace_mcp_cache: self.workspace_mcp_cache.clone(),
            run_owner_cache: self.run_owner_cache.clone(),
            conversation_store: self.conversation_store.clone(),
            applied_mcp: self.applied_mcp.clone(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ChatCallContext {
    pub tenant_id: String,
    pub workspace_id: String,
    pub user_role: Option<String>,
    pub actor_role: Option<String>,
    pub trace_id: Option<String>,
    pub request_id: Option<String>,
    pub headers: std::collections::HashMap<String, String>,
}

pub struct ChatExecution {
    pub response: ChatResponse,
    pub http_status: u16,
    pub error_detail: Option<Value>,
    pub streamed_tokens: bool,
}

impl ChatExecution {
    pub(crate) fn ok(resp: ChatResponse) -> Self {
        Self {
            response: resp,
            http_status: 200,
            error_detail: None,
            streamed_tokens: false,
        }
    }
}

impl AgentRuntime {
    pub fn new(deps: AgentRuntimeDeps) -> Self {
        let conversation_store = crate::conversation::CompatConversationStore::new(Some(
            deps.conversation_store.clone(),
        ));
        Self {
            deps,
            agents: Arc::new(AgentRegistry::new()),
            tools: Arc::new(ToolRegistry::new()),
            context_hook: Arc::new(DefaultContextAssembler),
            llm: None,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(1200))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
            workspace_mcp_cache: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            run_owner_cache: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            conversation_store,
            applied_mcp: Arc::new(amf_contract::AppliedMcpRegistry::new()),
        }
    }

    pub fn with_env_llm(mut self) -> Self {
        if self.llm.is_none() {
            if let Some(client) = OpenAICompatLlmClient::from_env() {
                self.llm = Some(Arc::new(client));
            }
        }
        self
    }

    pub fn with_llm(mut self, llm: Arc<dyn LlmClient>) -> Self {
        self.llm = Some(llm);
        self
    }

    pub fn with_context_hook(mut self, hook: Arc<dyn ContextAssemblyHook>) -> Self {
        self.context_hook = hook;
        self
    }

    pub fn default_model(&self) -> String {
        std::env::var("OPENAI_MODEL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| {
                std::env::var("AZURE_OPENAI_DEPLOYMENT")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .or_else(|| std::env::var("AZURE_OPENAI_MODEL").ok())
            .unwrap_or_else(|| "gpt-4o-mini".into())
    }

    pub async fn chat(&self, req: ChatRequest, ctx: ChatCallContext) -> ChatResponse {
        self.chat_with_meta(req, ctx).await.response
    }

    pub async fn chat_with_meta(&self, req: ChatRequest, ctx: ChatCallContext) -> ChatExecution {
        self.run_turn(req, ctx, None).await
    }

    pub async fn chat_stream(
        &self,
        req: ChatRequest,
        ctx: ChatCallContext,
    ) -> Pin<Box<dyn Stream<Item = ChatStreamEvent> + Send>> {
        let (tx, rx) = mpsc::channel::<ChatStreamEvent>(128);
        let rt = self.clone();
        tokio::spawn(async move {
            let exec = rt.run_turn(req, ctx, Some(tx.clone())).await;
            if exec.response.status != "success" {
                let err_text = exec
                    .response
                    .error
                    .clone()
                    .unwrap_or_else(|| "chat failed".into());
                let detail = exec
                    .error_detail
                    .unwrap_or_else(|| Value::String("chat failed".into()));
                let _ = tx
                    .send(ChatStreamEvent::Error {
                        detail: if detail.is_string() {
                            Value::String("chat failed".into())
                        } else {
                            detail
                        },
                        error: Some(err_text),
                    })
                    .await;
            }
            let _ = tx.send(ChatStreamEvent::Done).await;
        });
        Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
    }
}

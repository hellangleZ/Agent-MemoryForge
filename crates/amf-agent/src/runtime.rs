use amf_contract::MemoryBackend;
use async_trait::async_trait;
use futures::Stream;
use serde_json::Value;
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
}

impl ChatExecution {
    pub(crate) fn ok(resp: ChatResponse) -> Self {
        Self {
            response: resp,
            http_status: 200,
            error_detail: None,
        }
    }
}

impl AgentRuntime {
    pub fn new(deps: AgentRuntimeDeps) -> Self {
        Self {
            deps,
            agents: Arc::new(AgentRegistry::new()),
            tools: Arc::new(ToolRegistry::new()),
            context_hook: Arc::new(DefaultContextAssembler),
            llm: None,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(60))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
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
            if exec.http_status != 200 || exec.response.status != "success" {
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
                        detail,
                        error: Some(err_text),
                    })
                    .await;
                let _ = tx.send(ChatStreamEvent::Done).await;
            }
        });
        Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))
    }
}

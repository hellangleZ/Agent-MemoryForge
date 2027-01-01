use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

use crate::{
    llm::OpenAICompatLlmClient,
    models::{ChatMessage, ChatRequest, ChatResponse, ChatStreamEvent},
    runtime::{
        AgentRuntime, ChatCallContext, ChatExecution, LlmClient, CHAT_LLM_NOT_CONFIGURED_MESSAGE,
    },
};

fn now_s() -> f64 {
    chrono::Utc::now().timestamp_micros() as f64 / 1_000_000.0
}

fn tool_defs_responses_style() -> Vec<Value> {
    vec![
        json!({"type": "function", "name": "search_semantic_memories", "description": "Search durable project/semantic memories.", "parameters": {"type": "object", "properties": {"query": {"type": "string"}, "top_k": {"type": "integer"}}, "required": ["query"]}}),
        json!({"type": "function", "name": "retrieve_stm_summaries", "description": "Retrieve recent STM conversation summaries.", "parameters": {"type": "object", "properties": {"last_k": {"type": "integer"}, "conversation_id": {"type": "string"}}, "required": []}}),
        json!({"type": "function", "name": "retrieve_ltm_preferences", "description": "Retrieve user preferences.", "parameters": {"type": "object", "properties": {"key": {"type": "string"}}, "required": []}}),
        json!({"type": "function", "name": "search_graph_memories", "description": "Search knowledge-graph relations.", "parameters": {"type": "object", "properties": {"query": {"type": "string"}, "top_k": {"type": "integer"}}, "required": ["query"]}}),
    ]
}

fn to_chat_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            if t.get("function").is_some() {
                t.clone()
            } else {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.get("name").cloned().unwrap_or(Value::Null),
                        "description": t.get("description").cloned().unwrap_or(json!("")),
                        "parameters": t.get("parameters").cloned().unwrap_or_else(|| json!({"type": "object", "properties": {}})),
                    }
                })
            }
        })
        .collect()
}

async fn emit_meta(tx: &Option<mpsc::Sender<ChatStreamEvent>>, conv_id: &str, trace_id: &str) {
    if let Some(tx) = tx {
        let _ = tx
            .send(ChatStreamEvent::Meta {
                conversation_id: conv_id.to_string(),
                trace_id: trace_id.to_string(),
            })
            .await;
    }
}

fn trace_of(ctx: &ChatCallContext) -> String {
    ctx.trace_id
        .clone()
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
}

fn extract_first_message(completion: &Value) -> Value {
    if let Some(msg) = completion
        .get("choices")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("message"))
    {
        return msg.clone();
    }
    if let Some(text) = completion.get("output_text").and_then(|v| v.as_str()) {
        return json!({"role": "assistant", "content": text});
    }
    json!({"role": "assistant", "content": ""})
}

impl AgentRuntime {
    pub(crate) async fn run_turn(
        &self,
        req: ChatRequest,
        ctx: ChatCallContext,
        events_tx: Option<mpsc::Sender<ChatStreamEvent>>,
    ) -> ChatExecution {
        let raw_conv_id = req
            .conversation_id
            .clone()
            .unwrap_or_else(|| format!("conv_{}", uuid::Uuid::new_v4().simple()));
        let trace_id = trace_of(&ctx);
        let conv_id = match amf_store::validate_private_id(&raw_conv_id) {
            Ok(id) => id,
            Err(msg) => {
                emit_meta(&events_tx, &raw_conv_id, &trace_id).await;
                return ChatExecution {
                    response: ChatResponse::error(&raw_conv_id, Some(trace_id), &msg),
                    http_status: 422,
                    error_detail: Some(Value::String(msg)),
                };
            }
        };
        emit_meta(&events_tx, &conv_id, &trace_id).await;
        if req.messages.is_empty() {
            return ChatExecution::ok(ChatResponse::error(
                &conv_id,
                Some(trace_id),
                "messages must not be empty",
            ));
        }
        let last_user = req
            .messages
            .iter()
            .rev()
            .find(|m| m.role == "user")
            .and_then(|m| m.content.clone());
        let Some(last_user) = last_user.filter(|s| !s.trim().is_empty()) else {
            return ChatExecution::ok(ChatResponse::error(
                &conv_id,
                Some(trace_id),
                "last user message not found",
            ));
        };
        let store_conv_id = format!(
            "{}:{}:{}:{}",
            ctx.tenant_id, ctx.workspace_id, req.user_id, conv_id
        );
        let max_rounds: usize = std::env::var("AGENT_GATEWAY_HISTORY_ROUNDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(10);
        let persisted = self
            .deps
            .conversation_store
            .get_recent_for_user(&store_conv_id, &req.user_id, (max_rounds * 2).max(1))
            .await
            .ok()
            .flatten();
        let persisted_messages: Vec<Value> = persisted
            .as_ref()
            .map(|p| p.messages.clone())
            .unwrap_or_default();
        let mut metadata: Map<String, Value> = persisted
            .as_ref()
            .map(|p| p.metadata.clone())
            .unwrap_or_default();
        let prior_assistant = persisted_messages
            .iter()
            .filter(|m| m.get("role").and_then(|v| v.as_str()) == Some("assistant"))
            .count() as i64;
        let prior_turn_count = metadata
            .get("chat_turn_count")
            .and_then(|v| v.as_i64())
            .unwrap_or(0)
            .max(prior_assistant);
        let next_round_id = (prior_turn_count + 1).max(1);
        metadata.insert("chat_turn_count".into(), Value::from(next_round_id));
        metadata.insert("user_id".into(), Value::String(req.user_id.clone()));
        let mut merged_messages = persisted_messages.clone();
        let incoming_vals: Vec<Value> = req.messages.iter().map(|m| m.to_value()).collect();
        merged_messages.extend(incoming_vals.clone());
        let est_input = amf_store::estimate_tokens_value(&incoming_vals);
        if let Ok(decision) = self
            .deps
            .usage_store
            .check_quota(
                &ctx.tenant_id,
                &ctx.workspace_id,
                &req.user_id,
                est_input,
                None,
            )
            .await
        {
            if !decision.allowed {
                let detail = json!({
                    "error": "quota_exceeded",
                    "message": "Monthly token quota exceeded",
                    "month": decision.month,
                    "used_tokens": decision.used_tokens,
                    "estimated_tokens": decision.estimated_tokens,
                    "monthly_token_quota": decision.monthly_token_quota,
                    "remaining_tokens": decision.remaining_tokens,
                });
                let _ = self
                    .deps
                    .obs_store
                    .record_audit(amf_store::AuditEvent {
                        ts_s: now_s(),
                        tenant_id: ctx.tenant_id.clone(),
                        workspace_id: ctx.workspace_id.clone(),
                        actor: req.user_id.clone(),
                        action: "chat.quota_blocked".into(),
                        resource: format!("agent:{}", req.agent),
                        ok: false,
                        detail: Some(detail.as_object().cloned().unwrap_or_default()),
                    })
                    .await;
                return ChatExecution {
                    response: ChatResponse {
                        status: "error".into(),
                        conversation_id: conv_id,
                        trace_id: Some(trace_id),
                        answer: None,
                        messages: Vec::new(),
                        error: Some("Monthly token quota exceeded".into()),
                    },
                    http_status: 429,
                    error_detail: Some(detail),
                };
            }
        }
        let _ = self
            .deps
            .obs_store
            .record_audit(amf_store::AuditEvent {
                ts_s: now_s(),
                tenant_id: ctx.tenant_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                actor: req.user_id.clone(),
                action: "chat.request".into(),
                resource: format!("agent:{}", req.agent),
                ok: true,
                detail: Some(Map::from_iter([
                    ("trace_id".into(), json!(trace_id)),
                    ("conversation_id".into(), json!(store_conv_id)),
                    ("agent".into(), json!(req.agent)),
                ])),
            })
            .await;
        let cfg = self
            .deps
            .config_store
            .load()
            .await
            .unwrap_or_else(|_| json!({}));
        let agent_def = self
            .agents
            .resolve(&req.agent, &cfg, &ctx.tenant_id, &ctx.workspace_id);
        let mut system_prompt = cfg
            .get("tenant_workspace_system_prompts")
            .and_then(|v| v.get(&ctx.tenant_id))
            .and_then(|v| v.get(&ctx.workspace_id))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        if let Some(def) = &agent_def {
            if def.custom && !def.system_prompt.trim().is_empty() {
                system_prompt = def.system_prompt.clone();
            }
        }
        if let Some(custom) = req
            .system_prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            system_prompt = custom.to_string();
        }
        if system_prompt.is_empty() {
            system_prompt = "You are a helpful business agent.".into();
        }
        let memory_text = match self
            .context_hook
            .assemble_context(
                self.deps.memory_backend.clone(),
                &ctx.tenant_id,
                &ctx.workspace_id,
                &req.user_id,
                &conv_id,
                &last_user,
                &req,
                &Map::new(),
            )
            .await
        {
            Ok(data) if !data.content.trim().is_empty() => data.content,
            _ => String::new(),
        };
        let llm_client = match self.resolve_llm_client().await {
            Some(c) => c,
            None => {
                let _ = self
                    .deps
                    .obs_store
                    .record_audit(amf_store::AuditEvent {
                        ts_s: now_s(),
                        tenant_id: ctx.tenant_id.clone(),
                        workspace_id: ctx.workspace_id.clone(),
                        actor: req.user_id.clone(),
                        action: "chat.error".into(),
                        resource: format!("agent:{}", req.agent),
                        ok: false,
                        detail: Some(Map::from_iter([
                            ("trace_id".into(), json!(trace_id)),
                            ("error".into(), json!("llm_provider_not_configured")),
                        ])),
                    })
                    .await;
                return ChatExecution::ok(ChatResponse::error(
                    &conv_id,
                    Some(trace_id),
                    CHAT_LLM_NOT_CONFIGURED_MESSAGE,
                ));
            }
        };
        let mut prompt_messages: Vec<Value> = Vec::new();
        let mut sys_content = system_prompt;
        if !memory_text.is_empty() {
            sys_content.push_str("\n\nMemory context:\n");
            sys_content.push_str(&memory_text);
        }
        prompt_messages.push(json!({"role": "system", "content": sys_content}));
        for m in &persisted_messages {
            let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(role, "user" | "assistant" | "tool") {
                prompt_messages.push(m.clone());
            }
        }
        prompt_messages.extend(incoming_vals.clone());
        let tools = self.tool_payloads_for_turn(&req);
        let max_turns = req.max_tool_turns.clamp(1, 32) as usize;
        let mut answer_text: Option<String> = None;
        for _turn in 0..max_turns {
            let completion = match llm_client
                .complete(
                    &self.default_model(),
                    prompt_messages.clone(),
                    &tools,
                    req.temperature,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    let _ = self
                        .deps
                        .obs_store
                        .record_audit(amf_store::AuditEvent {
                            ts_s: now_s(),
                            tenant_id: ctx.tenant_id.clone(),
                            workspace_id: ctx.workspace_id.clone(),
                            actor: req.user_id.clone(),
                            action: "chat.error".into(),
                            resource: format!("agent:{}", req.agent),
                            ok: false,
                            detail: Some(Map::from_iter([
                                ("trace_id".into(), json!(trace_id)),
                                ("error".into(), json!(e.to_string())),
                            ])),
                        })
                        .await;
                    return ChatExecution::ok(ChatResponse::error(
                        &conv_id,
                        Some(trace_id),
                        e.to_string(),
                    ));
                }
            };
            let message = extract_first_message(&completion);
            let tool_calls = message
                .get("tool_calls")
                .and_then(|t| t.as_array())
                .cloned()
                .unwrap_or_default();
            if tool_calls.is_empty() {
                let text = message
                    .get("content")
                    .and_then(|c| match c {
                        Value::String(s) => Some(s.clone()),
                        other if other.is_object() || other.is_array() => Some(other.to_string()),
                        _ => None,
                    })
                    .unwrap_or_default();
                answer_text = Some(text);
                break;
            }
            prompt_messages.push(message.clone());
            for tc in &tool_calls {
                let id = tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("call_1")
                    .to_string();
                let func = tc.get("function").cloned().unwrap_or_else(|| json!({}));
                let name = func
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let args_raw = func
                    .get("arguments")
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}");
                let args: Value = serde_json::from_str(args_raw).unwrap_or_else(|_| json!({}));
                if let Some(ref tx) = events_tx {
                    let _ = tx
                        .send(ChatStreamEvent::Tool(Map::from_iter([
                            ("event".into(), json!("tool.start")),
                            ("tool_name".into(), json!(name)),
                            ("tool_call_id".into(), json!(id)),
                            ("ts_s".into(), json!(now_s())),
                        ])))
                        .await;
                }
                let result_val = self
                    .execute_tool(&name, args, &ctx, &req, &conv_id)
                    .await
                    .unwrap_or_else(|e| json!({"error": e.to_string()}));
                if let Some(ref tx) = events_tx {
                    let _ = tx
                        .send(ChatStreamEvent::Tool(Map::from_iter([
                            ("event".into(), json!("tool.end")),
                            ("tool_name".into(), json!(name)),
                            ("tool_call_id".into(), json!(id)),
                            ("ts_s".into(), json!(now_s())),
                        ])))
                        .await;
                }
                prompt_messages.push(json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": result_val.to_string(),
                }));
            }
        }
        let Some(answer) = answer_text else {
            return ChatExecution::ok(ChatResponse::error(&conv_id, Some(trace_id), "chat failed"));
        };
        let mut final_messages: Vec<ChatMessage> = merged_messages
            .iter()
            .filter_map(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
            .collect();
        final_messages.push(ChatMessage::text("assistant", &answer));
        let mut stored_messages = merged_messages.clone();
        stored_messages.push(json!({"role": "assistant", "content": answer}));
        let _ = self
            .deps
            .conversation_store
            .put(&store_conv_id, &req.user_id, &stored_messages, &metadata)
            .await;
        let output_tokens = amf_store::estimate_tokens(&answer);
        if let Ok(ev) = self
            .deps
            .usage_store
            .record_usage(
                &ctx.tenant_id,
                &ctx.workspace_id,
                &req.user_id,
                &req.agent,
                &self.default_model(),
                est_input,
                output_tokens,
                "success",
                Some(&trace_id),
            )
            .await
        {
            let _ = self
                .deps
                .obs_store
                .record_metric(amf_store::MetricPoint {
                    ts_s: now_s(),
                    tenant_id: ctx.tenant_id.clone(),
                    workspace_id: ctx.workspace_id.clone(),
                    name: "chat.tokens".into(),
                    value: ev.total_tokens as f64,
                    tags: Map::from_iter([("agent".into(), json!(req.agent))]),
                })
                .await;
        }

        // Emit tokens and Done AFTER conversation persistence + usage write, matching Python's
        // `chat_stream` which emits `done` only after `chat()` (and `store.put`) returns.
        if let Some(ref tx) = events_tx {
            let chars: Vec<char> = answer.chars().collect();
            let mut i = 0;
            while i < chars.len() {
                let end = (i + 24).min(chars.len());
                let chunk: String = chars[i..end].iter().collect();
                if tx
                    .send(ChatStreamEvent::Token { text: chunk })
                    .await
                    .is_err()
                {
                    break;
                }
                i = end;
            }
            let _ = tx.send(ChatStreamEvent::Done).await;
        }
        let _ = self
            .deps
            .obs_store
            .record_audit(amf_store::AuditEvent {
                ts_s: now_s(),
                tenant_id: ctx.tenant_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                actor: req.user_id.clone(),
                action: "chat.success".into(),
                resource: format!("agent:{}", req.agent),
                ok: true,
                detail: Some(Map::from_iter([
                    ("trace_id".into(), json!(trace_id)),
                    ("agent".into(), json!(req.agent)),
                    ("conversation_id".into(), json!(conv_id)),
                ])),
            })
            .await;
        let distill_settings = amf_distill::DistillSettings::from_env();
        if distill_settings.enabled {
            let tenant_c = ctx.tenant_id.clone();
            let ws_c = ctx.workspace_id.clone();
            let uid_c = req.user_id.clone();
            let conv_c = conv_id.clone();
            let last_user_c = last_user.clone();
            let answer_c = answer.clone();
            let trace_c = trace_id.clone();
            let all_for_chunk = stored_messages.clone();
            let enqueue_fut = async move {
                let every_n: i64 = std::env::var("MEMORY_DISTILL_EVERY_N_ROUNDS")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1)
                    .max(1);
                if next_round_id % every_n != 0 {
                    return;
                }
                let chunk_len = (every_n as usize * 2).min(all_for_chunk.len());
                let mut chunk: Vec<Map<String, Value>> = all_for_chunk
                    [all_for_chunk.len() - chunk_len..]
                    .iter()
                    .filter_map(|v| v.as_object().cloned())
                    .collect();
                if chunk.len() % 2 != 0 && chunk.len() > 1 {
                    chunk.remove(0);
                }
                let job = amf_distill::new_job(
                    &tenant_c,
                    &ws_c,
                    &uid_c,
                    &conv_c,
                    next_round_id,
                    chunk,
                    &last_user_c,
                    &answer_c,
                    None,
                    Some(every_n),
                    Some(trace_c),
                    true,
                );
                if let Err(e) = amf_distill::enqueue_distill_job(&distill_settings, &job).await {
                    tracing::warn!(error = %e, "distill enqueue failed");
                }
            };
            // Python enqueues inline inside a try/except fail-open block; bound the Redis
            // roundtrip so an unreachable Redis never blocks the chat response.
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), enqueue_fut).await;
        }
        ChatExecution::ok(ChatResponse {
            status: "success".into(),
            conversation_id: conv_id,
            trace_id: Some(trace_id),
            answer: Some(answer),
            messages: final_messages,
            error: None,
        })
    }

    async fn resolve_llm_client(&self) -> Option<std::sync::Arc<dyn LlmClient>> {
        if let Some(ref llm) = self.llm {
            return Some(llm.clone());
        }
        OpenAICompatLlmClient::from_env()
            .map(|c| std::sync::Arc::new(c) as std::sync::Arc<dyn LlmClient>)
    }

    fn tool_payloads_for_turn(&self, req: &ChatRequest) -> Vec<Value> {
        if req.max_tool_turns <= 0 {
            return Vec::new();
        }
        let mut out = tool_defs_responses_style();
        for def in self.tools.list() {
            out.push(json!({
                "type": "function",
                "name": def.name,
                "description": def.description,
                "parameters": def.input_schema,
            }));
        }
        let style = std::env::var("OPENAI_API_STYLE")
            .or_else(|_| std::env::var("LLM_API_STYLE"))
            .unwrap_or_else(|_| "auto".into())
            .to_ascii_lowercase();
        if style == "chat" {
            to_chat_tools(&out)
        } else {
            out
        }
    }

    async fn execute_tool(
        &self,
        name: &str,
        args: Value,
        ctx: &ChatCallContext,
        req: &ChatRequest,
        conv_id: &str,
    ) -> anyhow::Result<Value> {
        let actor_role = ctx.actor_role.clone().unwrap_or_else(|| "user".into());
        let clean_name = name.split('.').next_back().unwrap_or(name);
        match clean_name {
            "search_semantic_memories" | "search_graph_memories" => {
                let query = args
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let top_k = args.get("top_k").and_then(|v| v.as_i64()).unwrap_or(5);
                let tiers = if clean_name == "search_graph_memories" {
                    Some(vec!["graph".into()])
                } else {
                    Some(vec!["semantic".into()])
                };
                self.deps
                    .memory_backend
                    .search(amf_contract::SearchRequest {
                        tenant_id: ctx.tenant_id.clone(),
                        workspace_id: ctx.workspace_id.clone(),
                        query,
                        top_k,
                        tiers,
                        scopes: None,
                        memory_kinds: None,
                        path_prefixes: None,
                        actor_user_id: Some(req.user_id.clone()),
                        actor_role: Some(actor_role),
                    })
                    .await
                    .map_err(|e| anyhow::anyhow!("{e}"))
            }
            "retrieve_stm_summaries" => self
                .deps
                .memory_backend
                .read(amf_contract::ReadRequest {
                    tenant_id: ctx.tenant_id.clone(),
                    workspace_id: ctx.workspace_id.clone(),
                    tier: "stm".into(),
                    conversation_id: args
                        .get("conversation_id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| Some(conv_id.to_string())),
                    task_id: None,
                    user_id: Some(req.user_id.clone()),
                    key: None,
                    query: None,
                    limit: args.get("last_k").and_then(|v| v.as_i64()).or(Some(5)),
                    top_k: None,
                    scopes: None,
                    actor_user_id: Some(req.user_id.clone()),
                    actor_role: Some(actor_role),
                })
                .await
                .map_err(|e| anyhow::anyhow!("{e}")),
            "retrieve_ltm_preferences" => self
                .deps
                .memory_backend
                .read(amf_contract::ReadRequest {
                    tenant_id: ctx.tenant_id.clone(),
                    workspace_id: ctx.workspace_id.clone(),
                    tier: "preferences".into(),
                    conversation_id: None,
                    task_id: None,
                    user_id: Some(req.user_id.clone()),
                    key: args.get("key").and_then(|v| v.as_str()).map(str::to_string),
                    query: None,
                    limit: Some(50),
                    top_k: None,
                    scopes: None,
                    actor_user_id: Some(req.user_id.clone()),
                    actor_role: Some(actor_role),
                })
                .await
                .map_err(|e| anyhow::anyhow!("{e}")),
            _ => {
                if let Some((_def, handler)) = self.tools.get(name) {
                    handler.call(args).await
                } else {
                    Ok(json!({"status": "skipped", "tool": name}))
                }
            }
        }
    }
}

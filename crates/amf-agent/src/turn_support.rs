use amf_contract::WriteRequest;
use once_cell::sync::Lazy;
use regex::Regex;
use serde_json::{json, Map, Value};

static SK_SYNTH: Lazy<Regex> = Lazy::new(|| Regex::new(r"(?i)(FAKE_MEMORY|memory_test_marker|bulk_pref_|semantic_bulk_)").unwrap());
fn contains_synthetic(s: &str) -> bool { SK_SYNTH.is_match(s) }

fn history_before_conv_last_user(history: &[Value], last_user: &str) -> Vec<Value> {
    let idx = history
        .iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"));
    match idx {
        Some(i) => history[..i].to_vec(),
        None => {
            let _ = last_user;
            history.to_vec()
        }
    }
}

async fn backend_prefs(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
) -> Map<String, Value> {
    backend
        .read(amf_contract::ReadRequest {
            tenant_id: tenant_id.to_string(),
            workspace_id: workspace_id.to_string(),
            tier: "preferences".into(),
            conversation_id: None,
            task_id: None,
            user_id: Some(user_id.to_string()),
            key: None,
            query: None,
            limit: Some(200),
            top_k: None,
            scopes: None,
            actor_user_id: Some(actor_id.to_string()),
            actor_role: Some(actor_role.to_string()),
        })
        .await
        .ok()
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

use std::sync::Arc;

use crate::context_builder::{self, MemoryContextScope};
use crate::llm::OpenAICompatLlmClient;
use crate::models::{ChatMessage, ChatRequest, ChatResponse};
use crate::registry::AgentDefinition;
use crate::runtime::{AgentRuntime, ChatCallContext, LlmClient};
use crate::tools_bridge::{execute_core_memory_tool, ToolBinding};
use crate::util::{now_s, py_str};

pub(crate) fn estimate_optional_system_tokens(
    cfg: &Value,
    ctx: &ChatCallContext,
    _user_id: &str,
) -> i64 {
    let prompt = cfg
        .get("tenant_workspace_system_prompts")
        .and_then(|v| v.get(&ctx.tenant_id))
        .and_then(|v| v.get(&ctx.workspace_id))
        .and_then(Value::as_str)
        .unwrap_or("");
    if prompt.is_empty() {
        0
    } else {
        amf_store::estimate_tokens(prompt) + 1
    }
}

pub(crate) fn merged_steps_last_user_index(msgs: &[Value]) -> Option<usize> {
    msgs.iter()
        .rposition(|m| m.get("role").and_then(Value::as_str) == Some("user"))
}

pub(crate) fn redact_error_text(raw: &str) -> String {
    let redacted = amf_store::redact_value(&Value::String(raw.to_string()), 500);
    match redacted {
        Value::String(s) => s.replace("OPENAI_API_KEY", "[redacted]").replace("AZURE_OPENAI_API_KEY", "[redacted]"),
        _ => "chat failed".into(),
    }
}

pub(crate) enum ToolBindingRef {
    Memory,
    Custom(Arc<dyn crate::ToolHandler>),
    Mcp { client: Arc<dyn crate::mcp::McpClient>, tool_name: String },
}

pub(crate) fn turn_tools_to_refs(
    map: &std::collections::HashMap<String, ToolBinding>,
    _backend: &Arc<dyn amf_contract::MemoryBackend>,
    _tools: &crate::ToolRegistry,
) -> std::collections::HashMap<String, ToolBindingRef> {
    map.iter()
        .map(|(k, v)| {
            let r = match v {
                ToolBinding::Memory => ToolBindingRef::Memory,
                ToolBinding::Custom(h) => ToolBindingRef::Custom(h.clone()),
                ToolBinding::Mcp { client, tool_name } => ToolBindingRef::Mcp {
                    client: client.clone(),
                    tool_name: tool_name.clone(),
                },
            };
            (k.clone(), r)
        })
        .collect()
}

pub(crate) async fn run_tool_by_ref(
    map: &std::collections::HashMap<String, ToolBindingRef>,
    backend: &Arc<dyn amf_contract::MemoryBackend>,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_role: &str,
    conv_id: &str,
    name: &str,
    args: &Value,
) -> anyhow::Result<Value> {
    if let Some(binding) = map.get(name) {
        match binding {
            ToolBindingRef::Memory => {
                return execute_core_memory_tool(
                    backend.as_ref(),
                    tenant_id,
                    workspace_id,
                    user_id,
                    actor_role,
                    conv_id,
                    name,
                    args,
                )
                .await;
            }
            ToolBindingRef::Custom(h) => return h.call(args.clone()).await,
            ToolBindingRef::Mcp { client, tool_name } => {
                return client.call_tool(tool_name, args.clone()).await;
            }
        }
    }
    Ok(json!({"status": "error", "error": format!("Tool not found: {name}")}))
}

pub(crate) fn chat_streaming_for_turn(is_stream: bool, tools_empty: bool) -> bool {
    if !is_stream || !crate::util::env_bool("AGENT_GATEWAY_LLM_STREAMING", true) {
        return false;
    }
    if !tools_empty {
        return crate::util::env_bool("AGENT_GATEWAY_STREAM_WITH_TOOLS", false);
    }
    true
}

impl AgentRuntime {
    pub(crate) fn model_name_env(&self) -> String {
        self.default_model()
    }

    pub(crate) async fn resolve_llm_client(&self) -> Option<Arc<dyn LlmClient>> {
        if let Some(ref c) = self.llm {
            return Some(c.clone());
        }
        OpenAICompatLlmClient::from_env().map(|c| Arc::new(c) as Arc<dyn LlmClient>)
    }

    pub(crate) fn resolve_streaming_client(&self, _model: &str) -> Option<Arc<dyn LlmClient>> {
        if let Some(ref c) = self.llm {
            return Some(c.clone());
        }
        OpenAICompatLlmClient::from_env().map(|c| Arc::new(c) as Arc<dyn LlmClient>)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn finish_local_answer(
        &self,
        ctx: &ChatCallContext,
        req: &ChatRequest,
        conv_id: &str,
        store_conv_id: &str,
        trace_id: &str,
        merged_messages: &mut Vec<Value>,
        metadata: &mut Map<String, Value>,
        answer: &str,
        _record_info: Option<(&str,)>,
        _step_meta: Option<&str>,
    ) -> crate::runtime::ChatExecution {
        merged_messages.push(json!({"role": "assistant", "content": answer}));
        let _ = self
            .conversation_store
            .put(store_conv_id, &req.user_id, merged_messages, metadata)
            .await;
        self.record_usage_success(
            ctx,
            &req.user_id,
            &req.agent,
            &self.model_name_env(),
            context_builder::estimate_message_tokens(merged_messages),
            answer,
            trace_id,
        )
        .await;
        crate::runtime::ChatExecution {
            response: ChatResponse {
                status: "success".into(),
                conversation_id: conv_id.to_string(),
                trace_id: Some(trace_id.to_string()),
                answer: Some(answer.to_string()),
                messages: merged_messages
                    .iter()
                    .filter_map(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
                    .collect(),
                error: None,
            },
            http_status: 200,
            error_detail: None,
            streamed_tokens: false,
        }
    }

    pub(crate) async fn store_preference_for_user(
        &self,
        ctx: &ChatCallContext,
        user_id: &str,
        key: &str,
        value: &Value,
        trace_id: &str,
        item: &Map<String, Value>,
    ) -> anyhow::Result<Value> {
        let role = ctx.user_role.as_deref().unwrap_or("user");
        let res = self
            .deps
            .memory_backend
            .write(WriteRequest {
                tenant_id: ctx.tenant_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                tier: "preferences".into(),
                scope: "user".into(),
                content: py_str(Some(value)),
                metadata: Map::from_iter([
                    ("key".into(), json!(key)),
                    ("value".into(), value.clone()),
                    ("user_id".into(), json!(user_id)),
                ]),
                target: None,
                conversation_id: None,
                task_id: None,
                user_id: Some(user_id.into()),
                key: Some(key.into()),
                value: Some(value.clone()),
                subject: None,
                relation: None,
                obj: None,
                state: None,
                ttl_s: None,
                actor_user_id: Some(user_id.into()),
                actor_role: Some(role.into()),
            })
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.detail))?;
        self.emit_audit(
            ctx,
            user_id,
            "preference.store",
            &format!("ltm_preference:{key}"),
            true,
            &json!({
                "trace_id": trace_id,
                "source": item.get("source").and_then(Value::as_str).unwrap_or("pending_confirm"),
                "confidence": item.get("confidence").cloned().unwrap_or(json!(0.85)),
                "confirmed": true,
            }),
        )
        .await;
        Ok(res)
    }

    pub(crate) async fn record_usage_success(
        &self,
        ctx: &ChatCallContext,
        user_id: &str,
        agent_id: &str,
        model: &str,
        est_input: i64,
        answer: &str,
        trace_id: &str,
    ) {
        let out_tokens = context_builder::estimate_message_tokens(&[json!({
            "role": "assistant",
            "content": answer,
        })])
        .max(1);
        if let Ok(ev) = self
            .deps
            .usage_store
            .record_usage(
                &ctx.tenant_id,
                &ctx.workspace_id,
                user_id,
                agent_id,
                model,
                est_input,
                out_tokens,
                "success",
                Some(trace_id),
            )
            .await
        {
            self.emit_metric(
                ctx,
                "chat.tokens",
                ev.total_tokens as f64,
                Map::from_iter([
                    ("agent".into(), json!(agent_id)),
                    ("model".into(), json!(model)),
                    ("user_id".into(), json!(user_id)),
                ]),
            )
            .await;
        }
    }

    pub(crate) async fn try_direct_pref_answer(
        &self,
        ctx: &ChatCallContext,
        user_id: &str,
        actor_role: &str,
        query: &str,
    ) -> Option<String> {
        let q = query.trim();
        if q.is_empty() || !crate::util::env_bool("AGENT_DIRECT_PREF_LOOKUP", false) {
            return None;
        }
        if contains_synthetic(q) {
            return Some("这个看起来是内部测试记忆标识，不属于可展示的真实用户偏好；我不会把它当作有效记忆。".into());
        }
        let lower = q.to_lowercase();
        let write_terms = [
            "delete", "remove", "forget", "store", "save", "set", "change", "update",
            "删除", "忘记", "保存", "记住", "设置", "修改", "改成", "更新",
        ];
        if write_terms.iter().any(|t| lower.contains(t)) {
            return None;
        }
        let prefs = backend_prefs(
            self.deps.memory_backend.as_ref(),
            &ctx.tenant_id,
            &ctx.workspace_id,
            user_id,
            user_id,
            actor_role,
        )
        .await;
        if prefs.is_empty() {
            return None;
        }
        let mut matches = Vec::new();
        for (k, v) in prefs {
            let k_l = k.to_lowercase();
            let pat = format!(r"(?:^|[^a-z0-9_]){}(?:$|[^a-z0-9_])", regex::escape(&k_l));
            if Regex::new(&pat).map(|r| r.is_match(&lower)).unwrap_or(false) {
                matches.push((k, py_str(Some(&v))));
            }
        }
        if matches.len() == 1 {
            return Some(format!("{}: {}", matches[0].0, matches[0].1));
        }
        if !matches.is_empty() {
            let mut lines = vec!["从长期偏好记忆中读取到：".to_string()];
            for (k, v) in matches.into_iter().take(20) {
                lines.push(format!("- {k}: {v}"));
            }
            return Some(lines.join("\n"));
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn build_prompt_messages(
        &self,
        ctx: &ChatCallContext,
        req: &ChatRequest,
        user_id: &str,
        user_role: &str,
        actor_role: &str,
        conv_id: &str,
        last_user: &str,
        history_trimmed: &[Value],
        system_prompt: &str,
    ) -> Vec<Value> {
        let scope = MemoryContextScope {
            tenant_id: ctx.tenant_id.clone(),
            workspace_id: ctx.workspace_id.clone(),
            user_id: user_id.to_string(),
            actor_id: user_id.to_string(),
            actor_role: actor_role.to_string(),
            conversation_id: conv_id.to_string(),
            stm_max_summaries: req.stm_max_summaries,
            stm_top_k: req.stm_top_k,
            stm_relevance_threshold: req.stm_relevance_threshold,
            include_semantic: true,
        };
        let _ = user_role;
        let cfg = json!({"include_preferences": true});
        let mut msgs = context_builder::build_enhanced_context(
            self.deps.memory_backend.as_ref(),
            &scope,
            last_user,
            &history_before_conv_last_user(history_trimmed, last_user),
            system_prompt,
            &cfg,
        )
        .await;
        msgs.push(json!({"role": "user", "content": last_user}));
        msgs
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn schedule_distill_enqueue(
        &self,
        ctx: &ChatCallContext,
        user_id: &str,
        agent_id: &str,
        conv_id: &str,
        store_conv_id: &str,
        trace_id: &str,
        next_round_id: i64,
        full_history: &[Value],
        last_user: &str,
        answer: &str,
        actor_role: &str,
    ) {
        let settings = amf_distill::DistillSettings::from_env();
        let cadence = std::env::var("MEMORY_DISTILL_EVERY_N_ROUNDS")
            .ok()
            .or_else(|| std::env::var("MEMORY_DISTILL_STM_CHECKPOINT_ROUNDS").ok())
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(1)
            .max(1);
        let skip_reason = if !settings.enabled {
            Some("disabled")
        } else if next_round_id % cadence != 0 {
            Some("cadence")
        } else {
            None
        };
        let (tenant_c, ws_c, uid_c, conv_c, trace_c, last_c, ans_c) = (
            ctx.tenant_id.clone(),
            ctx.workspace_id.clone(),
            user_id.to_string(),
            conv_id.to_string(),
            trace_id.to_string(),
            last_user.to_string(),
            answer.to_string(),
        );
        let backend = self.deps.memory_backend.clone();
        let obs = self.deps.obs_store.clone();
        let a_tenant = ctx.tenant_id.clone();
        let a_ws = ctx.workspace_id.clone();
        let a_user = user_id.to_string();
        let a_agent = agent_id.to_string();
        let a_conv = store_conv_id.to_string();
        let rounds_vec: Vec<Value> = full_history.to_vec();
        // Fire-and-forget background task: never delays returning the chat response.
        tokio::spawn(async move {
            let fut = async {
                if let Some(reason) = skip_reason {
                    return json!({"status": "skipped", "reason": reason, "round_id": next_round_id, "every_n": cadence});
                }
                let mut prior = Vec::new();
                let stm_read = backend.read(amf_contract::ReadRequest {
                    tenant_id: tenant_c.clone(),
                    workspace_id: ws_c.clone(),
                    tier: "stm".into(),
                    conversation_id: Some(conv_c.clone()),
                    task_id: None,
                    user_id: Some(uid_c.clone()),
                    key: None,
                    query: None,
                    limit: Some(2),
                    top_k: None,
                    scopes: None,
                    actor_user_id: Some(uid_c.clone()),
                    actor_role: Some("user".into()),
                });
                if let Ok(Ok(Value::Array(arr))) =
                    tokio::time::timeout(std::time::Duration::from_millis(300), stm_read).await
                {
                    prior = arr
                        .into_iter()
                        .filter_map(|v| v.as_object().cloned())
                        .collect();
                }
                let start = rounds_vec.len().saturating_sub((cadence as usize).saturating_mul(2));
                let mut chunk: Vec<Map<String, Value>> = rounds_vec[start..]
                    .iter()
                    .filter_map(|v| v.as_object().cloned())
                    .collect();
                if chunk.len() % 2 != 0 {
                    chunk.remove(0);
                }
                let job = amf_distill::new_job(
                    &tenant_c,
                    &ws_c,
                    &uid_c,
                    &conv_c,
                    next_round_id,
                    chunk,
                    &last_c,
                    &ans_c,
                    Some(prior),
                    Some(cadence),
                    Some(trace_c.clone()),
                    true,
                );
                match tokio::time::timeout(
                    std::time::Duration::from_millis(1500),
                    amf_distill::enqueue_distill_job(&settings, &job),
                )
                .await
                {
                    Ok(Ok(res)) => json!({
                        "status": res.status,
                        "round_id": next_round_id,
                        "every_n": cadence,
                    }),
                    Ok(Err(e)) => json!({"status": "error", "reason": e.to_string()}),
                    Err(_) => json!({"status": "error", "reason": "enqueue timeout"}),
                }
            };
            let outcome = fut.await;
            let detail = json!({
                "trace_id": trace_c,
                "agent": a_agent,
                "round_id": outcome.get("round_id").cloned().unwrap_or(json!(next_round_id)),
                "status": outcome.get("status").cloned().unwrap_or(json!("unknown")),
            });
            let _ = obs
                .record_audit(amf_store::AuditEvent {
                    ts_s: now_s(),
                    tenant_id: a_tenant,
                    workspace_id: a_ws,
                    actor: a_user,
                    action: "distill.enqueue".into(),
                    resource: "distill".into(),
                    ok: true,
                    detail: detail.as_object().cloned(),
                })
                .await;
        });
        let _ = actor_role;
    }
}

use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::mpsc;

use crate::context_builder;
use crate::execution::{
    ExecutionLoopConfig, ExecutionLoopRunner, ToolExecCallback, ToolHookCallback, ToolHookEvent,
};
use crate::models::{ChatMessage, ChatRequest, ChatResponse, ChatStreamEvent};
use crate::registry::AgentDefinition;
use crate::runtime::{
    AgentRuntime, ChatCallContext, ChatExecution, CHAT_LLM_NOT_CONFIGURED_MESSAGE,
};
use crate::util::{env_bool, now_s, py_str, sha256_hex};

use crate::turn_support::{
    estimate_optional_system_tokens, merged_steps_last_user_index, redact_error_text,
    turn_tools_to_refs,
};

fn message_audit_summary(messages: &[Value]) -> Vec<Value> {
    messages
        .iter()
        .map(|m| {
            let role = m.get("role").map(|v| py_str(Some(v))).unwrap_or_default();
            let content = m
                .get("content")
                .map(|v| py_str(Some(v)))
                .unwrap_or_default();
            json!({
                "role": role,
                "content_len": content.chars().count(),
                "content_sha256": if content.is_empty() { String::new() } else { sha256_hex(content.as_bytes()) },
            })
        })
        .collect()
}

fn redact_detail(detail: &Value) -> Map<String, Value> {
    amf_store::redact_value(detail, 5000)
        .as_object()
        .cloned()
        .unwrap_or_default()
}

fn chat_pref_confirm_required() -> bool {
    env_bool("PREFERENCE_REQUIRE_CONFIRMATION", false)
}

fn chat_history_rounds() -> i64 {
    std::env::var("AGENT_GATEWAY_HISTORY_ROUNDS")
        .ok()
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(10)
        .max(0)
}

/// 3-phase memory lifecycle for the built-in agent (prefix-cache friendly).
///
/// - `Initial`: no prior turns before the latest user message
///   (`history_before` empty) — recall preferences + query-ranked semantic.
/// - `Steady`: prior turns exist and the sliding window does not drop any of
///   them. Reuse preferences and refresh semantic facts for new questions.
/// - `Compact`: the sliding window drops older turns
///   (`max_rounds > 0 && history_before.len() > max_rounds * 2`, or
///   `max_rounds == 0` which drops all history) — rebuild with preferences +
///   query-ranked semantic + STM summaries read with
///   `exclude_recent_turns = Some(max_rounds)`.
fn is_confirm_no(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "no" | "n" | "否" | "不" | "不要" | "不用" | "算了"
    )
}

fn is_step_decline_no(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "no" | "n" | "否" | "不" | "不要"
    )
}

async fn collect_workspace_mcp_resources(
    rt: &AgentRuntime,
    cfg: &Value,
    ctx: &ChatCallContext,
    active_step_mode_wm: bool,
    last_user: &str,
) -> Vec<Value> {
    let _ = active_step_mode_wm;
    let clients = rt
        .workspace_mcp_clients(cfg, &ctx.tenant_id, &ctx.workspace_id)
        .await;
    if clients.is_empty() {
        return Vec::new();
    }
    let mut ns_keys: Vec<String> = clients.keys().cloned().collect();
    ns_keys.sort();
    let mut out = Vec::new();
    for ns in ns_keys {
        let Some(client) = clients.get(&ns) else {
            continue;
        };
        let fut = client.list_resources();
        if let Ok(Ok(list)) =
            tokio::time::timeout(std::time::Duration::from_millis(1500), fut).await
        {
            for r in list.into_iter().take(20) {
                if let Some(mut obj) = r.as_object().cloned() {
                    if let Some(uri) = obj.get("uri").and_then(Value::as_str) {
                        if uri.contains("://") || uri.starts_with("mcp") {
                            obj.insert("uri".into(), Value::String(uri.to_string()));
                        } else {
                            obj.insert("uri".into(), Value::String(format!("{ns}://{uri}")));
                        }
                        out.push(Value::Object(obj));
                    }
                }
            }
        }
        if out.len() >= 40 {
            break;
        }
    }
    let _ = last_user;
    out
}

impl AgentRuntime {
    pub(crate) async fn emit_audit(
        &self,
        ctx: &ChatCallContext,
        user_id: &str,
        action: &str,
        resource: &str,
        ok: bool,
        detail: &Value,
    ) {
        let _ = self
            .deps
            .obs_store
            .record_audit(amf_store::AuditEvent {
                ts_s: now_s(),
                tenant_id: ctx.tenant_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                actor: user_id.to_string(),
                action: action.to_string(),
                resource: resource.to_string(),
                ok,
                detail: Some(redact_detail(detail)),
            })
            .await;
    }

    pub(crate) async fn emit_metric(
        &self,
        ctx: &ChatCallContext,
        name: &str,
        value: f64,
        tags: Map<String, Value>,
    ) {
        let _ = self
            .deps
            .obs_store
            .record_metric(amf_store::MetricPoint {
                ts_s: now_s(),
                tenant_id: ctx.tenant_id.clone(),
                workspace_id: ctx.workspace_id.clone(),
                name: name.to_string(),
                value,
                tags,
            })
            .await;
    }

    pub(crate) fn trace_or_new(&self, ctx: &ChatCallContext) -> String {
        ctx.trace_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string())
    }

    pub(crate) async fn run_turn(
        &self,
        mut req: ChatRequest,
        ctx: ChatCallContext,
        events_tx: Option<mpsc::Sender<ChatStreamEvent>>,
    ) -> ChatExecution {
        let is_stream = events_tx.is_some();
        // Python `chat()` returns empty-string conversation_id and `messages must not be empty`
        // before minting a fresh conv id when `messages` is empty. `/chat/stream` mints conv id first.
        let raw_conv_in = req.conversation_id.clone().unwrap_or_default();
        let conv_id_initial =
            if req.messages.is_empty() && !is_stream && raw_conv_in.trim().is_empty() {
                String::new()
            } else if raw_conv_in.trim().is_empty() {
                format!("conv_{}", uuid::Uuid::new_v4().simple())
            } else {
                raw_conv_in.trim().to_string()
            };
        let trace_id = self.trace_or_new(&ctx);
        req.user_id = if req.user_id.trim().is_empty() {
            ctx.tenant_id.clone()
        } else {
            req.user_id.clone()
        };

        if let Some(ref tx) = events_tx {
            let _ = tx
                .send(ChatStreamEvent::Meta {
                    conversation_id: conv_id_initial.clone(),
                    trace_id: trace_id.clone(),
                })
                .await;
        }

        if req.messages.is_empty() {
            return ChatExecution::ok(ChatResponse::error(
                &conv_id_initial,
                None,
                "messages must not be empty",
            ));
        }
        if let Err(e) = req.validate() {
            return ChatExecution {
                response: ChatResponse::error(&conv_id_initial, Some(trace_id), &e),
                http_status: 422,
                error_detail: Some(Value::String(e)),
                streamed_tokens: false,
            };
        }
        let conv_id = match amf_store::validate_private_id(&conv_id_initial) {
            Ok(id) => id,
            Err(msg) => {
                return ChatExecution {
                    response: ChatResponse::error(&conv_id_initial, Some(trace_id.clone()), &msg),
                    http_status: 422,
                    error_detail: Some(Value::String(msg)),
                    streamed_tokens: false,
                }
            }
        };

        let user_id = req.user_id.clone();
        let agent_id = req.agent.clone();
        let store_conv_id = format!(
            "{}:{}:{}:{}",
            ctx.tenant_id, ctx.workspace_id, user_id, conv_id
        );
        let cfg = self
            .deps
            .config_store
            .load()
            .await
            .unwrap_or_else(|_| json!({}));
        let user_role = ctx.user_role.as_deref().unwrap_or("user").to_string();
        let actor_role = ctx.actor_role.as_deref().unwrap_or(&user_role).to_string();
        let max_rounds = chat_history_rounds();
        let history_limit = (max_rounds as usize).saturating_mul(2).max(1);

        let persisted = match self
            .conversation_store
            .load_owned(&store_conv_id, &user_id, history_limit)
            .await
        {
            Ok(p) => p,
            Err(e) => {
                let detail = json!(e.detail());
                return ChatExecution {
                    response: ChatResponse::error(&conv_id, Some(trace_id.clone()), e.detail()),
                    http_status: e.status_code(),
                    error_detail: Some(detail),
                    streamed_tokens: false,
                };
            }
        };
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
            .filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant"))
            .count() as i64;
        let prior_turn = metadata
            .get("chat_turn_count")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(prior_assistant);
        let next_round_id = (prior_turn + 1).max(1);
        metadata.insert("chat_turn_count".into(), json!(next_round_id));
        metadata.insert("user_id".into(), json!(user_id));

        let incoming: Vec<Value> = req.messages.iter().map(|m| m.to_value()).collect();
        let mut merged_messages = persisted_messages.clone();
        merged_messages.extend(incoming.clone());

        self.emit_metric(
            &ctx,
            "chat.requests",
            1.0,
            Map::from_iter([("agent".into(), json!(agent_id))]),
        )
        .await;
        self.emit_audit(
            &ctx,
            &user_id,
            "chat.request",
            &format!("agent:{agent_id}"),
            true,
            &json!({
                "trace_id": trace_id,
                "conversation_id": store_conv_id,
                "agent": agent_id,
                "incoming_messages": message_audit_summary(&incoming),
            }),
        )
        .await;

        let mut last_user: String = incoming
            .iter()
            .rev()
            .find(|m| m.get("role").and_then(Value::as_str) == Some("user"))
            .map(|m| py_str(m.get("content")))
            .unwrap_or_default();
        if last_user.is_empty() {
            self.emit_audit(
                &ctx,
                &user_id,
                "chat.reject",
                &format!("agent:{agent_id}"),
                false,
                &json!({"trace_id": trace_id, "reason": "last user message not found", "agent": agent_id}),
            )
            .await;
            return ChatExecution::ok(ChatResponse::error(
                &conv_id,
                None,
                "last user message not found",
            ));
        }
        let est_input = context_builder::estimate_message_tokens(&merged_messages)
            + estimate_optional_system_tokens(&cfg, &ctx, &user_id);
        if let Ok(decision) = self
            .deps
            .usage_store
            .check_quota(&ctx.tenant_id, &ctx.workspace_id, &user_id, est_input, None)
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
                self.emit_metric(
                    &ctx,
                    "chat.quota_blocked",
                    1.0,
                    Map::from_iter([
                        ("agent".into(), json!(agent_id)),
                        ("user_id".into(), json!(user_id)),
                    ]),
                )
                .await;
                self.emit_audit(
                    &ctx,
                    &user_id,
                    "chat.quota_blocked",
                    &format!("agent:{agent_id}"),
                    false,
                    &json!({"trace_id": trace_id, "detail": detail}),
                )
                .await;
                let mut dmap = detail.clone();
                dmap["trace_id"] = json!(trace_id);
                return ChatExecution {
                    response: ChatResponse::error(
                        &conv_id,
                        Some(trace_id.clone()),
                        "Monthly token quota exceeded",
                    ),
                    http_status: 429,
                    error_detail: Some(detail),
                    streamed_tokens: false,
                };
            }
        }

        // System prompt resolution (Python `core_routes.py:1051-1074` + `demo_agent.py:405-428`).
        // `default_system_prompt` (workspace -> custom agent -> req.system_prompt) is the override;
        // persona prompt for non-custom agents comes from `agent_def.system_prompt`.
        let mut override_prompt = cfg
            .get("tenant_workspace_system_prompts")
            .and_then(|v| v.get(&ctx.tenant_id))
            .and_then(|v| v.get(&ctx.workspace_id))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let custom_spec: Option<AgentDefinition> =
            crate::registry::is_custom_agent(&cfg, &ctx.tenant_id, &ctx.workspace_id, &agent_id);
        let custom_tools: Vec<String> = custom_spec
            .as_ref()
            .map(|c| c.tools.clone())
            .unwrap_or_default();
        if let Some(ref cs) = custom_spec {
            if !cs.system_prompt.trim().is_empty() {
                override_prompt = cs.system_prompt.trim().to_string();
            }
        }
        if let Some(ref sp) = req.system_prompt {
            if !sp.trim().is_empty() {
                override_prompt = sp.trim().to_string();
            }
        }

        let llm_client = match self.resolve_llm_client().await {
            Some(c) => c,
            None => {
                self.emit_metric(
                    &ctx,
                    "chat.errors",
                    1.0,
                    Map::from_iter([
                        ("agent".into(), json!(agent_id)),
                        ("reason".into(), json!("llm_provider_not_configured")),
                    ]),
                )
                .await;
                self.emit_audit(
                    &ctx,
                    &user_id,
                    "chat.error",
                    &format!("agent:{agent_id}"),
                    false,
                    &json!({
                        "trace_id": trace_id,
                        "agent": agent_id,
                        "error": "llm_provider_not_configured",
                    }),
                )
                .await;
                return ChatExecution::ok(ChatResponse::error(
                    &conv_id,
                    Some(trace_id.clone()),
                    CHAT_LLM_NOT_CONFIGURED_MESSAGE,
                ));
            }
        };

        let model_name = custom_spec
            .as_ref()
            .and_then(|c| c.model.clone())
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| self.model_name_env());
        let _ = &last_user;

        // ---- Step-mode gating ----
        if env_bool("AGENT_STEP_MODE", false) || env_bool("AGENT_STEP_MODE_ENABLED", false) {
            let meta_sm = metadata
                .get("step_mode")
                .and_then(Value::as_object)
                .cloned();
            let status = meta_sm
                .as_ref()
                .and_then(|m| m.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if status == "awaiting_confirmation" {
                let sm = meta_sm.clone().unwrap_or_default();
                let draft_goal = sm.get("goal").map(|v| py_str(Some(v))).unwrap_or_default();
                let draft_steps: Vec<String> = sm
                    .get("steps")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .take(10)
                            .map(|v| py_str(Some(v)))
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                let source_query = sm
                    .get("source_user_query")
                    .map(|v| py_str(Some(v)))
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| last_user.clone());
                if crate::step_mode::is_cancel(&last_user) {
                    metadata.remove("step_mode");
                    let answer = "好的，已取消按步骤推进。你可以继续描述你想要我直接回答的问题。"
                        .to_string();
                    return self
                        .finish_local_answer(
                            &ctx,
                            &req,
                            &conv_id,
                            &store_conv_id,
                            &trace_id,
                            &mut merged_messages,
                            &mut metadata,
                            &answer,
                            None,
                            None,
                        )
                        .await;
                }
                if crate::step_mode::is_yes(&last_user) {
                    let chosen_steps = draft_steps.clone();
                    if !chosen_steps.is_empty() {
                        let wm_state = crate::step_mode::build_wm_state_for_steps(
                            &conv_id,
                            &user_id,
                            &draft_goal,
                            &chosen_steps,
                            "step_mode",
                        );
                        // Step-mode state is conversation metadata (session state), never a memory tier.
                        metadata.insert(
                            crate::wm::ACTIVE_STEP_MODE_META_KEY.into(),
                            Value::Object(wm_state),
                        );
                        metadata.remove("step_mode");
                        last_user = format!("开始执行第1步：{}", chosen_steps[0]);
                    } else {
                        metadata.remove("step_mode");
                    }
                } else if let Some(user_steps) =
                    crate::step_mode::parse_numbered_steps(&last_user, 10)
                {
                    if !user_steps.is_empty() {
                        let wm_state = crate::step_mode::build_wm_state_for_steps(
                            &conv_id,
                            &user_id,
                            &draft_goal,
                            &user_steps,
                            "step_mode",
                        );
                        // Step-mode state is conversation metadata (session state), never a memory tier.
                        metadata.insert(
                            crate::wm::ACTIVE_STEP_MODE_META_KEY.into(),
                            Value::Object(wm_state),
                        );
                        metadata.remove("step_mode");
                        last_user = format!("开始执行第1步：{}", user_steps[0]);
                    }
                } else if is_step_decline_no(&last_user) {
                    metadata.remove("step_mode");
                    last_user = source_query;
                } else {
                    metadata.insert("step_mode".into(), Value::Object(sm));
                    let answer: String = "请回复 `yes` 直接开始，或用以下强制格式发送你认可的步骤（最多10条）：\n1- ...\n2- ...\n3- ...".to_string();
                    return self
                        .finish_local_answer(
                            &ctx,
                            &req,
                            &conv_id,
                            &store_conv_id,
                            &trace_id,
                            &mut merged_messages,
                            &mut metadata,
                            &answer,
                            None,
                            None,
                        )
                        .await;
                }
            } else {
                let wm = metadata.get(crate::wm::ACTIVE_STEP_MODE_META_KEY).cloned();
                let wm_active = wm
                    .as_ref()
                    .and_then(|w| w.get("status"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .eq_ignore_ascii_case("active");
                if !wm_active {
                    if let Ok(val) = llm_client
                        .complete(
                            &model_name,
                            vec![
                                json!({"role": "system", "content": crate::step_mode::STEP_MODE_DECIDER_SYSTEM_PROMPT}),
                                json!({"role": "user", "content": last_user}),
                            ],
                            &[],
                            0.1,
                        )
                        .await
                    {
                        let raw_text = crate::execution::extract_text_response(&val);
                        let data = crate::step_mode::parse_step_mode_decider_json(&raw_text);
                        let offer = data.get("offer").and_then(Value::as_bool).unwrap_or(false);
                        let goal = data
                            .get("goal")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        let steps = crate::step_mode::normalize_steps_from_value(
                            data.get("steps"),
                            10,
                        );
                        if offer && !steps.is_empty() {
                            metadata.insert("step_mode".into(),
                                json!({
                                    "status": "awaiting_confirmation",
                                    "goal": goal,
                                    "steps": steps,
                                    "source_user_query": last_user,
                                }),
                            );
                            let answer =
                                crate::step_mode::build_confirmation_message(&goal, &steps, 10);
                            return self
                                .finish_local_answer(
                                    &ctx, &req, &conv_id, &store_conv_id, &trace_id,
                                    &mut merged_messages, &mut metadata, &answer,
                                    None, None,
                                )
                                .await;
                        }
                    }
                }
            }
        }

        // ---- Preference confirmation gating ----
        if chat_pref_confirm_required() {
            if let Some(pref_meta) = metadata
                .get("preference_confirmation")
                .and_then(Value::as_object)
                .cloned()
            {
                let status = pref_meta
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_lowercase();
                if status == "awaiting_confirmation" {
                    let items = pref_meta
                        .get("items")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default();
                    if crate::step_mode::is_yes(&last_user) || is_confirm_no(&last_user) {
                        let answer = if crate::step_mode::is_yes(&last_user) {
                            let mut stored = 0usize;
                            for it in &items {
                                let Some(io) = it.as_object() else { continue };
                                let k = io
                                    .get("key")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if k.is_empty() {
                                    continue;
                                }
                                let v = io.get("value").cloned().unwrap_or(Value::Null);
                                if self
                                    .store_preference_for_user(
                                        &ctx, &user_id, &k, &v, &trace_id, io,
                                    )
                                    .await
                                    .is_ok()
                                {
                                    stored += 1;
                                }
                            }
                            if stored > 0 {
                                crate::preference::PREFERENCE_CONFIRM_YES_MESSAGE
                            } else {
                                crate::preference::PREFERENCE_CONFIRM_YES_EMPTY_MESSAGE
                            }
                            .to_string()
                        } else {
                            crate::preference::PREFERENCE_CONFIRM_NO_MESSAGE.to_string()
                        };
                        metadata.remove("preference_confirmation");
                        return self
                            .finish_local_answer(
                                &ctx,
                                &req,
                                &conv_id,
                                &store_conv_id,
                                &trace_id,
                                &mut merged_messages,
                                &mut metadata,
                                &answer,
                                None,
                                None,
                            )
                            .await;
                    }
                }
            }
        }

        let agent_def = if let Some(cs) = custom_spec.clone() {
            Some(cs)
        } else {
            match self
                .agents
                .resolve(&agent_id, &cfg, &ctx.tenant_id, &ctx.workspace_id)
            {
                Some(def) if !def.custom || self.agents.is_loadable_product_agent(&agent_id) => {
                    if def.custom {
                        None
                    } else if self.agents.is_loadable_product_agent(&agent_id)
                        || matches!(
                            agent_id.as_str(),
                            crate::registry::CODE_ASSISTANT_AGENT_SPEC
                                | crate::registry::CODE_TEAM_SPEC
                        )
                    {
                        Some(def)
                    } else {
                        None
                    }
                }
                _ => None,
            }
        };
        if custom_spec.is_none() && agent_def.is_none() {
            let detail = format!("Unknown or unsupported agent: {:?}", agent_id);
            return ChatExecution {
                response: ChatResponse::error(&conv_id, Some(trace_id.clone()), &detail),
                http_status: 400,
                error_detail: Some(Value::String(detail)),
                streamed_tokens: false,
            };
        }

        // Persona prompt: Python `PortalCustomAgent.get_system_prompt()` returns
        // `_custom_system_prompt` (which equals `default_system_prompt` or fallback),
        // and built-in agents return `agent_def.system_prompt`.
        let persona_prompt = if let Some(ref cs) = custom_spec {
            if !override_prompt.trim().is_empty() {
                override_prompt.trim().to_string()
            } else {
                let p = cs.system_prompt.trim();
                if p.is_empty() {
                    "You are a helpful assistant.".into()
                } else {
                    p.to_string()
                }
            }
        } else {
            agent_def
                .as_ref()
                .map(|d| d.system_prompt.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "You are a helpful assistant.".into())
        };
        // For custom agents the prompt is already `default_system_prompt` inside
        // `ContextBuilder`, so Python `run_turn` only prepends `config["system_prompt"]`
        // for non-custom `DemoAgent`s... Actually `DemoAgent.run_turn` reads
        // `self.runtime.config["system_prompt"]` for all `DemoAgent` subclasses including
        // `PortalCustomAgent`; when custom_prompt == default_system_prompt Python prepends
        // the same string twice. Match Python exact behavior:
        // `PortalCustomAgent` gets `config["system_prompt"] = default_system_prompt` so Python
        // produces `[override, persona(same), MEMORY_RULES, ...]` -> dedup would drop one,
        // keep persona once to avoid duplicate prompt bloat while preserving exact text.
        let effective_override =
            if custom_spec.is_some() && override_prompt.trim() == persona_prompt.trim() {
                String::new()
            } else {
                override_prompt.clone()
            };

        // Python's `chat()` calls `store.put` BEFORE `run_turn` (with incoming user messages already merged).
        let _ = self
            .conversation_store
            .put(&store_conv_id, &user_id, &merged_messages, &metadata)
            .await;

        let last_user_idx = merged_steps_last_user_index(&merged_messages);
        let history_before = match last_user_idx {
            Some(idx) => merged_messages[..idx].to_vec(),
            None => merged_messages.clone(),
        };
        let mut history_trimmed = if max_rounds == 0 {
            Vec::new()
        } else {
            let max_msgs = (max_rounds as usize).saturating_mul(2);
            if history_before.len() > max_msgs {
                history_before[history_before.len() - max_msgs..].to_vec()
            } else {
                history_before.clone()
            }
        };
        if history_trimmed.len() % 2 != 0 && !history_trimmed.is_empty() {
            history_trimmed.remove(0);
        }
        context_builder::prune_history(&mut history_trimmed, 100);

        // Active step-mode state lives in conversation metadata (session state);
        // no memory-backend read is issued for it.
        let current_wm = metadata.get(crate::wm::ACTIVE_STEP_MODE_META_KEY).cloned();
        let active_step_mode_wm = crate::wm::has_active_step_mode_wm(current_wm.as_ref());

        let turn_tools = self
            .build_turn_tools(
                &cfg,
                &req,
                &ctx,
                &last_user,
                &custom_tools,
                &conv_id,
                &user_role,
                active_step_mode_wm,
            )
            .await;
        self.emit_audit(
            &ctx,
            &user_id,
            "tool.intent",
            &format!("agent:{agent_id}"),
            true,
            &json!({
                "trace_id": trace_id,
                "conversation_id": store_conv_id,
                "agent": agent_id,
                "visible_tool_count": turn_tools.visible_names.len(),
                "visible_tools": turn_tools.visible_names,
            }),
        )
        .await;

        let mut answer_opt: Option<String> = None;
        if let Some(direct) = self
            .try_direct_pref_answer(&ctx, &user_id, &actor_role, &last_user)
            .await
        {
            answer_opt = Some(direct);
        }

        let mut streamed_tokens = false;
        if answer_opt.is_none() {
            // Gather MCP resource index from connected workspace MCP clients (bounded & fail-open).
            let mcp_resources =
                collect_workspace_mcp_resources(self, &cfg, &ctx, active_step_mode_wm, &last_user)
                    .await;
            let memory_phase = context_builder::memory_phase_for_turn(&history_before, max_rounds);
            let exclude_recent_turns = memory_phase.exclude_recent_turns(max_rounds);
            let (prompt_messages, memory_trace) = self
                .build_prompt_messages(
                    &ctx,
                    &req,
                    &user_id,
                    &user_role,
                    &actor_role,
                    &conv_id,
                    &last_user,
                    &history_trimmed,
                    &persona_prompt,
                    &effective_override,
                    active_step_mode_wm,
                    current_wm.as_ref(),
                    &mcp_resources,
                    memory_phase,
                    exclude_recent_turns,
                )
                .await;
            let model_for_turn = model_name.clone();
            let temperature = req.temperature;

            if crate::turn_support::chat_streaming_for_turn(
                is_stream,
                turn_tools.payloads.is_empty(),
            ) {
                if let Some(client) = self.resolve_streaming_client(&model_for_turn) {
                    match client
                        .stream(
                            &model_for_turn,
                            prompt_messages.clone(),
                            &turn_tools.payloads,
                            temperature,
                        )
                        .await
                    {
                        Ok(mut stream) => {
                            use futures::StreamExt;
                            let mut collected = String::new();
                            let mut had_error = false;
                            while let Some(chunk) = stream.next().await {
                                match chunk {
                                    Ok(text) if !text.is_empty() => {
                                        if let Some(ref tx) = events_tx {
                                            let _ = tx
                                                .send(ChatStreamEvent::Token { text: text.clone() })
                                                .await;
                                            streamed_tokens = true;
                                        }
                                        collected.push_str(&text);
                                    }
                                    Ok(_) => {}
                                    Err(_) => {
                                        had_error = true;
                                        break;
                                    }
                                }
                            }
                            if (!had_error || !collected.is_empty()) && !collected.is_empty() {
                                answer_opt = Some(collected);
                            }
                        }
                        Err(_) => {
                            // Fall back to non-streaming `complete` (which handles chat/responses fallback).
                        }
                    }
                }
            }

            if answer_opt.is_none() {
                let runner_cfg = ExecutionLoopConfig {
                    max_tool_turns: req.max_tool_turns.clamp(0, 100),
                    max_retries: std::env::var("AGENT_LLM_MAX_RETRIES")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(3),
                    repeated_tool_call_limit: std::env::var("AGENT_REPEATED_TOOL_CALL_LIMIT")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(3),
                    tool_timeout_s: std::env::var("AGENT_TOOL_TIMEOUT_S")
                        .ok()
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(30.0),
                };

                // Tool hook must emit synchronously-visible audit + SSE events. Use a buffered channel
                // drained after run_turn completes for audit, while SSE tool events are delivered
                // through an ordered Tokio task right when hook fires.
                let hook_obs = self.deps.obs_store.clone();
                let hook_ctx = ctx.clone();
                let hook_trace = trace_id.clone();
                let hook_user = user_id.clone();
                let hook_agent = agent_id.clone();
                let hook_store_conv = store_conv_id.clone();
                let sse_tx = events_tx.clone();
                let pending_audits =
                    Arc::new(std::sync::Mutex::new(Vec::<amf_store::AuditEvent>::new()));
                let pending_c = pending_audits.clone();

                let on_hook: ToolHookCallback = Arc::new(move |ev: &ToolHookEvent| {
                    let mut detail = json!({
                        "trace_id": hook_trace,
                        "conversation_id": hook_store_conv,
                        "agent": hook_agent,
                        "tool_name": ev.tool_name,
                        "tool_call_id": ev.tool_call_id,
                        "event": ev.event_type,
                    });
                    if ev.event_type == "tool.start" {
                        if let Some(ref args) = ev.tool_args {
                            detail["tool_args"] =
                                amf_store::redact_value(&Value::Object(args.clone()), 5000);
                        }
                    }
                    if let Some(ok) = ev.ok {
                        detail["ok"] = json!(ok);
                    }
                    if let Some(ref summary) = ev.result_summary {
                        detail["result_summary"] = Value::Object(summary.clone());
                    }
                    let duration_ms = ev.duration_ms;
                    if let Some(d) = duration_ms {
                        detail["duration_ms"] = json!(d);
                    }
                    let resource = format!(
                        "tool:{}",
                        if ev.tool_name.is_empty() {
                            "unknown"
                        } else {
                            &ev.tool_name
                        }
                    );
                    let audit_event = amf_store::AuditEvent {
                        ts_s: now_s(),
                        tenant_id: hook_ctx.tenant_id.clone(),
                        workspace_id: hook_ctx.workspace_id.clone(),
                        actor: hook_user.clone(),
                        action: ev.event_type.clone(),
                        resource,
                        ok: ev.ok.unwrap_or(true),
                        detail: Some(redact_detail(&detail)),
                    };
                    if let Ok(mut g) = pending_c.lock() {
                        g.push(audit_event);
                    }
                    let _ = &hook_obs;
                    if let Some(ref tx) = sse_tx {
                        let payload = Map::from_iter([
                            ("event".into(), json!(ev.event_type)),
                            ("tool_name".into(), json!(ev.tool_name)),
                            ("tool_call_id".into(), json!(ev.tool_call_id)),
                            ("ts_s".into(), json!(now_s())),
                        ]);
                        let tx_c = tx.clone();
                        if let Ok(handle) = tokio::runtime::Handle::try_current() {
                            handle.spawn(async move {
                                let _ = tx_c.send(ChatStreamEvent::Tool(payload)).await;
                            });
                        }
                    }
                    let _ = duration_ms;
                });

                let loop_runner = ExecutionLoopRunner {
                    llm: llm_client.as_ref(),
                    model: model_for_turn.clone(),
                    tools: turn_tools.payloads.clone(),
                    temperature,
                    config: runner_cfg,
                    on_tool_hook: Some(on_hook),
                };
                let backend = self.deps.memory_backend.clone();
                let tools_map = &turn_tools.bindings;
                let _mcp_tools_map = tools_map;
                let (tenant_c, ws_c, user_c, actor_c, conv_c) = (
                    ctx.tenant_id.clone(),
                    ctx.workspace_id.clone(),
                    user_id.clone(),
                    actor_role.clone(),
                    conv_id.clone(),
                );
                let tools_registry = self.tools.clone();
                let bindings: Arc<
                    std::collections::HashMap<String, crate::turn_support::ToolBindingRef>,
                > = Arc::new(turn_tools_to_refs(tools_map, &backend, &tools_registry));
                let exec_backend = backend.clone();
                let step_state: crate::turn_support::SharedStepModeState =
                    Arc::new(parking_lot::Mutex::new(current_wm.clone()));
                let step_state_exec = step_state.clone();
                let exec_cb: ToolExecCallback = Arc::new(move |name: String, args: Value| {
                    let map_ref = bindings.clone();
                    let be_c = exec_backend.clone();
                    let step_state_c = step_state_exec.clone();
                    let (t, w, u, ar, cv) = (
                        tenant_c.clone(),
                        ws_c.clone(),
                        user_c.clone(),
                        actor_c.clone(),
                        conv_c.clone(),
                    );
                    Box::pin(async move {
                        crate::turn_support::run_tool_by_ref(
                            &map_ref,
                            &be_c,
                            &t,
                            &w,
                            &u,
                            &ar,
                            &cv,
                            &step_state_c,
                            &name,
                            &args,
                        )
                        .await
                    })
                });
                match loop_runner.run(prompt_messages, exec_cb).await {
                    Ok(text) => answer_opt = Some(text),
                    Err(e) => {
                        let err_msg = redact_error_text(&e.to_string());
                        self.emit_metric(
                            &ctx,
                            "chat.errors",
                            1.0,
                            Map::from_iter([("agent".into(), json!(agent_id))]),
                        )
                        .await;
                        self.emit_audit(
                            &ctx,
                            &user_id,
                            "chat.error",
                            &format!("agent:{agent_id}"),
                            false,
                            &json!({"trace_id": trace_id, "agent": agent_id, "error": err_msg}),
                        )
                        .await;
                        return ChatExecution::ok(ChatResponse {
                            status: "error".into(),
                            conversation_id: conv_id,
                            trace_id: None,
                            answer: None,
                            messages: Vec::new(),
                            error: Some(err_msg),
                        });
                    }
                }
                // Persist any step-mode state changes made by the
                // `manage_working_memory` tool into conversation metadata.
                let updated_step_state = crate::turn_support::snapshot_step_mode_state(&step_state);
                if updated_step_state != current_wm {
                    match updated_step_state {
                        Some(st) => {
                            metadata.insert(crate::wm::ACTIVE_STEP_MODE_META_KEY.into(), st);
                        }
                        None => {
                            metadata.remove(crate::wm::ACTIVE_STEP_MODE_META_KEY);
                        }
                    }
                }
                let audits_to_write: Vec<_> = pending_audits
                    .lock()
                    .map(|mut g| g.drain(..).collect())
                    .unwrap_or_default();
                for ev in audits_to_write {
                    let obs = self.deps.obs_store.clone();
                    tokio::spawn(async move {
                        let _ = obs.record_audit(ev).await;
                    });
                }
                if false {
                    if let Ok(mut g) = pending_audits.lock() {
                        for ev in g.drain(..) {
                            let obs = self.deps.obs_store.clone();
                            tokio::spawn(async move {
                                let _ = obs.record_audit(ev).await;
                            });
                        }
                    }
                }
            }
            if let (Some(_), Some(id)) = (&answer_opt, memory_trace) {
                self.context_hook
                    .confirm_delivery(&ctx.tenant_id, &ctx.workspace_id, &user_id, &id)
                    .await;
            }
        }

        let Some(answer) = answer_opt else {
            return ChatExecution::ok(ChatResponse::error(
                &conv_id,
                Some(trace_id.clone()),
                "chat failed",
            ));
        };

        let mut full_history = merged_messages.clone();
        full_history.push(json!({"role": "assistant", "content": answer}));
        // Persist BEFORE emitting remaining tokens/done so next-turn history is immediately durable.
        let put_res = self
            .conversation_store
            .put(&store_conv_id, &user_id, &full_history, &metadata)
            .await;
        if put_res.is_err() && self.conversation_store.redis.is_circuit_open() {
            let _ = put_res;
        }

        self.record_usage_success(
            &ctx,
            &user_id,
            &agent_id,
            &model_name,
            est_input,
            &answer,
            &trace_id,
        )
        .await;
        self.emit_metric(
            &ctx,
            "chat.success",
            1.0,
            Map::from_iter([("agent".into(), json!(agent_id))]),
        )
        .await;
        self.emit_audit(
            &ctx,
            &user_id,
            "chat.success",
            &format!("agent:{agent_id}"),
            true,
            &json!({
                "trace_id": trace_id,
                "agent": agent_id,
                "conversation_id": store_conv_id,
            }),
        )
        .await;

        if let Some(ref tx) = events_tx {
            if !streamed_tokens {
                let chars: Vec<char> = answer.chars().collect();
                for chunk in chars.chunks(24) {
                    let text: String = chunk.iter().collect();
                    if tx.send(ChatStreamEvent::Token { text }).await.is_err() {
                        break;
                    }
                }
            }
            // `Done` is emitted by `chat_stream` AFTER this `run_turn` returns.
        }

        self.schedule_distill_enqueue(
            &ctx,
            &user_id,
            &agent_id,
            &conv_id,
            &store_conv_id,
            &trace_id,
            next_round_id,
            &full_history,
            &last_user,
            &answer,
            &actor_role,
        )
        .await;

        let mut response_messages: Vec<ChatMessage> = full_history
            .iter()
            .filter_map(|v| serde_json::from_value::<ChatMessage>(v.clone()).ok())
            .collect();
        if response_messages.is_empty() {
            for m in &full_history {
                let role = m
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_string();
                let content = m.get("content").map(|c| py_str(Some(c)));
                response_messages.push(ChatMessage {
                    role,
                    content,
                    tool_call_id: None,
                    tool_name: None,
                    tool_arguments: None,
                });
            }
        }
        ChatExecution {
            response: ChatResponse {
                status: "success".into(),
                conversation_id: conv_id,
                trace_id: Some(trace_id),
                answer: Some(answer),
                messages: response_messages,
                error: None,
            },
            http_status: 200,
            error_detail: None,
            streamed_tokens,
        }
    }
}

//! Working memory (`MemoryManager` WM helpers from `memory_runtime/memory_manager.py`).

use amf_contract::{ReadRequest, WriteRequest};
use serde_json::{json, Map, Value};

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

pub async fn get_wm(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
    conversation_id: &str,
) -> Option<Value> {
    backend
        .read(ReadRequest {
            tenant_id: tenant_id.into(),
            workspace_id: workspace_id.into(),
            tier: "wm".into(),
            conversation_id: None,
            task_id: Some(conversation_id.into()),
            user_id: Some(user_id.into()),
            key: None,
            query: None,
            limit: None,
            top_k: None,
            scopes: None,
            actor_user_id: Some(actor_id.into()),
            actor_role: Some(actor_role.into()),
        })
        .await
        .ok()
        .filter(|v| !v.is_null())
}

#[allow(clippy::too_many_arguments)]
pub async fn put_wm(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
    conversation_id: &str,
    state: &Map<String, Value>,
) -> anyhow::Result<Value> {
    backend
        .write(WriteRequest {
            tenant_id: tenant_id.into(),
            workspace_id: workspace_id.into(),
            tier: "wm".into(),
            scope: "user".into(),
            content: String::new(),
            metadata: {
                let mut m = Map::new();
                m.insert("user_id".into(), json!(user_id));
                m.insert("task_id".into(), json!(conversation_id));
                m.insert("state".into(), Value::Object(state.clone()));
                m
            },
            target: None,
            conversation_id: None,
            task_id: Some(conversation_id.into()),
            user_id: Some(user_id.into()),
            key: None,
            value: None,
            subject: None,
            relation: None,
            obj: None,
            state: None,
            ttl_s: None,
            actor_user_id: Some(actor_id.into()),
            actor_role: Some(actor_role.into()),
        })
        .await
        .map(|data| json!({"status": "success", "data": data}))
        .map_err(|e| anyhow::anyhow!("{}", e.detail))
}

pub fn next_wm_step(state: Option<&Value>) -> Option<Map<String, Value>> {
    let obj = state?.as_object()?;
    if obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase()
        != "active"
    {
        return None;
    }
    for s in obj.get("steps")?.as_array()? {
        let Some(so) = s.as_object() else { continue };
        let st = so
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("todo")
            .to_lowercase();
        let text = so.get("text").and_then(Value::as_str).unwrap_or("");
        if st != "done" && !text.trim().is_empty() {
            let id = so
                .get("id")
                .map(|v| crate::util::py_str(Some(v)))
                .unwrap_or_default();
            return Some(
                json!({"id": id, "text": text, "status": st})
                    .as_object()
                    .cloned()
                    .unwrap(),
            );
        }
    }
    None
}

pub fn has_active_step_mode_wm(state: Option<&Value>) -> bool {
    let Some(obj) = state.and_then(Value::as_object) else {
        return false;
    };
    if obj
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase()
        != "step_mode"
    {
        return false;
    }
    next_wm_step(Some(&Value::Object(obj.clone()))).is_some()
}

#[allow(clippy::too_many_arguments)]
pub async fn manage_working_memory(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
    conversation_id: &str,
    args: &Value,
) -> Value {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    match action.as_str() {
        "get" => {
            let state = get_wm(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
            )
            .await;
            json!({"status": "success", "data": state.unwrap_or(Value::Null)})
        }
        "start" => {
            let goal = args
                .get("goal")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if goal.is_empty() {
                return json!({"status": "error", "message": "goal is required"});
            }
            if let Some(existing) = get_wm(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
            )
            .await
            {
                if existing
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .eq_ignore_ascii_case("active")
                {
                    return json!({"status": "error", "message": "wm already active for this conversation; cancel or complete it first", "data": existing});
                }
            }
            let steps = normalize_wm_steps(args.get("steps"));
            let mut state = base_state(conversation_id, user_id);
            state.insert("goal".into(), json!(goal));
            state.insert("steps".into(), Value::Array(steps));
            if let Some(notes) = args
                .get("notes")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                state.insert("notes".into(), json!(notes));
            }
            write_result(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
                state,
            )
            .await
        }
        "cancel" | "complete" => {
            let Some(existing) = get_wm(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
            )
            .await
            else {
                return json!({"status": "error", "message": if action == "cancel" { "no wm state found to cancel" } else { "no wm state found to complete" }});
            };
            let mut obj = existing.as_object().cloned().unwrap_or_default();
            let cur = obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if cur == "done" || cur == "cancelled" {
                return json!({"status": "success", "data": Value::Object(obj)});
            }
            let now = now_iso();
            if action == "cancel" {
                obj.insert("status".into(), json!("cancelled"));
                if let Some(r) = args
                    .get("reason")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    obj.insert("cancel_reason".into(), json!(r));
                }
            } else {
                obj.insert("status".into(), json!("done"));
                if let Some(s) = args
                    .get("summary")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                {
                    obj.insert("completion_summary".into(), json!(s));
                }
            }
            obj.insert("completed_at".into(), json!(now.clone()));
            obj.insert("updated_at".into(), json!(now));
            write_result(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
                obj,
            )
            .await
        }
        "update_step" => {
            let Some(existing) = get_wm(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
            )
            .await
            else {
                return json!({"status": "error", "message": "no wm state found"});
            };
            let mut obj = existing.as_object().cloned().unwrap_or_default();
            if obj.get("status").and_then(Value::as_str).unwrap_or("") != "active" {
                return json!({"status": "error", "message": "wm is not active"});
            }
            let step_id = args
                .get("step_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            let status = args
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if step_id.is_empty() {
                return json!({"status": "error", "message": "step_id is required"});
            }
            if !matches!(status.as_str(), "todo" | "doing" | "done") {
                return json!({"status": "error", "message": "status must be one of: todo, doing, done"});
            }
            let mut steps = obj
                .get("steps")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut found = false;
            for s in &mut steps {
                if let Some(so) = s.as_object_mut() {
                    if so
                        .get("id")
                        .map(|v| crate::util::py_str(Some(v)))
                        .unwrap_or_default()
                        == step_id
                    {
                        so.insert("status".into(), json!(status));
                        found = true;
                        break;
                    }
                }
            }
            if !found {
                return json!({"status": "error", "message": format!("step_id not found: {step_id}")});
            }
            obj.insert("steps".into(), Value::Array(steps));
            obj.insert("updated_at".into(), json!(now_iso()));
            write_result(
                backend,
                tenant_id,
                workspace_id,
                user_id,
                actor_id,
                actor_role,
                conversation_id,
                obj,
            )
            .await
        }
        _ => json!({"status": "error", "message": format!("unsupported action: {action}")}),
    }
}

fn base_state(conversation_id: &str, user_id: &str) -> Map<String, Value> {
    json!({
        "wm_id": conversation_id,
        "conversation_id": conversation_id,
        "user_id": user_id,
        "status": "active",
        "created_at": now_iso(),
        "updated_at": now_iso(),
        "goal": "",
        "steps": [],
        "notes": "",
    })
    .as_object()
    .cloned()
    .unwrap_or_default()
}

fn normalize_wm_steps(raw: Option<&Value>) -> Vec<Value> {
    raw.and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .enumerate()
                .filter_map(|(i, v)| {
                    let o = v.as_object()?;
                    let text = o
                        .get("text")
                        .or_else(|| o.get("title"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if text.is_empty() {
                        return None;
                    }
                    let id = o
                        .get("id")
                        .or_else(|| o.get("step_id"))
                        .map(|v| crate::util::py_str(Some(v)))
                        .unwrap_or_else(|| (i + 1).to_string());
                    let st_raw = o
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("todo")
                        .to_lowercase();
                    let st = if matches!(st_raw.as_str(), "todo" | "doing" | "done") {
                        st_raw
                    } else {
                        "todo".into()
                    };
                    Some(json!({"id": id, "text": text, "status": st}))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[allow(clippy::too_many_arguments)]
async fn write_result(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
    conversation_id: &str,
    state: Map<String, Value>,
) -> Value {
    match put_wm(
        backend,
        tenant_id,
        workspace_id,
        user_id,
        actor_id,
        actor_role,
        conversation_id,
        &state,
    )
    .await
    {
        Ok(r) if r.get("status").and_then(Value::as_str) == Some("success") => {
            json!({"status": "success", "data": Value::Object(state)})
        }
        Ok(other) => other,
        Err(e) => json!({"status": "error", "message": e.to_string()}),
    }
}

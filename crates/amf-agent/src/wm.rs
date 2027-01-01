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
    put_wm_with_ttl(
        backend,
        tenant_id,
        workspace_id,
        user_id,
        actor_id,
        actor_role,
        conversation_id,
        state,
        default_wm_ttl_s(),
    )
    .await
}

pub const DEFAULT_WM_TTL_S: i64 = 7 * 24 * 3600;

/// Default WM TTL from policy/env (`wm_ttl_s`, env `WM_TTL_S`, fallback 7 days = 604800s).
pub fn default_wm_ttl_s() -> i64 {
    std::env::var("WM_TTL_S")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|n| *n > 0)
        .unwrap_or(DEFAULT_WM_TTL_S)
}

#[allow(clippy::too_many_arguments)]
pub async fn put_wm_with_ttl(
    backend: &dyn amf_contract::MemoryBackend,
    tenant_id: &str,
    workspace_id: &str,
    user_id: &str,
    actor_id: &str,
    actor_role: &str,
    conversation_id: &str,
    state: &Map<String, Value>,
    wm_ttl_s: i64,
) -> anyhow::Result<Value> {
    let ttl_s = if wm_ttl_s > 0 {
        wm_ttl_s
    } else {
        default_wm_ttl_s()
    };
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
                m.insert("ttl_s".into(), json!(ttl_s));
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
            ttl_s: Some(ttl_s),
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
        .trim()
        .to_lowercase()
        != "active"
    {
        return None;
    }
    for s in obj.get("steps")?.as_array()? {
        let Some(so) = s.as_object() else { continue };
        let st = so
            .get("status")
            .map(|v| crate::util::py_str(Some(v)))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "todo".into())
            .trim()
            .to_lowercase();
        let text = so
            .get("text")
            .map(|v| crate::util::py_str(Some(v)).trim().to_string())
            .unwrap_or_default();
        if st != "done" && !text.trim().is_empty() {
            let id = so
                .get("id")
                .map(|v| crate::util::py_str(Some(v)))
                .unwrap_or_default()
                .trim()
                .to_string();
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
    let mode = obj
        .get("mode")
        .map(|v| crate::util::py_str(Some(v)).trim().to_lowercase())
        .unwrap_or_default();
    if mode != "step_mode" {
        return false;
    }
    let status = obj
        .get("status")
        .map(|v| crate::util::py_str(Some(v)).trim().to_lowercase())
        .unwrap_or_default();
    if status != "active" {
        return false;
    }
    let Some(steps) = obj.get("steps").and_then(Value::as_array) else {
        return false;
    };
    for step in steps {
        let Some(so) = step.as_object() else { continue };
        let st = so
            .get("status")
            .map(|v| crate::util::py_str(Some(v)))
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "todo".into())
            .trim()
            .to_lowercase();
        let text = so
            .get("text")
            .map(|v| crate::util::py_str(Some(v)).trim().to_string())
            .unwrap_or_default();
        if !text.is_empty() && st != "done" {
            return true;
        }
    }
    false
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
            if !obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("active")
            {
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

#[cfg(test)]
mod tests {
    use super::*;
    use amf_contract::{
        BackendError, DeleteRequest, GetRequest, MemoryBackend, ReadRequest, SearchRequest,
        WriteRequest,
    };
    use async_trait::async_trait;
    use parking_lot::Mutex;

    struct WmBackend {
        state: Mutex<Option<Value>>,
        last_write: Mutex<Option<WriteRequest>>,
    }

    #[async_trait]
    impl MemoryBackend for WmBackend {
        fn name(&self) -> &str {
            "wm"
        }
        async fn write(&self, req: WriteRequest) -> Result<Value, BackendError> {
            if let Some(st) = req.metadata.get("state") {
                *self.state.lock() = Some(st.clone());
            }
            *self.last_write.lock() = Some(req);
            Ok(json!({"status": "success"}))
        }
        async fn search(&self, _r: SearchRequest) -> Result<Value, BackendError> {
            Ok(json!({"hits": []}))
        }
        async fn read(&self, _r: ReadRequest) -> Result<Value, BackendError> {
            Ok(self.state.lock().clone().unwrap_or(Value::Null))
        }
        async fn get(&self, _r: GetRequest) -> Result<Value, BackendError> {
            Ok(Value::Null)
        }
        async fn delete(&self, _r: DeleteRequest) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn stats(&self, _t: &str, _w: &str) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn rebuild_index(&self, _t: &str, _w: &str) -> Result<Value, BackendError> {
            Ok(json!({}))
        }
        async fn status(&self) -> Value {
            json!({})
        }
    }

    #[tokio::test]
    async fn wm_lifecycle_and_default_7_day_ttl() {
        let backend = WmBackend {
            state: Mutex::new(None),
            last_write: Mutex::new(None),
        };
        let b = &backend;
        let start = manage_working_memory(b, "t", "w", "u1", "u1", "user", "conv1", &json!({
            "action": "start", "goal": "Build X", "steps": [{"id": "1", "text": "Do A"}, {"id": "2", "text": "Do B"}]
        })).await;
        assert_eq!(start["status"], "success");
        assert_eq!(start["data"]["status"], "active");
        let w = backend.last_write.lock().clone().unwrap();
        assert_eq!(
            w.ttl_s,
            Some(604800),
            "default WM TTL must be 7 days (604800s)"
        );
        assert_eq!(
            w.metadata.get("ttl_s").and_then(Value::as_i64),
            Some(604800)
        );

        // Duplicate start rejected while active.
        let dup = manage_working_memory(
            b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "conv1",
            &json!({"action": "start", "goal": "Y"}),
        )
        .await;
        assert_eq!(dup["status"], "error");
        assert!(dup["message"]
            .as_str()
            .unwrap()
            .contains("wm already active"));

        let upd = manage_working_memory(
            b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "conv1",
            &json!({"action": "update_step", "step_id": "1", "status": "done"}),
        )
        .await;
        assert_eq!(upd["status"], "success");
        let next = next_wm_step(backend.state.lock().as_ref());
        assert_eq!(next.unwrap()["id"], "2", "next_wm_step skips done steps");

        let bad_status = manage_working_memory(
            b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "conv1",
            &json!({"action": "update_step", "step_id": "2", "status": "invalid"}),
        )
        .await;
        assert_eq!(bad_status["status"], "error");

        let cancelled = manage_working_memory(
            b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "conv1",
            &json!({"action": "cancel", "reason": "user asked"}),
        )
        .await;
        assert_eq!(cancelled["status"], "success");
        assert_eq!(cancelled["data"]["status"], "cancelled");
        assert_eq!(cancelled["data"]["cancel_reason"], "user asked");

        let completed_after_cancel = manage_working_memory(
            b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "conv1",
            &json!({"action": "complete", "summary": "x"}),
        )
        .await;
        assert_eq!(completed_after_cancel["status"], "success");
        assert_eq!(
            completed_after_cancel["data"]["status"], "cancelled",
            "cancelled is terminal"
        );

        let not_active_upd = manage_working_memory(
            b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "conv1",
            &json!({"action": "update_step", "step_id": "2", "status": "done"}),
        )
        .await;
        assert_eq!(not_active_upd["status"], "error");

        // Complete active task -> done is terminal too.
        let b2 = WmBackend {
            state: Mutex::new(Some(
                json!({"wm_id": "c2", "status": "active", "goal": "G", "steps": []}),
            )),
            last_write: Mutex::new(None),
        };
        let done = manage_working_memory(
            &b2,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "c2",
            &json!({"action": "complete", "summary": "finished"}),
        )
        .await;
        assert_eq!(done["data"]["status"], "done");
        assert_eq!(done["data"]["completion_summary"], "finished");
        let cancel_after_done = manage_working_memory(
            &b2,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "c2",
            &json!({"action": "cancel"}),
        )
        .await;
        assert_eq!(cancel_after_done["data"]["status"], "done");

        // Policy/custom wm_ttl_s honored via put_wm_with_ttl.
        put_wm_with_ttl(&b2, "t", "w", "u1", "u1", "user", "c2", &Map::new(), 120)
            .await
            .unwrap();
        assert_eq!(b2.last_write.lock().as_ref().unwrap().ttl_s, Some(120));
    }

    #[tokio::test]
    async fn wm_policy_ttl_from_config() {
        let b = WmBackend {
            state: Mutex::new(None),
            last_write: Mutex::new(None),
        };
        let policy = crate::context_builder::MemoryPolicy::from_config(&json!({"wm_ttl_s": 3600}));
        put_wm_with_ttl(
            &b,
            "t",
            "w",
            "u1",
            "u1",
            "user",
            "c",
            &Map::new(),
            policy.wm_ttl_s,
        )
        .await
        .unwrap();
        assert_eq!(b.last_write.lock().as_ref().unwrap().ttl_s, Some(3600));
    }
}

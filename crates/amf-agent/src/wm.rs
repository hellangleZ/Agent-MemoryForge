//! Step-mode in-memory state-machine helpers.
//!
//! Step state is persisted in conversation metadata (session state, key
//! `active_step_mode`), never in the memory tiers — the memory store only holds
//! `preferences`, `semantic`, and `stm`. Nothing in this module talks to a
//! `MemoryBackend`.
//!
//! The state object shape is produced by `step_mode::build_wm_state_for_steps`:
//! `{"wm_id", "conversation_id", "user_id", "mode": "step_mode", "status": "active",
//! "goal", "steps": [{"id", "text", "status"}], ...}` so
//! `turn_support::build_step_mode_steering_prompt` works unchanged.

use serde_json::{json, Map, Value};

/// Metadata key under which the active step-mode state JSON object is stored in
/// conversation metadata (session state).
pub const ACTIVE_STEP_MODE_META_KEY: &str = "active_step_mode";

fn now_iso() -> String {
    chrono::Utc::now().to_rfc3339()
}

/// Returns `Some(next_step)` when the state is active and has a non-empty step
/// that is not `done`. `next_step` is `{"id", "text", "status"}`.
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

/// Pure step-mode state transition used by the `manage_working_memory` tool.
///
/// Takes the current conversation-scoped state (if any) and the tool arguments,
/// and returns the updated state object plus the tool result envelope.
/// `updated == None` means the state was not changed (read-only `get`, or an
/// error); callers only persist `updated` into conversation metadata when
/// `Some`.
///
/// Result envelope is `{"status": "success" | "error", ("data" | "message")}`.
pub struct WmTransition {
    pub updated: Option<Value>,
    pub result: Value,
}

pub fn apply_wm_action(
    conversation_id: &str,
    user_id: &str,
    current_state: Option<&Value>,
    args: &Value,
) -> WmTransition {
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_lowercase();
    let existing = current_state.filter(|v| !v.is_null());
    let err = |message: String| WmTransition {
        updated: None,
        result: json!({"status": "error", "message": message}),
    };
    let ok = |state: Value| WmTransition {
        updated: Some(state.clone()),
        result: json!({"status": "success", "data": state}),
    };
    match action.as_str() {
        "get" => WmTransition {
            updated: None,
            result: json!({"status": "success", "data": existing.cloned().unwrap_or(Value::Null)}),
        },
        "start" => {
            let goal = args
                .get("goal")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if goal.is_empty() {
                return err("goal is required".into());
            }
            if let Some(existing) = existing {
                if existing
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .eq_ignore_ascii_case("active")
                {
                    return WmTransition {
                        updated: None,
                        result: json!({
                            "status": "error",
                            "message": "wm already active for this conversation; cancel or complete it first",
                            "data": existing,
                        }),
                    };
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
            ok(Value::Object(state))
        }
        "cancel" | "complete" => {
            let Some(existing) = existing else {
                return err(if action == "cancel" {
                    "no wm state found to cancel".into()
                } else {
                    "no wm state found to complete".into()
                });
            };
            let mut obj = existing.as_object().cloned().unwrap_or_default();
            let cur = obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if cur == "done" || cur == "cancelled" {
                return WmTransition {
                    updated: None,
                    result: json!({"status": "success", "data": Value::Object(obj)}),
                };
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
            ok(Value::Object(obj))
        }
        "update_step" => {
            if action == "update_step" && existing.is_none() {
                return err("no wm state found".into());
            }
            let existing = existing.unwrap_or(&Value::Null);
            let mut obj = existing.as_object().cloned().unwrap_or_default();
            if !obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("active")
            {
                return err("wm is not active".into());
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
                return err("step_id is required".into());
            }
            if !matches!(status.as_str(), "todo" | "doing" | "done") {
                return err("status must be one of: todo, doing, done".into());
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
                return err(format!("step_id not found: {step_id}"));
            }
            obj.insert("steps".into(), Value::Array(steps));
            obj.insert("updated_at".into(), json!(now_iso()));
            ok(Value::Object(obj))
        }
        _ => err(format!("unsupported action: {action}")),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn run_step(state: &mut Option<Value>, args: Value) -> Value {
        let t = apply_wm_action("conv1", "u1", state.as_ref(), &args);
        if let Some(updated) = t.updated {
            if t.result["status"] == "success" {
                *state = Some(updated);
            }
        }
        t.result
    }

    #[test]
    fn wm_state_machine_lifecycle_is_pure() {
        let mut state: Option<Value> = None;
        let start = run_step(
            &mut state,
            json!({"action": "start", "goal": "Build X", "steps": [{"id": "1", "text": "Do A"}, {"id": "2", "text": "Do B"}]}),
        );
        assert_eq!(start["status"], "success");
        assert_eq!(start["data"]["status"], "active");
        assert_eq!(state.as_ref().unwrap()["goal"], "Build X");

        // Duplicate start rejected while active.
        let dup = run_step(&mut state, json!({"action": "start", "goal": "Y"}));
        assert_eq!(dup["status"], "error");
        assert!(dup["message"]
            .as_str()
            .unwrap()
            .contains("wm already active"));

        let upd = run_step(
            &mut state,
            json!({"action": "update_step", "step_id": "1", "status": "done"}),
        );
        assert_eq!(upd["status"], "success");
        let next = next_wm_step(state.as_ref());
        assert_eq!(next.unwrap()["id"], "2", "next_wm_step skips done steps");

        let bad_status = run_step(
            &mut state,
            json!({"action": "update_step", "step_id": "2", "status": "invalid"}),
        );
        assert_eq!(bad_status["status"], "error");

        let cancelled = run_step(
            &mut state,
            json!({"action": "cancel", "reason": "user asked"}),
        );
        assert_eq!(cancelled["status"], "success");
        assert_eq!(cancelled["data"]["status"], "cancelled");
        assert_eq!(cancelled["data"]["cancel_reason"], "user asked");

        let completed_after_cancel =
            run_step(&mut state, json!({"action": "complete", "summary": "x"}));
        assert_eq!(completed_after_cancel["status"], "success");
        assert_eq!(
            completed_after_cancel["data"]["status"], "cancelled",
            "cancelled is terminal"
        );

        let not_active_upd = run_step(
            &mut state,
            json!({"action": "update_step", "step_id": "2", "status": "done"}),
        );
        assert_eq!(not_active_upd["status"], "error");
    }

    #[test]
    fn wm_complete_is_terminal_and_get_does_not_mutate() {
        let mut state: Option<Value> = Some(
            json!({"wm_id": "c2", "status": "active", "goal": "G", "steps": []}),
        );
        let done = run_step(
            &mut state,
            json!({"action": "complete", "summary": "finished"}),
        );
        assert_eq!(done["data"]["status"], "done");
        assert_eq!(done["data"]["completion_summary"], "finished");
        let cancel_after_done = run_step(&mut state, json!({"action": "cancel"}));
        assert_eq!(cancel_after_done["data"]["status"], "done");

        let before = state.clone();
        let t = apply_wm_action("c2", "u1", state.as_ref(), &json!({"action": "get"}));
        assert!(t.updated.is_none(), "get must not produce a state update");
        assert_eq!(t.result["data"], state.unwrap());
        assert_eq!(before.unwrap()["status"], "done");
    }

    #[test]
    fn wm_action_on_missing_state_errors_for_mutations() {
        let mut state: Option<Value> = None;
        for action in ["update_step", "cancel", "complete"] {
            let r = run_step(&mut state, json!({"action": action}));
            assert_eq!(r["status"], "error", "action={action}");
            assert!(state.is_none());
        }
        let r = run_step(&mut state, json!({"action": "get"}));
        assert_eq!(r["status"], "success");
        assert!(r["data"].is_null());
        assert!(state.is_none());
    }
}

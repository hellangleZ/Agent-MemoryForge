//! Execution loop and LLM response normalization matching `agent_memory_framework/execution_loop.py` and `llm.py`.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Instant;

use crate::util::{compact_json_sorted, py_str};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NormalizedToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

impl NormalizedToolCall {
    /// Python `normalize_tool_calls` dict shape: `{"id", "name", "arguments"}`.
    pub fn to_python_value(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "arguments": self.arguments,
        })
    }

    /// Parsed arguments for execution (`execution_loop.py` parses JSON-string `arguments`).
    pub fn parsed_arguments(&self) -> Value {
        parse_tool_arguments(&self.arguments)
    }
}

pub fn parse_tool_arguments(raw: &Value) -> Value {
    match raw {
        Value::String(s) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
        Value::Null => json!({}),
        Value::Object(_) => raw.clone(),
        other => other.clone(),
    }
}

pub fn normalize_tool_calls(response: &Value) -> anyhow::Result<Vec<NormalizedToolCall>> {
    if response.is_null() {
        return Ok(Vec::new());
    }
    // Azure / Responses `output` array of `function_call` items:
    // returns raw `arguments` (string or dict, may be None) like Python `llm.py`.
    if let Some(out_field) = response.get("output") {
        let Some(output) = out_field.as_array() else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for item in output {
            if item.get("type").and_then(Value::as_str) == Some("function_call") {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                if name.is_empty() {
                    anyhow::bail!("Invalid tool call: missing name");
                }
                let arguments = item.get("arguments").cloned().unwrap_or(Value::Null);
                let id = item
                    .get("call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                out.push(NormalizedToolCall {
                    id,
                    name,
                    arguments,
                });
            }
        }
        return Ok(out);
    }
    if response.get("output_text").is_some() && response.get("tool_calls").is_none() {
        return Ok(Vec::new());
    }
    let tc_list = response.get("tool_calls").cloned().or_else(|| {
        response
            .get("choices")
            .and_then(Value::as_array)
            .and_then(|c| c.first())
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("tool_calls"))
            .cloned()
    });
    let Some(tc_val) = tc_list else {
        return Ok(Vec::new());
    };
    if tc_val.is_null() {
        return Ok(Vec::new());
    }
    let arr = tc_val
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("Invalid tool_calls: expected list"))?;
    let mut out = Vec::new();
    for tc in arr {
        let obj = tc
            .as_object()
            .ok_or_else(|| anyhow::anyhow!("Invalid tool call: expected dict"))?;
        let func_obj = obj
            .get("function")
            .and_then(Value::as_object)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("Invalid tool call: missing function object"))?;
        let name = func_obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if name.is_empty() {
            anyhow::bail!("Invalid tool call: missing function.name");
        }
        let arguments = func_obj.get("arguments").cloned().unwrap_or(Value::Null);
        let id = obj
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        out.push(NormalizedToolCall {
            id,
            name,
            arguments,
        });
    }
    Ok(out)
}

pub fn extract_text_response(resp: &Value) -> String {
    if let Some(msg) = response_message(resp) {
        match msg.get("content") {
            Some(Value::String(s)) => return s.clone(),
            Some(Value::Array(blocks)) => {
                let parts: Vec<&str> = blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect();
                if !parts.is_empty() {
                    return parts.join("\n");
                }
            }
            _ => {}
        }
    }
    if let Some(t) = resp.get("output_text").and_then(Value::as_str) {
        return t.to_string();
    }
    if let Some(arr) = resp.get("output").and_then(Value::as_array) {
        let mut chunks = Vec::new();
        for item in arr {
            if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                let text: Vec<&str> = blocks
                    .iter()
                    .filter_map(|b| b.get("text").and_then(Value::as_str))
                    .collect();
                if !text.is_empty() {
                    chunks.push(text.join(""));
                }
            }
        }
        if !chunks.is_empty() {
            return chunks.join("\n");
        }
    }
    if let Some(s) = resp.get("_raw_text").and_then(Value::as_str) {
        return s.to_string();
    }
    String::new()
}

pub fn extract_response_id(resp: &Value) -> Option<String> {
    resp.get("id")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty() && !s.starts_with("chatcmpl-"))
}

pub fn response_message(resp: &Value) -> Option<&Value> {
    resp.get("choices")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("message"))
        .or_else(|| resp.get("message"))
}

pub fn tool_result_summary(result: &Value) -> Map<String, Value> {
    let mut summary = Map::new();
    let ty = match result {
        Value::Object(_) => "dict",
        Value::Array(_) => "list",
        Value::String(_) => "str",
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(n) if n.is_i64() || n.is_u64() => "int",
        Value::Number(_) => "float",
    };
    summary.insert("type".into(), Value::String(ty.into()));
    match result {
        Value::Object(obj) => {
            summary.insert(
                "status".into(),
                obj.get("status").cloned().unwrap_or(Value::Null),
            );
            let mut keys: Vec<String> = obj.keys().cloned().collect();
            keys.sort();
            summary.insert(
                "keys".into(),
                Value::Array(keys.into_iter().map(Value::String).collect()),
            );
            if obj.contains_key("error") || obj.contains_key("message") {
                let has_err = obj
                    .get("error")
                    .map(|v| !v.is_null() && v.as_str() != Some(""))
                    .unwrap_or(false)
                    || obj
                        .get("message")
                        .map(|v| !v.is_null() && v.as_str() != Some(""))
                        .unwrap_or(false);
                summary.insert("has_error".into(), Value::Bool(has_err));
            }
            if let Some(data) = obj.get("data") {
                match data {
                    Value::Array(arr) => {
                        summary.insert("item_count".into(), json!(arr.len()));
                        summary.insert("hit_count".into(), json!(arr.len()));
                    }
                    Value::Object(dobj) => {
                        let mut dk: Vec<String> = dobj.keys().cloned().collect();
                        dk.sort();
                        summary.insert(
                            "data_keys".into(),
                            Value::Array(dk.into_iter().map(Value::String).collect()),
                        );
                        if let Some(hits) = dobj.get("hits").and_then(Value::as_array) {
                            summary.insert("hit_count".into(), json!(hits.len()));
                        } else {
                            summary.insert("item_count".into(), json!(dobj.len()));
                        }
                    }
                    Value::Null => {
                        summary.insert("item_count".into(), json!(0));
                    }
                    other => {
                        let dt = match other {
                            Value::String(_) => "str",
                            Value::Number(_) => "int",
                            Value::Bool(_) => "bool",
                            _ => "object",
                        };
                        summary.insert("data_type".into(), Value::String(dt.into()));
                    }
                }
            }
        }
        Value::Array(arr) => {
            summary.insert("item_count".into(), json!(arr.len()));
        }
        _ => {}
    }
    summary
}

#[derive(Debug, Clone)]
pub struct ToolHookEvent {
    pub event_type: String,
    pub tool_name: String,
    pub tool_call_id: String,
    pub tool_args: Option<Map<String, Value>>,
    pub ok: Option<bool>,
    pub duration_ms: Option<f64>,
    pub result_summary: Option<Map<String, Value>>,
}

pub type ToolExecCallback = Arc<
    dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = anyhow::Result<Value>> + Send>>
        + Send
        + Sync,
>;

pub type ToolHookCallback = Arc<dyn Fn(&ToolHookEvent) + Send + Sync>;

pub struct ExecutionLoopConfig {
    pub max_tool_turns: i64,
    pub max_retries: u32,
    pub repeated_tool_call_limit: usize,
    pub tool_timeout_s: f64,
}

impl Default for ExecutionLoopConfig {
    fn default() -> Self {
        Self {
            max_tool_turns: 12,
            max_retries: 3,
            repeated_tool_call_limit: 3,
            tool_timeout_s: 30.0,
        }
    }
}

pub struct ExecutionLoopRunner<'a> {
    pub llm: &'a dyn crate::LlmClient,
    pub model: String,
    pub tools: Vec<Value>,
    pub temperature: f64,
    pub config: ExecutionLoopConfig,
    pub on_tool_hook: Option<ToolHookCallback>,
}

impl ExecutionLoopRunner<'_> {
    pub async fn run(
        &self,
        mut messages: Vec<Value>,
        execute_tool: ToolExecCallback,
    ) -> anyhow::Result<String> {
        let mut turn_count = 0i64;
        let max_turns = self.config.max_tool_turns.max(0);
        let mut last_tool_sig: Option<String> = None;
        let mut repeated_count = 0usize;
        let mut previous_response_id: Option<String> = None;

        while turn_count < max_turns {
            turn_count += 1;
            let call_prompt = if previous_response_id.is_some() && !self.tools.is_empty() {
                let tail: Vec<Value> = messages
                    .iter()
                    .rev()
                    .take_while(|m| m.get("role").and_then(Value::as_str) == Some("tool"))
                    .cloned()
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .map(|m| {
                        json!({
                            "type": "function_call_output",
                            "call_id": m.get("tool_call_id").cloned().unwrap_or(Value::Null),
                            "output": m.get("content").cloned().unwrap_or(Value::String(String::new())),
                        })
                    })
                    .collect();
                if tail.is_empty() {
                    messages.clone()
                } else {
                    tail
                }
            } else {
                messages.clone()
            };
            let max_attempts = self.config.max_retries.max(1);
            let mut resp_opt = None;
            let mut last_err = None;
            for attempt in 0..max_attempts {
                match self
                    .llm
                    .complete_with_prev(
                        &self.model,
                        call_prompt.clone(),
                        &self.tools,
                        Some(self.temperature),
                        previous_response_id.as_deref(),
                    )
                    .await
                {
                    Ok(v) => {
                        resp_opt = Some(v);
                        break;
                    }
                    Err(e) => {
                        let lower = e.to_string().to_lowercase();
                        let retriable = lower.contains("500")
                            || lower.contains("server_error")
                            || lower.contains("429")
                            || lower.contains("rate_limit")
                            || lower.contains("timeout")
                            || lower.contains("temporarily")
                            || lower.contains("llm http 5");
                        if !retriable || attempt + 1 >= max_attempts {
                            last_err = Some(e);
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(
                            (250 * (attempt as u64 + 1)).min(1000),
                        ))
                        .await;
                    }
                }
            }
            if let Some(err) = last_err {
                return Err(err);
            }
            let response = match resp_opt {
                Some(v) => v,
                None => anyhow::bail!("Execution failed on turn {turn_count}"),
            };
            let tool_calls = normalize_tool_calls(&response).unwrap_or_default();
            if tool_calls.is_empty() {
                let text = extract_text_response(&response);
                return Ok(text);
            }

            let response_id = extract_response_id(&response);
            for tc in &tool_calls {
                if tc.name.is_empty() {
                    continue;
                }
                let tc_args = parse_tool_arguments(&tc.arguments);
                let sig = format!("{}:{}", tc.name, compact_json_sorted(&tc_args));
                if last_tool_sig.as_deref() == Some(sig.as_str()) {
                    repeated_count += 1;
                } else {
                    last_tool_sig = Some(sig);
                    repeated_count = 1;
                }
                if self.config.repeated_tool_call_limit > 0
                    && repeated_count > self.config.repeated_tool_call_limit
                {
                    return Ok(format!(
                        "我停止了重复工具调用，避免继续空转。重复的工具是：{}。请换个更具体的问题再试。",
                        tc.name
                    ));
                }

                let hook_start = ToolHookEvent {
                    event_type: "tool.start".into(),
                    tool_name: tc.name.clone(),
                    tool_call_id: tc.id.clone(),
                    tool_args: tc_args.as_object().cloned(),
                    ok: None,
                    duration_ms: None,
                    result_summary: None,
                };
                if let Some(cb) = &self.on_tool_hook {
                    cb(&hook_start);
                }
                let started = Instant::now();
                let exec_fut = execute_tool(tc.name.clone(), tc_args.clone());
                let result = match tokio::time::timeout(
                    std::time::Duration::from_secs_f64(
                        self.config.tool_timeout_s.clamp(0.1, 600.0),
                    ),
                    exec_fut,
                )
                .await
                {
                    Ok(Ok(v)) => v,
                    Ok(Err(e)) => {
                        json!({"status": "error", "error": format!("tool {} failed: {}", tc.name, e)})
                    }
                    Err(_) => {
                        json!({"status": "error", "error": format!("Tool timed out: {}", tc.name)})
                    }
                };
                let duration_ms = started.elapsed().as_secs_f64() * 1000.0;
                let tool_ok = result.get("status").and_then(Value::as_str) != Some("error");
                let hook_end = ToolHookEvent {
                    event_type: "tool.end".into(),
                    tool_name: tc.name.clone(),
                    tool_call_id: tc.id.clone(),
                    tool_args: None,
                    ok: Some(tool_ok),
                    duration_ms: Some((duration_ms * 1000.0).round() / 1000.0),
                    result_summary: Some(tool_result_summary(&result)),
                };
                if let Some(cb) = &self.on_tool_hook {
                    cb(&hook_end);
                }

                let args_str = match &tc.arguments {
                    Value::String(s) => s.clone(),
                    other => serde_json::to_string(other).unwrap_or_else(|_| "{}".into()),
                };
                messages.push(json!({
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": tc.id,
                        "type": "function",
                        "function": {"name": tc.name, "arguments": args_raw_placeholder(&args_str)}
                    }]
                }));
                messages.push(json!({
                    "role": "tool",
                    "tool_call_id": tc.id,
                    "content": py_str(Some(&result)),
                    "name": tc.name,
                }));
            }
            if let Some(rid) = response_id {
                previous_response_id = Some(rid);
            }
        }
        Ok("我停止了工具调用，因为连续执行太多轮仍没有产出答案。请换个更具体的问题再试。".into())
    }
}

fn args_raw_placeholder(s: &str) -> String {
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{LlmClient, TokenStream};
    use async_trait::async_trait;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn normalize_tool_calls_azure_shape() {
        let raw = json!({"output": [{"type": "function_call", "name": "search", "arguments": {"q": "x"}, "call_id": "id_1"}]});
        let out = normalize_tool_calls(&raw).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].to_python_value(),
            json!({"id": "id_1", "name": "search", "arguments": {"q": "x"}})
        );
        assert_eq!(out[0].arguments, json!({"q": "x"}));
    }

    #[test]
    fn normalize_tool_calls_chat_completions_shape() {
        let raw = json!({"tool_calls": [{"id": "id_2", "function": {"name": "lookup", "arguments": {"k": 1}}}]});
        let out = normalize_tool_calls(&raw).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].to_python_value(),
            json!({"id": "id_2", "name": "lookup", "arguments": {"k": 1}})
        );
    }

    #[test]
    fn normalize_tool_calls_nested_chat_completions_shape() {
        let raw = json!({"choices": [{"message": {"tool_calls": [{"id": "id_3", "function": {"name": "lookup", "arguments": "{\"k\": 1}"}}]}}]});
        let out = normalize_tool_calls(&raw).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].to_python_value()["arguments"], "{\"k\": 1}");
        assert_eq!(out[0].arguments, "{\"k\": 1}");
        assert_eq!(out[0].parsed_arguments(), json!({"k": 1}));
    }

    #[test]
    fn normalize_tool_calls_invalid_missing_name_raises() {
        let raw = json!({"output": [{"type": "function_call", "name": null, "arguments": {"q": "x"}, "call_id": "c1"}]});
        assert!(normalize_tool_calls(&raw).is_err());

        let raw2 = json!({"tool_calls": [{"id": "x", "function": {"arguments": "{}"}}]});
        assert!(normalize_tool_calls(&raw2).is_err());
        assert!(normalize_tool_calls(
            &json!({"tool_calls": [{"id": "x", "function": {"name": ""}}]})
        )
        .is_err());
        assert!(normalize_tool_calls(&json!({"tool_calls": "not-a-list"})).is_err());
        assert!(normalize_tool_calls(&json!({"tool_calls": ["not-dict"]})).is_err());
        assert!(normalize_tool_calls(&json!({"tool_calls": [{"id": "x"}]})).is_err());
        assert_eq!(normalize_tool_calls(&Value::Null).unwrap(), vec![]);
        assert_eq!(
            normalize_tool_calls(&json!({"tool_calls": null})).unwrap(),
            vec![]
        );
        // Missing arguments defaults to Null (Python fn.get("arguments") -> None)
        let no_args =
            normalize_tool_calls(&json!({"tool_calls": [{"id": "a", "function": {"name": "f"}}]}))
                .unwrap();
        assert_eq!(no_args[0].to_python_value()["arguments"], Value::Null);
    }

    struct ScriptedLlm {
        responses: std::sync::Mutex<Vec<Value>>,
        calls: AtomicUsize,
    }

    #[async_trait]
    impl LlmClient for ScriptedLlm {
        async fn complete(
            &self,
            _model: &str,
            _messages: Vec<Value>,
            _tools: &[Value],
            _temperature: f64,
        ) -> anyhow::Result<Value> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut q = self.responses.lock().unwrap();
            if q.is_empty() {
                Ok(json!({"choices": [{"message": {"content": "ok"}}]}))
            } else {
                Ok(q.remove(0))
            }
        }

        async fn stream(
            &self,
            _model: &str,
            _messages: Vec<Value>,
            _tools: &[Value],
            _temperature: f64,
        ) -> anyhow::Result<TokenStream> {
            anyhow::bail!("not used")
        }
    }

    #[tokio::test]
    async fn execution_loop_stops_repeated_identical_tool_calls_before_max_turns() {
        let llm = ScriptedLlm {
            responses: std::sync::Mutex::new(
                (0..12)
                    .map(|_| {
                        json!({"tool_calls": [{"id": "call_repeat", "function": {"name": "repeat_me", "arguments": "{\"value\":\"same\"}"}}]})
                    })
                    .collect(),
            ),
            calls: AtomicUsize::new(0),
        };
        let executed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let executed_c = executed.clone();
        let exec_cb: ToolExecCallback = std::sync::Arc::new(move |name: String, _args: Value| {
            assert_eq!(name, "repeat_me");
            executed_c.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok(json!({"status": "success"})) })
        });
        let runner = ExecutionLoopRunner {
            llm: &llm,
            model: "m".into(),
            tools: vec![json!({"type": "function", "name": "repeat_me"})],
            temperature: 0.2,
            config: ExecutionLoopConfig {
                max_tool_turns: 12,
                max_retries: 3,
                repeated_tool_call_limit: 3,
                tool_timeout_s: 30.0,
            },
            on_tool_hook: None,
        };
        let result = runner
            .run(vec![json!({"role": "user", "content": "hi"})], exec_cb)
            .await
            .unwrap();
        assert_eq!(executed.load(Ordering::SeqCst), 3);
        assert!(result.contains("重复工具调用"), "got: {result}");
        assert!(!result
            .to_lowercase()
            .contains("maximum number of tool calls"));
    }

    #[tokio::test]
    async fn execution_loop_extracts_chat_completion_object_text() {
        let llm = ScriptedLlm {
            responses: std::sync::Mutex::new(vec![
                json!({"choices": [{"message": {"content": "chat text"}}]}),
            ]),
            calls: AtomicUsize::new(0),
        };
        let exec_cb: ToolExecCallback =
            std::sync::Arc::new(|_, _| Box::pin(async { Ok(json!(null)) }));
        let runner = ExecutionLoopRunner {
            llm: &llm,
            model: "m".into(),
            tools: vec![],
            temperature: 0.2,
            config: ExecutionLoopConfig::default(),
            on_tool_hook: None,
        };
        let out = runner
            .run(vec![json!({"role": "user", "content": "hi"})], exec_cb)
            .await
            .unwrap();
        assert_eq!(out, "chat text");
    }

    #[tokio::test]
    async fn execution_loop_zero_max_retries_still_calls_llm_once() {
        let llm = ScriptedLlm {
            responses: std::sync::Mutex::new(vec![json!({"output_text": "ok"})]),
            calls: AtomicUsize::new(0),
        };
        let exec_cb: ToolExecCallback =
            std::sync::Arc::new(|_, _| Box::pin(async { Ok(json!(null)) }));
        let runner = ExecutionLoopRunner {
            llm: &llm,
            model: "m".into(),
            tools: vec![],
            temperature: 0.2,
            config: ExecutionLoopConfig {
                max_retries: 0,
                ..ExecutionLoopConfig::default()
            },
            on_tool_hook: None,
        };
        let out = runner
            .run(vec![json!({"role": "user", "content": "hi"})], exec_cb)
            .await
            .unwrap();
        assert_eq!(out, "ok");
        assert_eq!(llm.calls.load(Ordering::SeqCst), 1);
    }
}

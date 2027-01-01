use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

fn default_agent() -> String {
    "pm-minimal".into()
}
fn default_temperature() -> f64 {
    0.2
}
fn default_max_tool_turns() -> i64 {
    12
}
fn default_stm_top_k() -> i64 {
    5
}
fn default_stm_max_summaries() -> i64 {
    15
}
fn default_stm_relevance_threshold() -> f64 {
    0.3
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub role: String,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_arguments: Option<Map<String, Value>>,
}

impl ChatMessage {
    pub fn text(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: Some(content.into()),
            tool_call_id: None,
            tool_name: None,
            tool_arguments: None,
        }
    }

    pub fn is_valid_role(role: &str) -> bool {
        matches!(role, "system" | "user" | "assistant" | "tool")
    }

    pub fn to_value(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("role".into(), Value::String(self.role.clone()));
        if let Some(ref c) = self.content {
            obj.insert("content".into(), Value::String(c.clone()));
        }
        if let Some(ref v) = self.tool_call_id {
            obj.insert("tool_call_id".into(), Value::String(v.clone()));
        }
        if let Some(ref v) = self.tool_name {
            obj.insert("tool_name".into(), Value::String(v.clone()));
        }
        if let Some(ref v) = self.tool_arguments {
            obj.insert("tool_arguments".into(), Value::Object(v.clone()));
        }
        Value::Object(obj)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatRequest {
    #[serde(default = "default_agent")]
    pub agent: String,
    pub user_id: String,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default = "default_temperature")]
    pub temperature: f64,
    #[serde(default = "default_max_tool_turns")]
    pub max_tool_turns: i64,
    #[serde(default = "default_stm_top_k")]
    pub stm_top_k: i64,
    #[serde(default = "default_stm_max_summaries")]
    pub stm_max_summaries: i64,
    #[serde(default = "default_stm_relevance_threshold")]
    pub stm_relevance_threshold: f64,
    #[serde(default)]
    pub system_prompt: Option<String>,
}

impl ChatRequest {
    pub fn validate(&self) -> Result<(), String> {
        for m in &self.messages {
            if !ChatMessage::is_valid_role(&m.role) {
                return Err(format!("Invalid role: {}", m.role));
            }
        }
        if self.agent.trim().is_empty() {
            return Err("agent must not be empty".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatResponse {
    pub status: String,
    pub conversation_id: String,
    #[serde(default)]
    pub trace_id: Option<String>,
    #[serde(default)]
    pub answer: Option<String>,
    #[serde(default)]
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub error: Option<String>,
}

impl ChatResponse {
    pub fn error(
        conversation_id: impl Into<String>,
        trace_id: Option<String>,
        message: impl Into<String>,
    ) -> Self {
        Self {
            status: "error".into(),
            conversation_id: conversation_id.into(),
            trace_id,
            answer: None,
            messages: Vec::new(),
            error: Some(message.into()),
        }
    }

    pub fn success(
        conversation_id: impl Into<String>,
        trace_id: impl Into<String>,
        answer: impl Into<String>,
        messages: Vec<ChatMessage>,
    ) -> Self {
        Self {
            status: "success".into(),
            conversation_id: conversation_id.into(),
            trace_id: Some(trace_id.into()),
            answer: Some(answer.into()),
            messages,
            error: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ChatStreamEvent {
    Meta {
        conversation_id: String,
        trace_id: String,
    },
    Token {
        text: String,
    },
    Tool(Map<String, Value>),
    Step(Map<String, Value>),
    Error {
        detail: Value,
        #[serde(default)]
        error: Option<String>,
    },
    Done,
}

impl ChatStreamEvent {
    pub fn event_name(&self) -> &'static str {
        match self {
            Self::Meta { .. } => "meta",
            Self::Token { .. } => "token",
            Self::Tool(_) => "tool",
            Self::Step(_) => "step",
            Self::Error { .. } => "error",
            Self::Done => "done",
        }
    }

    pub fn data_json(&self) -> Value {
        match self {
            Self::Meta {
                conversation_id,
                trace_id,
            } => {
                serde_json::json!({"conversation_id": conversation_id, "trace_id": trace_id})
            }
            Self::Token { text } => serde_json::json!({"text": text}),
            Self::Tool(detail) | Self::Step(detail) => Value::Object(detail.clone()),
            Self::Error { detail, error } => serde_json::json!({"detail": detail, "error": error}),
            Self::Done => serde_json::json!({}),
        }
    }

    pub fn to_sse_frame(&self) -> String {
        format!(
            "event: {}\ndata: {}\n\n",
            self.event_name(),
            serde_json::to_string(&self.data_json()).unwrap_or_else(|_| "{}".into())
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunListItem {
    pub id: String,
    pub trace_id: String,
    pub agent: String,
    pub status: String,
    pub created_at: String,
    #[serde(default)]
    pub duration_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunListResponse {
    pub runs: Vec<RunListItem>,
    pub total: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceSpan {
    pub id: String,
    #[serde(default)]
    pub parent_id: Option<String>,
    pub name: String,
    pub start_time: String,
    #[serde(default)]
    pub end_time: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<f64>,
    #[serde(default)]
    pub attributes: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    pub id: String,
    pub ts_s: f64,
    pub name: String,
    #[serde(default)]
    pub attributes: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceResponse {
    pub id: String,
    pub trace_id: String,
    #[serde(default)]
    pub spans: Vec<TraceSpan>,
    #[serde(default)]
    pub events: Vec<TraceEvent>,
    #[serde(default)]
    pub metadata: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunTraceResponse {
    pub trace: TraceResponse,
}

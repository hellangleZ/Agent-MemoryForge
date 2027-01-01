//! `agent_memory_framework/trace.py` and `agent_memory_framework/replay.py` parity.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TraceSpanRecord {
    pub name: String,
    pub started_at_s: f64,
    pub ended_at_s: f64,
    pub ok: bool,
    pub attributes: Map<String, Value>,
}

impl TraceSpanRecord {
    pub fn duration_ms(&self) -> f64 {
        ((self.ended_at_s - self.started_at_s) * 1000.0).max(0.0)
    }
}

#[derive(Default, Clone)]
pub struct TraceCollector {
    inner: Arc<Mutex<Vec<TraceSpanRecord>>>,
}

impl TraceCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(
        &self,
        name: &str,
        started_at_s: f64,
        ended_at_s: f64,
        ok: bool,
        attributes: Map<String, Value>,
    ) {
        if let Ok(mut g) = self.inner.lock() {
            g.push(TraceSpanRecord {
                name: name.to_string(),
                started_at_s,
                ended_at_s,
                ok,
                attributes,
            });
        }
    }

    pub fn spans(&self) -> Vec<TraceSpanRecord> {
        self.inner.lock().map(|g| g.clone()).unwrap_or_default()
    }

    pub fn as_dict(&self) -> Value {
        let spans: Vec<Value> = self
            .spans()
            .into_iter()
            .map(|s| {
                json!({
                    "name": s.name,
                    "started_at_s": s.started_at_s,
                    "ended_at_s": float_to_json_safe(s.duration_ms()),
                    "ok": s.ok,
                    "attributes": s.attributes,
                })
            })
            .collect();
        json!({"spans": spans})
    }
}

fn float_to_json_safe(v: f64) -> Value {
    serde_json::Number::from_f64(v)
        .map(Value::Number)
        .unwrap_or(json!(0.0))
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RepoContext {
    pub root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default)]
    pub dirty: bool,
}

impl Default for RepoContext {
    fn default() -> Self {
        Self {
            root: std::env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|_| ".".into()),
            head_sha: None,
            dirty: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PatchArtifact {
    pub diff: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applies_cleanly: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReplayBundle {
    pub name: String,
    pub created_at_s: i64,
    pub request: Map<String, Value>,
    pub result: Map<String, Value>,
    pub repo: RepoContext,
}

impl ReplayBundle {
    pub fn content_hash(&self) -> String {
        let body = json!({
            "name": self.name,
            "created_at_s": self.created_at_s,
            "request": self.request,
            "result": self.result,
            "repo": self.repo,
        });
        crate::util::sha256_hex(crate::util::compact_json_sorted(&body).as_bytes())
    }
}

pub struct RunRecorder {
    name: String,
    request: Map<String, Value>,
    repo: RepoContext,
    result: Map<String, Value>,
}

impl RunRecorder {
    pub fn new(name: &str, request: Map<String, Value>, repo: Option<RepoContext>) -> Self {
        Self {
            name: name.to_string(),
            request,
            repo: repo.unwrap_or_default(),
            result: Map::new(),
        }
    }

    pub fn record_result(&mut self, fields: Map<String, Value>) {
        for (k, v) in fields {
            self.result.insert(k, v);
        }
    }

    pub fn to_bundle(&self) -> ReplayBundle {
        ReplayBundle {
            name: self.name.clone(),
            created_at_s: chrono::Utc::now().timestamp(),
            request: self.request.clone(),
            result: self.result.clone(),
            repo: self.repo.clone(),
        }
    }

    pub fn write_json(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<ReplayBundle> {
        let path = path.as_ref();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let bundle = self.to_bundle();
        let mut payload = serde_json::to_value(&bundle).unwrap_or_else(|_| json!({}));
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("content_hash".into(), Value::String(bundle.content_hash()));
        }
        std::fs::write(path, serde_json::to_string_pretty(&payload)? + "\n")?;
        Ok(bundle)
    }
}

pub struct ReplayRunner<F> {
    executor: F,
}

impl<F> ReplayRunner<F>
where
    F: Fn(&Map<String, Value>) -> anyhow::Result<Map<String, Value>>,
{
    pub fn new(executor: F) -> Self {
        Self { executor }
    }

    pub fn run(&self, bundle: &ReplayBundle) -> anyhow::Result<Map<String, Value>> {
        (self.executor)(&bundle.request)
    }
}

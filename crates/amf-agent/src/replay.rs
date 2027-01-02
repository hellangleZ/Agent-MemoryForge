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
                    "ended_at_s": s.ended_at_s,
                    "duration_ms": s.duration_ms(),
                    "ok": s.ok,
                    "attributes": s.attributes,
                })
            })
            .collect();
        json!({"spans": spans})
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RepoContext {
    pub root: String,
    #[serde(default)]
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
        // `created_at_s` must be an integer literal like Python `int` (`1700000000`, not `1700000000.0`).
        let body = json!({
            "name": self.name,
            "created_at_s": self.created_at_s,
            "request": self.request,
            "result": self.result,
            "repo": {
                "root": self.repo.root,
                "head_sha": self.repo.head_sha,
                "dirty": self.repo.dirty,
            },
        });
        let serialized = crate::util::python_json_dumps_sorted(&body);
        crate::util::sha256_hex(serialized.as_bytes())
    }
}

/// Python `json.dumps(payload, indent=2, sort_keys=True)` formatting.
pub fn python_json_dumps_indent2_sorted(value: &Value) -> String {
    fn fmt(v: &Value, depth: usize) -> String {
        let pad = |n: usize| "  ".repeat(n);
        match v {
            Value::Array(arr) if !arr.is_empty() => {
                let items: Vec<String> = arr
                    .iter()
                    .map(|x| format!("{}{}", pad(depth + 1), fmt(x, depth + 1)))
                    .collect();
                format!("[\n{}\n{}]", items.join(",\n"), pad(depth))
            }
            Value::Object(map) if !map.is_empty() => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort();
                let items: Vec<String> = keys
                    .into_iter()
                    .map(|k| {
                        format!(
                            "{}{}: {}",
                            pad(depth + 1),
                            crate::util::py_json_string_ensure_ascii(k),
                            fmt(&map[k.as_str()], depth + 1)
                        )
                    })
                    .collect();
                format!("{{\n{}\n{}}}", items.join(",\n"), pad(depth))
            }
            other => crate::util::python_json_dumps_sorted(other),
        }
    }
    fmt(value, 0)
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
        std::fs::write(path, python_json_dumps_indent2_sorted(&payload) + "\n")?;
        Ok(bundle)
    }
}

impl RunRecorder {
    /// Pin `created_at_s` for deterministic tests/replay fixtures.
    pub fn to_bundle_at(&self, created_at_s: i64) -> ReplayBundle {
        ReplayBundle {
            name: self.name.clone(),
            created_at_s,
            request: self.request.clone(),
            result: self.result.clone(),
            repo: self.repo.clone(),
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_recorder(root: &str) -> RunRecorder {
        let mut req = Map::new();
        req.insert("tenant_id".into(), json!("t_001"));
        req.insert("workspace_id".into(), json!("ws_a"));
        req.insert("agent".into(), json!("code-assistant"));
        req.insert("user_id".into(), json!("u_001"));
        req.insert(
            "messages".into(),
            json!([{"role": "user", "content": "make the context concise"}]),
        );
        RunRecorder::new(
            "reduce-context-noise-with-replay",
            req,
            Some(RepoContext {
                root: root.into(),
                head_sha: Some("test".into()),
                dirty: true,
            }),
        )
    }

    #[test]
    fn trace_collector_as_dict_has_exact_python_keys_and_timestamps() {
        let collector = TraceCollector::new();
        let mut attrs = Map::new();
        attrs.insert("agent_id".into(), json!("a1"));
        collector.record("agent.turn", 1000.25, 1000.5, true, attrs);
        collector.record("agent.turn.failed", 1001.0, 1000.5, false, Map::new());
        let d = collector.as_dict();
        let spans = d["spans"].as_array().unwrap();
        assert_eq!(spans.len(), 2);
        let keys: std::collections::BTreeSet<&str> = spans[0]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected: std::collections::BTreeSet<&str> = [
            "name",
            "started_at_s",
            "ended_at_s",
            "duration_ms",
            "ok",
            "attributes",
        ]
        .into_iter()
        .collect();
        assert_eq!(keys, expected);
        assert_eq!(spans[0]["started_at_s"], 1000.25);
        assert_eq!(spans[0]["ended_at_s"], 1000.5);
        assert!((spans[0]["duration_ms"].as_f64().unwrap() - 250.0).abs() < 1e-6);
        assert_eq!(spans[1]["duration_ms"], 0.0);
        assert_eq!(spans[1]["ok"], false);
    }

    #[test]
    fn content_hash_matches_python_golden_vector() {
        let bundle = ReplayBundle {
            name: "cross-lang".into(),
            created_at_s: 1700000000,
            request: serde_json::from_value(json!({"query": "你好, world", "n": 1})).unwrap(),
            result: serde_json::from_value(json!({"ok": true, "items": [1, 2]})).unwrap(),
            repo: RepoContext {
                root: "/tmp/repo".into(),
                head_sha: None,
                dirty: false,
            },
        };
        assert_eq!(
            bundle.content_hash(),
            "827a028a9d88c1692cee96bceaadd09893f419863602f906342e84280fcc375c"
        );
        let dumped = crate::util::python_json_dumps_sorted(&json!({"s": "😀"}));
        assert_eq!(dumped, "{\"s\": \"\\ud83d\\ude00\"}");
        assert_eq!(
            crate::util::python_json_dumps_sorted(&json!("\u{7f}")),
            "\"\\u007f\""
        );
        assert_eq!(
            crate::util::python_json_dumps_sorted(
                &serde_json::from_str::<Value>("[1.0, 1, -0.0]").unwrap()
            ),
            "[1.0, 1, -0.0]"
        );
    }

    #[test]
    fn run_recorder_writes_replay_bundle_with_matching_hash() {
        let dir =
            std::env::temp_dir().join(format!("amf_replay_test_{}", uuid::Uuid::new_v4().simple()));
        let mut recorder = sample_recorder(dir.to_str().unwrap());
        recorder.record_result(
            serde_json::from_value(json!({
                "trace": {"trace_id": "trace_1", "context_hash": "ctx_1"},
                "pytest": {"command": "pytest -q"},
                "patch": {"diff": "diff --git a/a b/a\n+hi\n"}
            }))
            .unwrap(),
        );
        let out_path = dir.join("bundle.json");
        let written = recorder.write_json(&out_path).unwrap();
        let expected_hash = recorder.to_bundle_at(written.created_at_s).content_hash();
        let text = std::fs::read_to_string(&out_path).unwrap();
        assert!(text.ends_with('\n'));
        let payload: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(payload["name"], "reduce-context-noise-with-replay");
        assert_eq!(payload["repo"]["head_sha"], "test");
        assert_eq!(payload["content_hash"], expected_hash);
        assert_eq!(payload["result"]["trace"]["trace_id"], "trace_1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn content_hash_is_deterministic_and_detects_changes() {
        let mut base = sample_recorder("/tmp");
        base.record_result(
            serde_json::from_value(json!({"patch": {"diff": "diff --git a/x b/x\n+ok\n"}}))
                .unwrap(),
        );
        let bundle = base.to_bundle_at(1700000000);
        let twin = ReplayBundle {
            name: bundle.name.clone(),
            created_at_s: bundle.created_at_s,
            request: bundle.request.clone(),
            result: bundle.result.clone(),
            repo: bundle.repo.clone(),
        };
        assert_eq!(twin.content_hash(), bundle.content_hash());

        let mut regressed_result = Map::new();
        regressed_result.insert(
            "patch".into(),
            json!({"diff": "diff --git a/x b/x\n+REGRESSION\n"}),
        );
        let regressed = ReplayBundle {
            result: regressed_result,
            ..bundle.clone()
        };
        assert_ne!(regressed.content_hash(), bundle.content_hash());
    }

    #[test]
    fn content_hash_matches_python_unicode_emoji_golden_vector() {
        let bundle = ReplayBundle {
            name: "你好-😀".into(),
            created_at_s: 1700000123,
            request: serde_json::from_value(
                json!({"b": [true, null, 1.5, "é"], "a": {"z": 1, "a": 2}}),
            )
            .unwrap(),
            result: serde_json::from_value(json!({"quote": "say \"hi\"\n", "emoji": "🚀✨"}))
                .unwrap(),
            repo: RepoContext {
                root: "/tmp/répo".into(),
                head_sha: Some("abc123".into()),
                dirty: true,
            },
        };
        assert_eq!(
            bundle.content_hash(),
            "38050e494b08d87178aece90a7c38375c7d8d8aaaf9932bdae45b3672ee08588"
        );
    }

    #[test]
    fn write_json_embeds_matching_hash_and_preserves_artifacts() {
        let dir = std::env::temp_dir().join(format!(
            "amf_replay_golden_{}",
            uuid::Uuid::new_v4().simple()
        ));
        let mut recorder = sample_recorder(dir.to_str().unwrap());
        recorder.record_result(
            serde_json::from_value(json!({
                "patch": {"diff": "diff --git a/x b/x\n+ok\n"},
                "trace": {"trace_id": "trace_1", "context_hash": "ctx_1"}
            }))
            .unwrap(),
        );
        let path = dir.join("replay_bundle.json");
        let written = recorder.write_json(&path).unwrap();
        let expected_hash = recorder.to_bundle_at(written.created_at_s).content_hash();
        let payload: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(payload["content_hash"], expected_hash);
        assert_eq!(payload["result"]["trace"]["trace_id"], "trace_1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_runner_feeds_request_to_executor() {
        let recorder = sample_recorder("/tmp");
        let bundle = recorder.to_bundle_at(1700000000);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Map::new()));
        let seen_c = seen.clone();
        let runner = ReplayRunner::new(move |req: &Map<String, Value>| {
            *seen_c.lock().unwrap() = req.clone();
            Ok(serde_json::from_value(json!({"patch": {"diff": "fresh"}})).unwrap())
        });
        let out = runner.run(&bundle).unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen["user_id"], "u_001");
        assert_eq!(seen["messages"][0]["content"], "make the context concise");
        assert_eq!(out["patch"]["diff"], "fresh");

        let simple = ReplayRunner::new(|req: &Map<String, Value>| {
            Ok(serde_json::from_value(json!({"ok": true, "echo": req.get("agent")})).unwrap())
        });
        let r = simple
            .run(&ReplayBundle {
                name: "n".into(),
                created_at_s: 1,
                request: serde_json::from_value(json!({"agent": "code-assistant"})).unwrap(),
                result: Map::new(),
                repo: RepoContext::default(),
            })
            .unwrap();
        assert_eq!(r["ok"], true);
        assert_eq!(r["echo"], "code-assistant");
    }
}

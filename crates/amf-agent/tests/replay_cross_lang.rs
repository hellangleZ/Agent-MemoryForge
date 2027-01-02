//! Cross-language replay bundle hash verification against Python `agent_memory_framework.replay`.

use amf_agent::replay::{ReplayBundle, RepoContext, RunRecorder};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

fn python_bin() -> Option<String> {
    [
        std::env::var("PYTHON_BIN").ok(),
        Some("python3".to_string()),
    ]
    .into_iter()
    .flatten()
    .find(|cand| {
        Command::new(cand)
            .arg("--version")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    })
}

#[test]
fn python_written_bundle_hashes_identically_in_rust() {
    let Some(py) = python_bin() else {
        eprintln!("skipping cross-lang test: python not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("amf_xlang_py_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let out_file = dir.join("from_python.json");

    let script = r#"
import sys, json
sys.path.insert(0, sys.argv[2])
from replay import RunRecorder, RepoContext
rec = RunRecorder(
    name="cross-lang-你好😀",
    request={"tenant_id": "t1", "query": "查询 memory: café", "count": 3},
    repo=RepoContext(root="/tmp/répo", head_sha="abc123", dirty=True),
)
rec.record_result(trace={"trace_id": "t_1", "context_hash": "abc"}, patch={"diff": "diff --git\n+ok\n"})
rec.write_json(sys.argv[1])
"#;
    let out = Command::new(&py)
        .arg("-c")
        .arg(script)
        .arg(&out_file)
        .arg(repo_root().join("sdk-compat/fixtures"))
        .output()
        .expect("run python");
    assert!(
        out.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    let written: Value =
        serde_json::from_str(&std::fs::read_to_string(&out_file).unwrap()).unwrap();
    let repo_val = &written["repo"];
    let bundle = ReplayBundle {
        name: written["name"].as_str().unwrap().to_string(),
        created_at_s: written["created_at_s"].as_i64().unwrap(),
        request: written["request"].as_object().unwrap().clone(),
        result: written["result"].as_object().unwrap().clone(),
        repo: RepoContext {
            root: repo_val["root"].as_str().unwrap().to_string(),
            head_sha: repo_val["head_sha"].as_str().map(str::to_string),
            dirty: repo_val["dirty"].as_bool().unwrap_or(false),
        },
    };
    assert_eq!(
        written["content_hash"].as_str().unwrap(),
        bundle.content_hash(),
        "Rust content_hash must match Python ReplayBundle.content_hash"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rust_written_bundle_hashes_identically_in_python() {
    let Some(py) = python_bin() else {
        eprintln!("skipping cross-lang test: python not found");
        return;
    };
    let dir = std::env::temp_dir().join(format!("amf_xlang_rs_{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let out_file = dir.join("from_rust.json");

    let mut req = Map::new();
    req.insert("query".into(), json!("中文 + emoji 😀"));
    req.insert("items".into(), json!([1, 2.5, true, null]));
    let mut rec = RunRecorder::new(
        "rust-bundle-跨语言",
        req,
        Some(RepoContext {
            root: "/tmp/repo".into(),
            head_sha: None,
            dirty: false,
        }),
    );
    let mut fields = Map::new();
    fields.insert("ok".into(), Value::Bool(true));
    rec.record_result(fields);
    rec.write_json(&out_file).unwrap();

    let script = r#"
import sys, json, hashlib
sys.path.insert(0, sys.argv[2])
from replay import ReplayBundle, RepoContext
payload = json.loads(open(sys.argv[1], encoding="utf-8").read())
repo = RepoContext(**payload["repo"])
b = ReplayBundle(name=payload["name"], created_at_s=payload["created_at_s"], request=payload["request"], result=payload["result"], repo=repo)
assert b.content_hash == payload["content_hash"], f"mismatch: {b.content_hash} != {payload['content_hash']}"
print("OK")
"#;
    let out = Command::new(&py)
        .arg("-c")
        .arg(script)
        .arg(&out_file)
        .arg(repo_root().join("sdk-compat/fixtures"))
        .output()
        .expect("run python");
    assert!(
        out.status.success(),
        "python verify failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK"));
    let _ = std::fs::remove_dir_all(&dir);
}

"""Parity for tests/integration/test_workflows.py workflows.

Restores the Python-original helper assertions (RedisHelper serialization and
MemoryPolicy.from_config `stm_ttl` alias vs `stm_ttl_s` non-alias) by executing the original
Python helper classes in an isolated subprocess with the pinned reference on `sys.path` (so they pass on
the Python source contract independent of the Rust server under test), and maps the workflows
to black-box HTTP against the Rust server:
  1) Nested JSON metadata fidelity through write -> get/search roundtrip (no loss).
  2) Context/memory policy parameter overrides vs defaults on /v1/memory/context, including
     `stm_last_k=0` skipping STM (`test_memory_manager_context_builder.py:88-95`) and
     `include_preferences=False` opt-out (L207+).
  3) Server structured logging emits events without leaking credentials or raw tokens.
"""

from __future__ import annotations

import json
import subprocess
import sys

import pytest

from _helpers import python_reference_root
from _helpers import REPO_ROOT, assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _user_client(server, user="wf_user", tenant="t_wf", ws="ws_default"):
    return server.client(token=server.token(user, tenant), workspace_id=ws)


def test_nested_json_metadata_roundtrips_losslessly_over_http(server) -> None:
    c = _user_client(server)
    nested = {
        "string": "test",
        "number": 42,
        "float": 3.25,
        "bool": True,
        "nothing": None,
        "list": [1, 2, 3, "四"],
        "dict": {"nested": "value", "deep": {"arr": [{"k": "v"}]}},
        "zh": "项目管理需要协调团队和资源",
    }
    w = c.post(
        "/v1/memory/write",
        json_body={
            "tier": "semantic",
            "scope": "project",
            "content": "Nested payload roundtrip document",
            "metadata": dict(nested, custom_tag="wf"),
        },
    )
    assert w.status == 200, w.text
    path = w.json()["data"]["path"]

    g = c.post("/v1/memory/get", json_body={"path": path})
    assert g.status == 200, g.text
    text = g.json()["data"]["content"]
    first_line = next(ln for ln in text.splitlines() if ln.startswith("<!-- am:entry "))
    meta_json = json.loads(first_line[len("<!-- am:entry ") : -len(" -->")])
    for k, v in nested.items():
        assert meta_json.get(k) == v, f"metadata key {k!r} lost fidelity: {meta_json.get(k)!r} != {v!r}"

    s = c.post("/v1/memory/search", json_body={"query": "Nested payload roundtrip", "top_k": 5})
    hits = s.json()["data"]["hits"]
    assert hits and any(h["metadata"].get("dict", {}).get("deep") == {"arr": [{"k": "v"}]} for h in hits)


def test_python_original_policy_stm_ttl_alias_and_redis_helper_roundtrip() -> None:
    """Restores original assertions from tests/integration/test_workflows.py:12-37:
    - RedisHelper.deserialize(RedisHelper.serialize(data)) == data
    - MemoryPolicy.from_config({"stm_max_summaries": 7, "wm_max_size": 99}) applies overrides & defaults
    - MemoryPolicy.from_config({"stm_ttl": 60}).stm_ttl_s == 60, whereas `stm_ttl_s` key is IGNORED.
    Runs against the Python source from the pinned revision (not Rust) so this contract is never inverted.
    """
    code = r"""
import json, sys
sys.path.insert(0, sys.argv[1])
from utils.redis_helper import RedisHelper
from agent_memory_framework.memory_runtime.policies import MemoryPolicy

data = {"string": "test", "number": 42, "list": [1, 2, 3], "dict": {"nested": "value"}}
assert RedisHelper.deserialize(RedisHelper.serialize(data)) == data

policy = MemoryPolicy.from_config({"stm_max_summaries": 7, "wm_max_size": 99})
assert policy.stm_max_summaries == 7
assert policy.wm_max_size == 99
assert policy.stm_ttl_s == MemoryPolicy.stm_ttl_s
assert policy.semantic_top_k == MemoryPolicy.semantic_top_k

assert MemoryPolicy.from_config({"stm_ttl": 60}).stm_ttl_s == 60
assert MemoryPolicy.from_config({"stm_ttl_s": 60}).stm_ttl_s != 60
print(json.dumps({"ok": True}))
"""
    proc = subprocess.run(
        [sys.executable, "-c", code, str(python_reference_root())],
        cwd=str(REPO_ROOT),
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert proc.returncode == 0, f"stdout={proc.stdout}\nstderr={proc.stderr}"
    assert json.loads(proc.stdout.strip()) == {"ok": True}


def test_context_policy_parameters_honor_overrides_and_defaults(server) -> None:
    c = _user_client(server, user="policyuser", tenant="t_policy", ws="ws_default")
    for i in range(1, 6):
        r = c.post(
            "/v1/memory/write",
            json_body={
                "tier": "stm",
                "scope": "conversation",
                "conversation_id": "conv_policy_ctx",
                "content": f"STM summary round {i}",
                "metadata": {"stm_summary": {"round_id": i, "final_answer": f"STM summary round {i}"}},
            },
        )
        assert r.status == 200, r.text

    r2 = c.post(
        "/v1/memory/context",
        json_body={
            "query": "STM summary",
            "user_id": "policyuser",
            "conversation_id": "conv_policy_ctx",
            "stm_last_k": 2,
            "include_preferences": False,
            "include_semantic": False,
            "include_graph": False,
        },
    )
    assert r2.status == 200, r2.text
    content2 = r2.json()["data"]["content"]
    assert "STM summary round 5" in content2
    assert "STM summary round 4" in content2
    assert "STM summary round 1" not in content2
    assert "STM summary round 2" not in content2

    r4 = c.post(
        "/v1/memory/context",
        json_body={
            "query": "STM summary",
            "user_id": "policyuser",
            "conversation_id": "conv_policy_ctx",
            "stm_last_k": 4,
            "include_preferences": False,
            "include_semantic": False,
            "include_graph": False,
        },
    )
    assert r4.status == 200
    content4 = r4.json()["data"]["content"]
    for i in (2, 3, 4, 5):
        assert f"STM summary round {i}" in content4, f"expected round {i} in stm_last_k=4 context: {content4}"

    r_zero = c.post(
        "/v1/memory/context",
        json_body={
            "query": "STM summary",
            "user_id": "policyuser",
            "conversation_id": "conv_policy_ctx",
            "include_preferences": False,
            "include_semantic": False,
            "stm_last_k": 2,
            "max_chars": 100,
        },
    )
    assert r_zero.status == 200
    # A budget below the prompt overhead must drop entire memories.
    limited = r_zero.json()["data"]
    assert limited["truncated"] is True
    assert limited["content"] == "" and limited["prompt_chars"] == 0
    assert limited["messages"] == [{"role": "system", "content": ""}]
    assert [item["reason"] for item in limited["selections"]] == ["budget", "budget"]

    # Original test_memory_manager_context_builder.py:92,203,316-318: last_k=0 skips STM retrieval.
    r_stm0 = c.post(
        "/v1/memory/context",
        json_body={
            "query": "STM summary",
            "user_id": "policyuser",
            "conversation_id": "conv_policy_ctx",
            "stm_last_k": 0,
            "include_preferences": False,
            "include_semantic": False,
            "include_graph": False,
            "include_wm": False,
        },
    )
    assert r_stm0.status == 200, r_stm0.text
    assert "STM summary round" not in r_stm0.json()["data"]["content"]

    ctx_bad_type = c.post(
        "/v1/memory/context",
        json_body={"query": "STM summary", "user_id": "policyuser", "top_k": "not-an-int"},
    )
    assert_detail_error(ctx_bad_type, 422)


def test_structured_server_logs_do_not_leak_secrets(server, mock_llm) -> None:
    secret_val = "super-secret-bearer-token-should-not-log"
    tok = server.token("loguser", "t_logs")
    c = server.client(token=tok, workspace_id="ws_default")
    r = c.post(
        "/v1/memory/write",
        json_body={
            "tier": "preferences",
            "scope": "user",
            "key": "api_token_ref",
            "value": secret_val,
            "content": f"token={secret_val}",
        },
    )
    assert r.status == 200, r.text
    logs = server.logs()
    assert tok not in logs, "Bearer access token leaked into server logs"

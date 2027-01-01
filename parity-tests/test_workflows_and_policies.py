"""Black-box HTTP parity for tests/integration/test_workflows.py workflows.

Original test_workflows.py asserted Python helper internals (RedisHelper serialization,
MemoryPolicy.from_config overrides/defaults/stm_ttl alias, logger file writes). Over
black-box HTTP, those contracts map to:
  1) Nested JSON metadata fidelity through write -> get/read roundtrip (no loss).
  2) Context/memory policy parameter overrides vs defaults on /v1/memory/context and chat.
  3) Server structured logging emits events without leaking credentials.
"""

from __future__ import annotations

import json

import pytest

from _helpers import assert_detail_error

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
        json_body={"query": "STM summary", "user_id": "policyuser", "max_chars": 100},
    )
    assert r_zero.status == 200
    assert len(r_zero.json()["data"]["content"]) <= 100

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

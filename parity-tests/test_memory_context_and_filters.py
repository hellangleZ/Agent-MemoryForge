"""Black-box HTTP parity: context building, delete, search filters, retrieve, proxy rules.

Translated from (at 9496a68):
  tests/unit/test_file_first_memory.py (filters, tenant isolation, path validation)
  tests/unit/test_audit_remediation_regressions.py (private filtering before top_k, memory_url allowlist)
  tests/integration/test_workflows.py (policy/limit configuration behavior via HTTP context budgets)
  tests/unit/test_memory_service_app.py (memory_kinds, path_prefixes forwarding/filtering)
"""

from __future__ import annotations

import json

import pytest

from _helpers import assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _jwt(server, sub: str, tenant: str = "t_ctx", ws: str = "ws_ctx"):
    cfg_path = server.runtime_dir / "portal_config.json"
    cfg = json.loads(cfg_path.read_text(encoding="utf-8")) if cfg_path.exists() else {}
    cfg.setdefault("workspaces", {}).setdefault(tenant, {})[ws] = {"id": ws, "owner": sub}
    members = cfg.setdefault("workspace_members", {}).setdefault(tenant, {}).setdefault(ws, [])
    if not any(m.get("user_id") == sub for m in members):
        members.append({"user_id": sub, "role": "owner"})
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    cfg_path.write_text(json.dumps(cfg, ensure_ascii=False), encoding="utf-8")
    return server.client(token=server.token(sub, tenant, role="user"), workspace_id=ws)


def test_search_filters_memory_kinds_scopes_path_prefixes_and_invalid_prefix(server) -> None:
    c = _jwt(server, "filter_user")
    c.post(
        "/v1/memory/write",
        json_body={
            "tier": "semantic",
            "scope": "project",
            "content": "UniqueFilterPhraseA1 project decision",
            "metadata": {"tags": ["decision"]},
            "target": "daily",
        },
    )
    c.post(
        "/v1/memory/write",
        json_body={
            "tier": "graph",
            "scope": "project",
            "subject": "UniqueFilterPhraseA1",
            "relation": "uses",
            "obj": "sqlite",
            "content": "UniqueFilterPhraseA1 uses sqlite",
        },
    )

    all_hits = c.post(
        "/v1/memory/search",
        json_body={"query": "UniqueFilterPhraseA1", "top_k": 10},
    ).json()["data"]["hits"]
    assert len(all_hits) >= 2, all_hits

    sem_only = c.post(
        "/v1/memory/search",
        json_body={
            "query": "UniqueFilterPhraseA1",
            "top_k": 10,
            "tiers": ["semantic"],
            "memory_kinds": ["semantic_fact"],
            "path_prefixes": ["memory/"],
        },
    ).json()["data"]["hits"]
    assert sem_only, "semantic filter with memory/ prefix should match daily semantic file"
    assert all(
        h["tier"] == "semantic" and h["memory_kind"] == "semantic_fact" and h["path"].startswith("memory/")
        for h in sem_only
    )

    # Original file_first.py:226-236 `_clean_path_prefixes`: ".." path segments raise HTTPException(422).
    bad_prefix = c.post(
        "/v1/memory/search",
        json_body={"query": "UniqueFilterPhraseA1", "top_k": 5, "path_prefixes": ["../"]},
    )
    assert_detail_error(bad_prefix, 422)

    # Original file_first.py:1419-1426: top_k outside 1..100 returns 422 (never silently coerced).
    for bad_top_k in (0, -1, 101):
        r_bad_top = c.post(
            "/v1/memory/search",
            json_body={"query": "UniqueFilterPhraseA1", "top_k": bad_top_k},
        )
        assert_detail_error(r_bad_top, 422)


def test_context_endpoint_builds_scoped_context_and_respects_budget(server) -> None:
    c = _jwt(server, "ctxuser")
    assert c.post(
        "/v1/memory/write",
        json_body={"tier": "preferences", "scope": "user", "key": "language", "value": "zh-CN", "content": "language zh-CN"},
    ).status == 200
    assert c.post(
        "/v1/memory/write",
        json_body={"tier": "semantic", "scope": "project", "content": "ctx_unique_token semantic fact about delivery SLA"},
    ).status == 200

    body = {
        "query": "ctx_unique_token delivery SLA",
        "user_id": "ctxuser",
        "conversation_id": "conv_ctx_test",
        "system_prompt": "You are the AMF assistant.",
        "top_k": 5,
        "max_chars": 4000,
        "include_preferences": True,
        "include_semantic": True,
        "include_graph": False,
        "include_stm": False,
    }
    r = c.post("/v1/memory/context", json_body=body)
    assert r.status == 200, r.text
    d = r.json()["data"]
    assert isinstance(d.get("content"), str)
    assert len(d["content"]) <= 4000
    assert "You are the AMF assistant." in d["content"] or any(
        "You are the AMF assistant." in str(m.get("content")) for m in d.get("messages", [])
    )
    assert "zh-CN" in d["content"]
    assert d.get("backend_calls", 0) >= 1

    spoof = c.post("/v1/memory/context", json_body={**body, "user_id": "someone_else"})
    assert_detail_error(spoof, 403)

    r_alias = c.post("/v1/memory/build_context", json_body=body)
    assert r_alias.status == 200, r_alias.text


def test_delete_by_path_and_entry_id_removes_index_hits(server) -> None:
    c = _jwt(server, "deluser")
    # Write w1 into graph/ path and w2 into memory/ path so their files are distinct for whole-file path delete.
    w1 = c.post(
        "/v1/memory/write",
        json_body={
            "tier": "graph",
            "scope": "project",
            "subject": "deletemarker_one_xyz",
            "relation": "alpha",
            "obj": "node1",
            "content": "deletemarker_one_xyz alpha",
        },
    ).json()["data"]
    w2 = c.post(
        "/v1/memory/write",
        json_body={"tier": "semantic", "scope": "project", "content": "deletemarker_two_xyz beta"},
    ).json()["data"]

    d1 = c.post("/v1/memory/delete", json_body={"path": w1["path"]})
    assert d1.status == 200, d1.text
    assert c.post("/v1/memory/get", json_body={"path": w1["path"]}).status == 404
    s1 = c.post("/v1/memory/search", json_body={"query": "deletemarker_one_xyz", "top_k": 10}).json()["data"]["hits"]
    assert not [h for h in s1 if h.get("entry_id") == w1["entry_id"] or h.get("path") == w1["path"]]

    d2 = c.post("/v1/memory/delete", json_body={"path": "", "entry_id": w2["entry_id"]})
    assert d2.status == 200, d2.text
    assert c.post("/v1/memory/get", json_body={"path": w2["path"]}).status == 404

    assert_detail_error(c.post("/v1/memory/delete", json_body={}), {400, 422})

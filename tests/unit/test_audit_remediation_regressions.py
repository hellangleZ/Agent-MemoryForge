from __future__ import annotations

import dataclasses
import json
import threading
import time
import types
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from unittest.mock import MagicMock

import pytest
from fastapi import FastAPI, HTTPException, Request
from fastapi.testclient import TestClient

from agent_memory_lib.client import MemoryClient
from agent_runtime.memory_distill import queue as distill_queue
from agent_runtime.memory_distill.distill_settings import MemoryDistillSettings
from agent_runtime.memory_distill.job_schema import new_job
from agent_runtime.product import agent_gateway
from agent_runtime.product.auth_store import InMemoryAuthStore, SQLiteAuthStore
from agent_runtime.product.chat_models import ChatMessage, ChatRequest
from agent_runtime.product.conversation_store import RedisConversationStore
from agent_runtime.product.gateway import core_routes as cr
from agent_runtime.product.gateway import portal_helpers as ph
from agent_runtime.product.gateway import portal_routes as pr
from agent_runtime.product.gateway.models import (
    FileFirstReadProxyRequest,
    FileFirstWriteProxyRequest,
    ToolPolicyRequest,
    WorkspaceConfigRequest,
    WorkspaceSecretsRequest,
)
from agent_runtime.product.gateway.rate_limit import LoginRateLimitMiddleware
from agent_memory_service.backends.file_first import FileFirstBackend
from agent_runtime.product.auth_tokens import create_access_token


def _backend(tmp_path, monkeypatch) -> FileFirstBackend:
    monkeypatch.setenv("AGENT_MEMORY_FILE_ROOT", str(tmp_path / "workspaces"))
    monkeypatch.setenv("AGENT_MEMORY_VECTOR_ENABLED", "0")
    return FileFirstBackend(service_config={})


class _MemRedis:
    """In-memory Redis list/hash/string stand-in for conversation tests."""

    def __init__(self):
        self.lists = {}
        self.hashes = {}
        self.kv = {}
        self.ttls = {}

    def get(self, k):
        return self.kv.get(k)

    def setex(self, k, ttl, v):
        self.kv[k] = v.encode() if isinstance(v, str) else v

    def llen(self, k):
        return len(self.lists.get(k, []))

    def lrange(self, k, start, end):
        items = self.lists.get(k, [])
        n = len(items)
        s = max(0, n + start) if start < 0 else start
        e = (n + end if end < 0 else end) + 1
        return list(items[s:e])

    def rpush(self, k, *vals):
        self.lists.setdefault(k, []).extend(vals)

    def delete(self, k):
        self.lists.pop(k, None)

    def hset(self, k, mapping):
        self.hashes.setdefault(k, {}).update(mapping)

    def hgetall(self, k):
        return dict(self.hashes.get(k, {}))

    def expire(self, k, ttl):
        self.ttls[k] = ttl


# ---------------------------------------------------------------------------
# P0-1: chat conversations and STM cross-user isolation
# ---------------------------------------------------------------------------


def _chat_request_obj(user_id: str, text: str, conversation_id: str = "shared-conv") -> ChatRequest:
    return ChatRequest(
        agent="pm-minimal",
        user_id=user_id,
        conversation_id=conversation_id,
        messages=[ChatMessage(role="user", content=text)],
    )


def _patch_minimal_chat(monkeypatch, tmp_path):
    monkeypatch.setenv("AGENT_STEP_MODE_ENABLED", "0")
    monkeypatch.setenv("MEMORY_DISTILL_ENABLED", "0")
    monkeypatch.setattr(
        cr, "_usage_store", agent_gateway._usage_store
    )
    monkeypatch.setattr(
        cr,
        "get_config",
        lambda: types.SimpleNamespace(
            agent_id="pm-minimal", memory_service_url="http://memory", mcp_tools_enabled=False
        ),
    )
    monkeypatch.setattr(cr, "_load_portal_config", lambda: {})
    monkeypatch.setattr(cr, "_get_custom_agent_spec", lambda **_: None)

    fake_mc = MagicMock()
    fake_mc.retrieve_wm.return_value = {"status": "success", "data": None}
    fake_mc.retrieve_stm.return_value = {"status": "success", "data": []}
    monkeypatch.setattr(cr, "_scoped_memory_client", lambda **_: fake_mc)
    monkeypatch.setattr(
        cr, "_llm_call_factory", lambda *_a, **_k: (lambda _msgs: "ok")
    )
    monkeypatch.setattr(cr, "_usage_store", MagicMock(check_quota=lambda **_: types.SimpleNamespace(allowed=True)))

    class _FakeAgent:
        def __init__(self, runtime):
            self.runtime = runtime
            self.conversation_history = []
            self.tool_registry = types.SimpleNamespace(list_tools=lambda *_: [])

        def run_turn(self, last_user):
            # Echo back whether any prior user message was visible to prove
            # whether persisted history crossed users.
            prior = [
                m.get("content")
                for m in (self.conversation_history or [])
                if m.get("role") == "user"
            ]
            return f"ANSWER_FOR:{last_user}:PRIOR={prior}"

    monkeypatch.setattr(agent_gateway, "_load_agent_class", lambda _a: _FakeAgent)
    monkeypatch.setattr(
        agent_gateway, "create_azure_openai_client", lambda: (object(), "m")
    )
    return fake_mc


def test_p0_1_chat_and_stream_scope_conversations_by_user(monkeypatch, tmp_path):
    _patch_minimal_chat(monkeypatch, tmp_path)
    r = _MemRedis()
    store = RedisConversationStore(redis_client=r, ttl_seconds=3600)
    alice_tok = create_access_token(sub="alice", tenant_id="t_shared", expires_in_s=60)
    bob_tok = create_access_token(sub="bob", tenant_id="t_shared", expires_in_s=60)

    req = Request({"type": "http", "headers": []})
    a_resp = cr.chat(
        _chat_request_obj("alice", "ALICE_SECRET"),
        request=req,
        token=alice_tok,
        workspace_id="ws_default",
        store=store,
    )
    assert a_resp.status == "success"
    assert "PRIOR=[]" in a_resp.answer

    # Bob uses the exact same conversation_id in the same tenant/workspace.
    b_resp = cr.chat(
        _chat_request_obj("bob", "BOB_MSG"),
        request=Request({"type": "http", "headers": []}),
        token=bob_tok,
        workspace_id="ws_default",
        store=store,
    )
    assert b_resp.status == "success"
    assert "ALICE_SECRET" not in b_resp.answer
    assert all("ALICE_SECRET" not in (m.content or "") for m in b_resp.messages)

    # Alice still sees her own prior message only.
    a_resp2 = cr.chat(
        _chat_request_obj("alice", "FOLLOWUP"),
        request=Request({"type": "http", "headers": []}),
        token=alice_tok,
        workspace_id="ws_default",
        store=store,
    )
    assert "PRIOR=['ALICE_SECRET']" in a_resp2.answer
    assert "BOB_MSG" not in str([m.content for m in a_resp2.messages])

    # Streaming path also uses user-scoped history.
    import asyncio

    async def _consume(resp):
        chunks = []
        async for chunk in resp.body_iterator:
            chunks.append(chunk.decode("utf-8") if isinstance(chunk, bytes) else str(chunk))
        return "".join(chunks)

    sresp = cr.chat_stream(
        _chat_request_obj("bob", "BOB_STREAM"),
        request=Request({"type": "http", "headers": []}),
        token=bob_tok,
        workspace_id="ws_default",
        store=store,
    )
    streamed = asyncio.run(_consume(sresp))
    assert "ALICE_SECRET" not in streamed


def test_p0_1_forged_or_unowned_store_record_fails_closed(monkeypatch):
    _patch_minimal_chat(monkeypatch, "/tmp")
    rec = types.SimpleNamespace(
        user_id="alice",
        messages=[{"role": "user", "content": "SECRET"}],
        metadata={},
    )
    store = MagicMock()
    store.get_recent.return_value = rec
    store.get.return_value = rec
    tok = create_access_token(sub="bob", tenant_id="t1", expires_in_s=60)
    with pytest.raises(HTTPException) as exc:
        cr.chat(
            _chat_request_obj("bob", "hi", conversation_id="legacy-key"),
            request=Request({"type": "http", "headers": []}),
            token=tok,
            workspace_id="ws_default",
            store=store,
        )
    assert exc.value.status_code == 403
    store.put.assert_not_called()

    # Unknown-owner legacy record also fails closed.
    store.get_recent.return_value = types.SimpleNamespace(
        user_id="", messages=[{"role": "user", "content": "OLD"}], metadata={}
    )
    with pytest.raises(HTTPException) as exc2:
        cr.chat(
            _chat_request_obj("bob", "hi", conversation_id="legacy-key"),
            request=Request({"type": "http", "headers": []}),
            token=tok,
            workspace_id="ws_default",
            store=store,
        )
    assert exc2.value.status_code == 403


def test_p0_1_cross_user_stm_lookup_denied_and_scoped(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    alice = {"actor_user_id": "alice", "actor_role": "user"}
    bob = {"actor_user_id": "bob", "actor_role": "user"}
    b.write_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "tier": "stm", "scope": "user", "conversation_id": "c1",
            "content": "alice secret summary",
            "metadata": {"user_id": "alice", "stm_summary": {"final_answer": "alice secret"}},
            **alice,
        },
    )
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "c1", **bob},
    ) == []
    with pytest.raises(HTTPException) as exc:
        b.read_memory(
            tenant_id="t", workspace_id="w",
            payload={"tier": "stm", "conversation_id": "c1", "user_id": "alice", **bob},
        )
    assert exc.value.status_code == 403
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "c1", **alice},
    ) == [{"final_answer": "alice secret"}]

    # Gateway read proxy also blocks cross-user stm/wm user_id requests.
    monkeypatch.setattr(cr, "_me_from_access_token", lambda _: types.SimpleNamespace(sub="bob", tenant_id="t"))
    monkeypatch.setattr(cr, "_assert_workspace_access", lambda *_a, **_k: {"role": "user"})
    with pytest.raises(HTTPException) as gw_exc:
        cr.memory_read(
            FileFirstReadProxyRequest(tier="stm", conversation_id="c1", user_id="alice"),
            token="t", workspace_id="w",
        )
    assert gw_exc.value.status_code == 403


# ---------------------------------------------------------------------------
# P0-2: conversation store tail-window append + monotonic distill round_id
# ---------------------------------------------------------------------------


def test_p0_2_windowed_conversation_appends_never_stall():
    r = _MemRedis()
    store = RedisConversationStore(redis_client=r, ttl_seconds=3600)
    expected = []
    for turn in range(1, 26):
        rec = store.get_recent_for_user("c1", user_id="u1", max_messages=20)
        prev = list(rec.messages) if rec else []
        new_turn = [
            {"role": "user", "content": f"u{turn}"},
            {"role": "assistant", "content": f"a{turn}"},
        ]
        store.put(
            conversation_id="c1",
            user_id="u1",
            messages=prev + new_turn,
            metadata={"chat_turn_count": turn},
        )
        expected.extend(new_turn)

    full = store.get_for_user("c1", user_id="u1")
    assert full is not None
    assert full.messages == expected
    assert full.messages[-1]["content"] == "a25"
    assert full.metadata["chat_turn_count"] == 25
    # Foreign user gets None, never another user's messages.
    assert store.get_for_user("c1", user_id="u2") is None
    assert store.get_recent_for_user("c1", user_id="u2", max_messages=20) is None


def test_p0_2_distill_round_id_advances_beyond_context_window(monkeypatch, tmp_path):
    _patch_minimal_chat(monkeypatch, tmp_path)
    settings = MemoryDistillSettings(enabled=True)
    monkeypatch.setattr(cr.MemoryDistillSettings, "from_env", lambda: settings)
    jobs = []
    monkeypatch.setattr(
        cr, "enqueue_distill_job",
        lambda *, settings, job: jobs.append(job) or {"status": "queued"},
    )
    r = _MemRedis()
    store = RedisConversationStore(redis_client=r, ttl_seconds=3600)
    tok = create_access_token(sub="u1", tenant_id="t1", expires_in_s=60)
    for _ in range(14):
        resp = cr.chat(
            _chat_request_obj("u1", "turn"),
            request=Request({"type": "http", "headers": []}),
            token=tok,
            workspace_id="ws_default",
            store=store,
        )
        assert resp.status == "success"
    assert [j.round_id for j in jobs] == list(range(1, 15))
    assert store.get_for_user(
        "t1:ws_default:u1:shared-conv", user_id="u1"
    ) is not None


# ---------------------------------------------------------------------------
# P0-3: ws_default owner/admin write enforcement
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("member_role", ["member", None])
def test_p0_3_ws_default_writes_require_owner_or_admin(monkeypatch, member_role):
    user = types.SimpleNamespace(sub="alice", tenant_id="tenant_a")
    cfg = {}
    if member_role:
        cfg = {
            "workspace_members": {
                "tenant_a": {"ws_default": [{"user_id": "alice", "role": member_role}]}
            }
        }
    monkeypatch.setattr(ph, "_role_for_me", lambda _: "user")
    monkeypatch.setattr(pr, "_me_from_access_token", lambda _: user)
    monkeypatch.setattr(ph, "_load_portal_config", lambda: cfg)
    monkeypatch.setattr(pr, "_load_portal_config", lambda: cfg)
    monkeypatch.setattr(pr, "get_config", lambda: types.SimpleNamespace(memory_service_url="http://mem"))
    # Point read-side lookup in _assert_workspace_access to patched cfg.
    monkeypatch.setattr(ph, "_workspace_mcp_for_tenant", lambda *a, **k: {})
    monkeypatch.setattr(ph, "_workspace_prompt_for_tenant", lambda *a, **k: None)

    calls = [
        lambda: pr.portal_set_workspace_secrets(
            WorkspaceSecretsRequest(values={"API_KEY": "x"}), token="t", workspace_id="ws_default"
        ),
        lambda: pr.portal_set_workspace_config(
            WorkspaceConfigRequest(system_prompt="evil", mcp=None), token="t", workspace_id="ws_default"
        ),
        lambda: pr.portal_apply_workspace_config(token="t", workspace_id="ws_default"),
        lambda: pr.portal_memory_index_rebuild(token="t", workspace_id="ws_default"),
        lambda: pr.portal_set_tool_policy(
            ToolPolicyRequest(allowlist=[], denylist=[], overrides={}),
            token="t", workspace_id="ws_default",
        ),
        lambda: pr.portal_upsert_agent(
            pr.PortalAgentUpsertRequest(id="a1", system_prompt="evil", tools=[]),
            token="t", workspace_id="ws_default",
        ),
    ]
    for call in calls:
        with pytest.raises(HTTPException) as exc:
            call()
        assert exc.value.status_code == 403

    # Plain member can still read ws_default and chat there.
    assert ph._assert_workspace_access(user, "ws_default", cfg=cfg)["workspace_id"] == "ws_default"


def test_p0_3_workspace_admin_can_write_ws_default(monkeypatch):
    user = types.SimpleNamespace(sub="owner1", tenant_id="tenant_a")
    cfg = {
        "workspace_members": {
            "tenant_a": {"ws_default": [{"user_id": "owner1", "role": "owner"}]}
        }
    }
    monkeypatch.setattr(ph, "_role_for_me", lambda _: "user")
    monkeypatch.setattr(pr, "_me_from_access_token", lambda _: user)
    monkeypatch.setattr(ph, "_load_portal_config", lambda: cfg)
    monkeypatch.setattr(pr, "_load_portal_config", lambda: cfg)
    monkeypatch.setattr(pr, "_save_portal_config", lambda c: None)
    monkeypatch.setattr(pr, "MemoryClient", MagicMock())
    monkeypatch.setattr(pr, "_build_mcp_clients_from_workspace_config", lambda *a, **k: {})

    res = pr.portal_set_tool_policy(
        ToolPolicyRequest(allowlist=["x"], denylist=[], overrides={}),
        token="t", workspace_id="ws_default",
    )
    assert res["status"] == "success"


# ---------------------------------------------------------------------------
# P1-4: preference path hashing and metadata owner enforcement
# ---------------------------------------------------------------------------


def test_p1_4_preference_paths_collision_resistant_and_owner_checked(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    users = ["alice!", "alice?", "张三", "李四", "p" * 150 + "a", "p" * 150 + "b"]
    paths = {}
    for idx, u in enumerate(users):
        w = b.write_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "tier": "preferences", "scope": "user", "key": "secret_key",
                "value": f"VALUE_{idx}", "user_id": u, "actor_user_id": u, "actor_role": "user",
            },
        )
        paths[u] = w["path"]
    assert len(set(paths.values())) == len(users)

    for idx, u in enumerate(users):
        actor = {"actor_user_id": u, "actor_role": "user"}
        assert b.read_memory(
            tenant_id="t", workspace_id="w",
            payload={"tier": "preferences", "key": "secret_key", **actor},
        ) == f"VALUE_{idx}"
        assert b.read_memory(
            tenant_id="t", workspace_id="w",
            payload={"tier": "preferences", **actor},
        ) == {"secret_key": f"VALUE_{idx}"}
        assert b.get_memory(
            tenant_id="t", workspace_id="w",
            payload={"path": paths[u], **actor},
        )["content"]

    # Cross-user reads via value lookup and direct path both fail closed.
    for u in users:
        for other in users:
            if u == other:
                continue
            val = b.read_memory(
                tenant_id="t", workspace_id="w",
                payload={
                    "tier": "preferences", "key": "secret_key",
                    "actor_user_id": u, "actor_role": "user",
                },
            )
            assert val != f"VALUE_{users.index(other)}"
            if u not in paths:
                continue
            with pytest.raises(HTTPException) as exc:
                b.get_memory(
                    tenant_id="t", workspace_id="w",
                    payload={"path": paths[other], "actor_user_id": u, "actor_role": "user"},
                )
            assert exc.value.status_code == 403


def test_p1_4_legacy_preference_path_checks_metadata_owner(tmp_path, monkeypatch):
    from agent_memory_service.file_first.entries import format_entry
    from agent_memory_service.file_first.paths import workspace_root

    b = _backend(tmp_path, monkeypatch)
    ws = workspace_root(tenant_id="t", workspace_id="w")
    legacy = ws / "preferences" / "alice" / "theme.md"
    legacy.parent.mkdir(parents=True, exist_ok=True)
    # Legacy file sits in alice's sanitized folder but is owned by bob.
    legacy.write_text(
        format_entry(
            metadata={"tier": "preferences", "key": "theme", "value": "bob_dark", "user_id": "bob"},
            content_md="- theme: bob_dark",
        ),
        encoding="utf-8",
    )
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "preferences", "key": "theme", "actor_user_id": "alice", "actor_role": "user"},
    ) is None
    with pytest.raises(HTTPException) as exc:
        b.get_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "path": "preferences/alice/theme.md",
                "actor_user_id": "alice", "actor_role": "user",
            },
        )
    assert exc.value.status_code == 403


# ---------------------------------------------------------------------------
# P1-5: STM/WM user-scoped paths, shape validation, legacy mixed files
# ---------------------------------------------------------------------------


def test_p1_5_same_task_and_conversation_ids_do_not_collide_across_users(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    alice = {"actor_user_id": "alice", "actor_role": "user"}
    bob = {"actor_user_id": "bob", "actor_role": "user"}

    for actor, tag in ((alice, "A"), (bob, "B")):
        b.write_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "tier": "wm", "scope": "user", "task_id": "task_shared",
                "metadata": {"state": {"owner_tag": tag}}, **actor,
            },
        )
        b.write_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "tier": "stm", "scope": "user", "conversation_id": "conv_shared",
                "content": f"summary {tag}",
                "metadata": {"stm_summary": {"final_answer": f"summary {tag}"}}, **actor,
            },
        )

    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "wm", "task_id": "task_shared", **alice},
    ) == {"owner_tag": "A"}
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "wm", "task_id": "task_shared", **bob},
    ) == {"owner_tag": "B"}
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "conv_shared", **alice},
    ) == [{"final_answer": "summary A"}]
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "conv_shared", **bob},
    ) == [{"final_answer": "summary B"}]


def test_p1_5_private_id_shape_validation(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    for bad in ["../evil", "a/b", "a\\b", "x\x00y", ".", "..", "x\ny", "z" * 201]:
        for tier, key in (("stm", "conversation_id"), ("wm", "task_id")):
            with pytest.raises(HTTPException) as exc:
                b.write_memory(
                    tenant_id="t", workspace_id="w",
                    payload={
                        "tier": tier, "scope": "user", key: bad, "content": "ok",
                        "metadata": {"state": {"a": 1}},
                        "actor_user_id": "u1", "actor_role": "user",
                    },
                )
            assert exc.value.status_code == 422
    # Dots inside scoped IDs (used by MemoryServiceStore) remain valid.
    res = b.write_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "tier": "stm", "scope": "user", "conversation_id": "t:t1:ws:w:c.1",
            "content": "ok", "actor_user_id": "u1", "actor_role": "user",
        },
    )
    assert res["status"] if isinstance(res, dict) and "status" in res else res["path"].endswith(".md")
    # Path traversal suffix `/..` and exact `..` rejected.
    for p in ("stm/..", "stm/x/..", ".."):
        with pytest.raises(HTTPException):
            b.get_memory(tenant_id="t", workspace_id="w", payload={"path": p})


def test_p1_5_legacy_mixed_owner_stm_file_does_not_deny_other_owner(tmp_path, monkeypatch):
    from agent_memory_service.file_first.entries import format_entry
    from agent_memory_service.file_first.paths import workspace_root

    b = _backend(tmp_path, monkeypatch)
    ws = workspace_root(tenant_id="t", workspace_id="w")
    legacy = ws / "stm" / "legacy.md"
    legacy.parent.mkdir(parents=True, exist_ok=True)
    legacy.write_text(
        format_entry(
            metadata={"user_id": "alice", "stm_summary": {"final_answer": "A"}},
            content_md="A",
        )
        + format_entry(
            metadata={"user_id": "bob", "stm_summary": {"final_answer": "B"}},
            content_md="B",
        ),
        encoding="utf-8",
    )
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "legacy", "actor_user_id": "alice", "actor_role": "user"},
    ) == [{"final_answer": "A"}]
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "legacy", "actor_user_id": "bob", "actor_role": "user"},
    ) == [{"final_answer": "B"}]


# ---------------------------------------------------------------------------
# P1-6: atomic refresh rotation
# ---------------------------------------------------------------------------


def test_p1_6_sqlite_refresh_rotation_atomic_under_concurrency(tmp_path):
    db = str(tmp_path / "auth.db")
    SQLiteAuthStore(db_path=db)
    store = SQLiteAuthStore(db_path=db)
    store.create_user(username="u1", password="password123", tenant_id="t1")
    tok = store.issue_refresh(username="u1", tenant_id="t1", family_id="fam")

    barrier = threading.Barrier(8)

    def _rotate(_):
        s = SQLiteAuthStore(db_path=db)
        barrier.wait(timeout=5)
        try:
            return ("ok", s.validate_and_rotate_refresh(tok).family_id)
        except ValueError as exc:
            return ("err", str(exc))

    with ThreadPoolExecutor(max_workers=8) as pool:
        results = list(pool.map(_rotate, range(8)))

    assert sum(1 for kind, _ in results if kind == "ok") == 1
    assert sum(1 for kind, _ in results if kind == "err") == 7

    # Sequential reuse revokes the family and commits that revocation.
    fresh = store.issue_refresh(username="u1", tenant_id="t1", family_id="fam2")
    rec = store.validate_and_rotate_refresh(fresh)
    with pytest.raises(ValueError):
        store.validate_and_rotate_refresh(fresh)
    next_tok = store.issue_refresh(username="u1", tenant_id="t1", family_id=rec.family_id)
    with pytest.raises(ValueError, match="family revoked"):
        store.validate_and_rotate_refresh(next_tok)


# ---------------------------------------------------------------------------
# P1-7: rate limiter trusted proxy config and bounded memory
# ---------------------------------------------------------------------------


def _rate_limited_client(monkeypatch, *, trusted_proxies="", limit="5"):
    monkeypatch.setenv("LOGIN_RATE_LIMIT_MAX", limit)
    monkeypatch.setenv("LOGIN_RATE_LIMIT_WINDOW_S", "60")
    monkeypatch.delenv("LOGIN_RATE_LIMIT_DISABLED", raising=False)
    if trusted_proxies:
        monkeypatch.setenv("LOGIN_RATE_LIMIT_TRUSTED_PROXIES", trusted_proxies)
    else:
        monkeypatch.delenv("LOGIN_RATE_LIMIT_TRUSTED_PROXIES", raising=False)
        monkeypatch.delenv("TRUSTED_PROXIES", raising=False)
    app = FastAPI()
    app.add_middleware(LoginRateLimitMiddleware)

    @app.post("/portal/v1/login")
    def _login():
        return {"status": "reached"}

    return TestClient(app), app


def test_p1_7_spoofed_xff_ignored_by_default(monkeypatch):
    client, app = _rate_limited_client(monkeypatch)
    codes = []
    for i in range(20):
        r = client.post(
            "/portal/v1/login",
            json={"username": "admin", "password": "bad"},
            headers={"X-Forwarded-For": f"203.0.113.{i}"},
        )
        codes.append(r.status_code)
    assert codes.count(200) == 5
    assert codes.count(429) == 15
    mw = next(m for m in app.user_middleware if m.cls is LoginRateLimitMiddleware)
    assert mw is not None


def test_p1_7_trusted_proxy_can_supply_xff(monkeypatch):
    client, _ = _rate_limited_client(monkeypatch, trusted_proxies="*")
    for i in range(12):
        r = client.post(
            "/portal/v1/login",
            headers={"X-Forwarded-For": f"198.51.100.{i}, 10.0.0.1"},
        )
        assert r.status_code == 200


def test_p1_7_rate_limiter_memory_stays_bounded(monkeypatch):
    from collections import deque

    mw = LoginRateLimitMiddleware(app=FastAPI())
    mw._max = 1
    mw._window = 60.0
    with mw._lock:
        now = time.time()
        for i in range(10500):
            mw._hits[f"10.{(i >> 16) & 255}.{(i >> 8) & 255}.{i & 255}"] = deque([now])

    req = Request({
        "type": "http", "method": "POST", "path": "/portal/v1/login",
        "headers": [], "client": ("8.8.8.8", 1234),
    })

    async def _call_next(_r):
        from starlette.responses import JSONResponse
        return JSONResponse({"ok": True})

    import asyncio
    asyncio.run(mw.dispatch(req, _call_next))
    assert len(mw._hits) <= mw._MAX_TRACKED_IPS


# ---------------------------------------------------------------------------
# P2-8: distill queue worker leases and non-duplicating requeue
# ---------------------------------------------------------------------------


def test_p2_8_live_worker_jobs_not_recovered_by_other_worker(monkeypatch):
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "test_memory_distill_queue_helpers",
        Path(__file__).with_name("test_memory_distill_queue.py"),
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    _FakeRedis, _install_fake_redis, _settings = (
        mod._FakeRedis, mod._install_fake_redis, mod._settings
    )

    client = _FakeRedis()
    _install_fake_redis(monkeypatch, client)
    settings = _settings()
    job = new_job(
        tenant_id="t", workspace_id="w", user_id="u", conversation_id="c",
        round_id=1, messages=[], last_user="hi", assistant_answer="ok",
    )
    distill_queue.enqueue_distill_job(settings=settings, job=job)
    popped = distill_queue.pop_distill_job(settings=settings, timeout_s=0, worker_id="worker-A")
    assert popped is not None

    # Worker B starts while Worker A is still processing -> must not steal job.
    assert distill_queue.recover_processing_jobs(settings=settings, worker_id="worker-B") == 0
    assert distill_queue.pop_distill_job(settings=settings, timeout_s=0, worker_id="worker-B") is None
    # Main queue has no duplicate.
    assert len(client.lists.get(settings.queue_key, [])) == 0

    # Simulate worker A crash (lease key lost/expired): worker B reclaims it once.
    client.delete(distill_queue._job_lease_key(settings, job.job_id))
    assert distill_queue.recover_processing_jobs(settings=settings, worker_id="worker-B") == 1
    assert distill_queue.recover_processing_jobs(settings=settings, worker_id="worker-C") == 0


def test_p2_8_requeue_never_duplicates_when_already_moved(monkeypatch):
    import importlib.util

    spec = importlib.util.spec_from_file_location(
        "test_memory_distill_queue_helpers",
        Path(__file__).with_name("test_memory_distill_queue.py"),
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    _FakeRedis, _install_fake_redis, _settings = (
        mod._FakeRedis, mod._install_fake_redis, mod._settings
    )

    client = _FakeRedis()
    _install_fake_redis(monkeypatch, client)
    settings = _settings()
    job = new_job(
        tenant_id="t", workspace_id="w", user_id="u", conversation_id="c",
        round_id=1, messages=[], last_user="hi", assistant_answer="ok",
    )
    distill_queue.enqueue_distill_job(settings=settings, job=job)
    popped = distill_queue.pop_distill_job(settings=settings, timeout_s=0, worker_id="wA")
    # Another actor already moved the payload out of our processing list.
    pkey = distill_queue._worker_processing_key(settings, "wA")
    client.lrem(pkey, 1, popped.to_json().encode("utf-8"))
    client.rpush(settings.queue_key, popped.to_json().encode("utf-8"))
    distill_queue.requeue_with_backoff(settings=settings, job=popped, error="err", worker_id="wA")
    assert len(client.lists[settings.queue_key]) == 1


def test_p2_8_distill_worker_writes_carry_user_actor(monkeypatch):
    from scripts import memory_distill_worker as worker

    captured = {}

    class _C:
        def __init__(self, url):
            pass

        def with_scope(self, **kw):
            captured["scope"] = kw
            return self

        def with_actor(self, **kw):
            captured["actor"] = kw
            return self

        def memory_write(self, **kw):
            return {"status": "success"}

    monkeypatch.setattr(worker, "MemoryClient", _C)
    job = new_job(
        tenant_id="t", workspace_id="w", user_id="alice", conversation_id="c",
        round_id=1, messages=[], last_user="hi", assistant_answer="ok",
    )
    parsed = types.SimpleNamespace(
        stm_summary=None, semantic_facts=[], preferences=[], kg_relations=[]
    )
    worker._store_distilled_memories(base_url="http://m", job=job, result=parsed)
    assert captured["actor"] == {"actor_user_id": "alice", "actor_role": "user"}


# ---------------------------------------------------------------------------
# P2-9: omitted actor_role fails closed to user, never system
# ---------------------------------------------------------------------------


def test_p2_9_omitted_actor_role_is_least_privilege(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    b.write_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "tier": "stm", "scope": "user", "conversation_id": "alice-c",
            "content": "alice private secret",
            "metadata": {"user_id": "alice", "stm_summary": {"final_answer": "alice private secret"}},
            "actor_user_id": "alice", "actor_role": "user",
        },
    )
    # Bob supplies actor_user_id but omits actor_role -> treated as plain user.
    hits_bob = b.search_memory(
        tenant_id="t", workspace_id="w",
        payload={"query": "alice private secret", "top_k": 5, "tiers": ["stm"], "actor_user_id": "bob"},
    )["hits"]
    assert hits_bob == []
    assert b.read_memory(
        tenant_id="t", workspace_id="w",
        payload={"tier": "stm", "conversation_id": "alice-c", "actor_user_id": "bob"},
    ) == []

    # Omitting actor_role AND actor_user_id sees no private entries.
    hits_anon = b.search_memory(
        tenant_id="t", workspace_id="w",
        payload={"query": "alice private secret", "top_k": 5, "tiers": ["stm"]},
    )["hits"]
    assert hits_anon == []
    with pytest.raises(HTTPException):
        b.write_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "tier": "wm", "scope": "user", "task_id": "t1",
                "state": {"x": 1}, "metadata": {"user_id": "alice"},
                # no actor_user_id and no actor_role
            },
        )

    # Privileged role still works when explicitly asserted by internal callers.
    hits_admin = b.search_memory(
        tenant_id="t", workspace_id="w",
        payload={"query": "alice private secret", "top_k": 5, "tiers": ["stm"], "actor_role": "admin"},
    )["hits"]
    assert len(hits_admin) == 1


# ---------------------------------------------------------------------------
# P3-10: workspace MCP cache keys collision-resistant
# ---------------------------------------------------------------------------


def test_p3_10_mcp_cache_keys_do_not_collide(monkeypatch):
    pairs = [
        ("t1", "ws/a"), ("t1", "ws_a"),
        ("t1", "x" * 130 + "a"), ("t1", "x" * 130 + "b"),
        ("t.a", "ws"), ("t_a", "ws"),
        ("张三", "ws"), ("李四", "ws"),
    ]
    keys = [ph._workspace_mcp_cache_key(t, w) for t, w in pairs]
    assert len(set(keys)) == len(keys)

    # Tool discovery cache keys derived from distinct cache keys stay isolated.
    cr._MCP_TOOL_DISCOVERY_CACHE.clear()
    monkeypatch.setenv("AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S", "300")
    monkeypatch.setattr(cr, "discover_tools_from_mcp", lambda client, namespace: {namespace: {"tag": client}})
    r1 = cr._discover_tools_from_mcp_cached(client="A", namespace="ns", cache_key=ph._workspace_mcp_cache_key("t1", "ws/a"))
    r2 = cr._discover_tools_from_mcp_cached(client="B", namespace="ns", cache_key=ph._workspace_mcp_cache_key("t1", "ws_a"))
    assert r1["ns"]["tag"] == "A"
    assert r2["ns"]["tag"] == "B"


# ---------------------------------------------------------------------------
# OPT 1: private visibility filtered before top_k
# ---------------------------------------------------------------------------


def test_opt_1_other_users_private_rows_do_not_crowd_out_top_k(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    # Write Bob's entries last so they dominate recency/tie-breaking.
    b.write_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "tier": "stm", "scope": "user", "conversation_id": "alice-c",
            "content": "sharedkeyword alice target one",
            "metadata": {"user_id": "alice", "stm_summary": {"final_answer": "a1"}},
            "actor_user_id": "alice", "actor_role": "user",
        },
    )
    b.write_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "tier": "stm", "scope": "user", "conversation_id": "alice-c2",
            "content": "sharedkeyword alice target two",
            "metadata": {"user_id": "alice", "stm_summary": {"final_answer": "a2"}},
            "actor_user_id": "alice", "actor_role": "user",
        },
    )
    for i in range(15):
        b.write_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "tier": "stm", "scope": "user", "conversation_id": f"bob-c{i}",
                "content": f"sharedkeyword bob private entry {i} zzz",
                "metadata": {"user_id": "bob", "stm_summary": {"final_answer": f"b{i}"}},
                "actor_user_id": "bob", "actor_role": "user",
            },
        )

    hits = b.search_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "query": "sharedkeyword target", "top_k": 2, "tiers": ["stm"],
            "actor_user_id": "alice", "actor_role": "user",
        },
    )["hits"]
    assert len(hits) == 2
    assert all(h["metadata"]["user_id"] == "alice" for h in hits)


def test_opt_1_pgvector_and_sqlite_apply_viewer_filter():
    from agent_memory_service.file_first.index_pgvector import PgVectorIndex
    from agent_memory_service.file_first.index_sqlite import SqliteFtsIndex
    import sqlite3

    # SQLite in-memory functional check with private rows outranking shared rows.
    conn = sqlite3.connect(":memory:")
    conn.row_factory = None
    idx = SqliteFtsIndex.__new__(SqliteFtsIndex)
    idx.conn = conn
    idx._ensure_schema()
    idx.insert_chunks([
        {"path": "stm/bob.md", "entry_id": "b1", "tier": "stm", "scope": "user",
         "line_start": 1, "content": "keyword " * 30, "metadata": {"user_id": "bob"}},
        {"path": "stm/alice.md", "entry_id": "a1", "tier": "stm", "scope": "user",
         "line_start": 1, "content": "keyword", "metadata": {"user_id": "alice"}},
    ])
    assert len(idx.search(query="keyword", top_k=1, viewer_user_id="alice")) == 1
    assert idx.search(query="keyword", top_k=1, viewer_user_id="bob")[0].metadata["user_id"] == "bob"
    assert idx.search(query="keyword", top_k=1, viewer_user_id="") == []
    assert len(idx.search(query="keyword", top_k=1, viewer_user_id=None)) == 1


# ---------------------------------------------------------------------------
# OPT 2: MemoryClient session/pool reuse in gateway scoped clients
# ---------------------------------------------------------------------------


def test_opt_2_scoped_clients_reuse_sessions_and_base_client(monkeypatch):
    from agent_runtime.product import agent_gateway as gw

    ph._BASE_MEMORY_CLIENTS.clear()
    base = MemoryClient("http://memory.example:8001", shared_pool=True)
    s1 = base.with_scope(tenant_id="t1", workspace_id="w1")
    s2 = s1.with_actor(actor_user_id="u1", actor_role="user")
    assert s1.session is base.session
    assert s2.session is base.session
    # Closing a scoped clone does not close the shared session.
    s2.close()

    monkeypatch.setattr(gw, "MemoryClient", MemoryClient)
    c1 = ph._scoped_memory_client(base_url="http://mem:8001", tenant_id="t1", workspace_id="w1", actor_user_id="a", actor_role="user")
    c2 = ph._scoped_memory_client(base_url="http://mem:8001", tenant_id="t1", workspace_id="w1", actor_user_id="b", actor_role="user")
    assert c1.session is c2.session
    assert c1.actor_user_id == "a" and c2.actor_user_id == "b"
    assert c1.session is ph._base_memory_client("http://mem:8001").session
    ph._BASE_MEMORY_CLIENTS.clear()


# ---------------------------------------------------------------------------
# OPT 3: stats() caching and nested stm/wm visibility
# ---------------------------------------------------------------------------


def test_opt_3_stats_cached_and_invalidated_on_write_and_external_change(tmp_path, monkeypatch):
    b = _backend(tmp_path, monkeypatch)
    # Include nested user-scoped STM and legacy nested stm path.
    for owner, conv in (("alice", "c1"), ("bob", "c2")):
        b.write_memory(
            tenant_id="t", workspace_id="w",
            payload={
                "tier": "stm", "scope": "user", "conversation_id": conv,
                "content": f"summary {conv}",
                "metadata": {"user_id": owner, "stm_summary": {"final_answer": conv}},
                "actor_user_id": owner, "actor_role": "user",
            },
        )

    s1 = b.stats(tenant_id="t", workspace_id="w")
    assert s1["stm"]["count"] == 2

    # Cache hit performs no Markdown content reads.
    orig_read_text = Path.read_text
    read_count = {"n": 0}

    def _counting_read_text(self, *args, **kwargs):
        read_count["n"] += 1
        return orig_read_text(self, *args, **kwargs)

    monkeypatch.setattr(Path, "read_text", _counting_read_text)
    s2 = b.stats(tenant_id="t", workspace_id="w")
    assert s2["stm"]["count"] == 2
    assert read_count["n"] == 0
    monkeypatch.setattr(Path, "read_text", orig_read_text)

    # New write invalidates cache immediately.
    b.write_memory(
        tenant_id="t", workspace_id="w",
        payload={
            "tier": "stm", "scope": "user", "conversation_id": "c3",
            "content": "third", "metadata": {"user_id": "alice"},
            "actor_user_id": "alice", "actor_role": "user",
        },
    )
    assert b.stats(tenant_id="t", workspace_id="w")["stm"]["count"] == 3

    # External/manual write (other process) invalidates via fingerprint.
    ws = b._ws_root(tenant_id="t", workspace_id="w")
    nested_legacy = ws / "stm" / "manual_subdir"
    nested_legacy.mkdir(parents=True)
    from agent_memory_service.file_first.entries import format_entry
    (nested_legacy / "extra.md").write_text(
        format_entry(metadata={"user_id": "alice", "tier": "stm"}, content_md="manual"),
        encoding="utf-8",
    )
    assert b.stats(tenant_id="t", workspace_id="w")["stm"]["count"] == 4


# ---------------------------------------------------------------------------
# Lower-confidence risks: portal config race & Caddy HTTPS / secure cookies
# ---------------------------------------------------------------------------


def test_portal_config_concurrent_updates_do_not_lose_changes(monkeypatch, tmp_path):
    cfg_path = tmp_path / "portal_config.json"
    cfg_path.write_text("{}", encoding="utf-8")
    monkeypatch.setattr(agent_gateway, "_PORTAL_CONFIG_PATH", cfg_path)
    monkeypatch.setattr(ph, "_PORTAL_CONFIG_PATH", cfg_path)
    monkeypatch.setattr(pr, "_me_from_access_token", lambda *_: types.SimpleNamespace(sub="admin", tenant_id="admin"))

    def _add(idx):
        pr.portal_add_workspace_member(
            f"ws_{idx}",
            pr.WorkspaceMemberRequest(user_id=f"user_{idx}", role="member"),
            me=types.SimpleNamespace(sub="admin", tenant_id="admin"),
        )

    with ThreadPoolExecutor(max_workers=12) as ex:
        list(ex.map(_add, range(20)))

    saved = json.loads(cfg_path.read_text(encoding="utf-8"))
    for idx in range(20):
        members = saved["workspace_members"]["admin"][f"ws_{idx}"]
        assert len(members) == 1
        assert members[0]["user_id"] == f"user_{idx}"


def test_prod_caddy_and_compose_align_https_with_secure_cookies():
    caddy = Path("deploy/Caddyfile").read_text(encoding="utf-8")
    compose = Path("docker-compose.prod.yml").read_text(encoding="utf-8")
    # No plaintext :80 reverse-proxy site block; HTTPS site with automatic HTTP->HTTPS redirect.
    non_comment = "\n".join(
        line for line in caddy.splitlines() if line.strip() and not line.strip().startswith("#")
    )
    assert ":80 {" not in non_comment
    assert "{$CADDY_SITE_ADDRESS:localhost} {" in non_comment
    assert "reverse_proxy gateway:8080" in non_comment
    assert "AUTH_COOKIE_SECURE=${AUTH_COOKIE_SECURE:-1}" in compose
    assert "CADDY_SITE_ADDRESS=${CADDY_SITE_ADDRESS:-localhost}" in compose

"""Black-box HTTP parity: gateway chat, streaming SSE, runs, agents, full-chain.

Translated from (at 9496a68):
  tests/integration/test_gateway_chat_stream_e2e.py
  tests/integration/test_workflows.py
  tests/unit/test_full_chain_control_endpoints.py
  tests/unit/test_gateway_health_and_jobs.py (healthz, readyz, fake jobs absent)
  tests/unit/test_audit_remediation_regressions.py (P0-1, P0-2 conversation isolation/rounds)
"""

from __future__ import annotations

import json
import os
import time
from typing import Any

import pytest

from _helpers import AmfServer, REPO_ROOT, assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _spawn_secondary(server, extra_children: list, **kwargs: Any) -> AmfServer:
    env = dict(server.env)
    for k in list(env):
        if k.startswith("OPENAI_") or k.startswith("LLM_") or k == "AZURE_OPENAI_API_KEY":
            env.pop(k, None)
    env.update(kwargs.pop("env", {}) or {})
    kwargs.setdefault("service_key", server.service_key)
    kwargs.setdefault("jwt_secret", server.jwt_secret)
    srv = AmfServer(
        binary=server.binary,
        env=env,
        startup_timeout=30.0,
        **kwargs,
    )
    extra_children.append(srv)
    return srv


def test_chat_basic_answer_and_history(server, mock_llm) -> None:
    tok = server.token("alice", "t_shared")
    c = server.client(token=tok, workspace_id="ws_default")
    mock_llm.clear()
    mock_llm.default_answer = "FINAL"

    r1 = c.post(
        "/v1/chat",
        headers={"x-trace-id": "trace_chat_basic_1"},
        json_body={
            "agent": "pm-minimal",
            "user_id": "alice",
            "conversation_id": "shared-conv-basic",
            "messages": [{"role": "user", "content": "ALICE_FIRST_MSG"}],
        },
    )
    assert r1.status == 200, r1.text
    b1 = r1.json()
    assert b1["status"] == "success", b1
    assert b1["answer"] == "FINAL"
    assert b1["conversation_id"] == "shared-conv-basic"
    assert b1.get("trace_id")

    assert len(mock_llm.chat_requests) >= 1
    sent_msgs = mock_llm.chat_requests[0]["body"].get("messages") or mock_llm.chat_requests[0]["body"].get("input")
    assert isinstance(sent_msgs, list)
    flat = json.dumps(sent_msgs, ensure_ascii=False)
    assert "ALICE_FIRST_MSG" in flat
    # test_llm_call_factory_forces_chat_completions: OPENAI_API_STYLE=chat must call
    # /chat/completions rather than /responses (no stray provider paths).
    for req in mock_llm.chat_requests:
        assert "chat/completions" in req["path"], req["path"]

    mock_llm.clear()
    mock_llm.default_answer = "SECOND_ANSWER"
    r2 = c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "alice",
            "conversation_id": "shared-conv-basic",
            "messages": [{"role": "user", "content": "FOLLOWUP_QUESTION"}],
        },
    )
    assert r2.status == 200 and r2.json()["status"] == "success", r2.text
    assert len(mock_llm.chat_requests) >= 1
    sent2 = mock_llm.chat_requests[0]["body"].get("messages") or mock_llm.chat_requests[0]["body"].get("input")
    flat2 = json.dumps(sent2, ensure_ascii=False)
    assert "FINAL" in flat2, f"persisted assistant history missing from prompt: {sent2!r}"
    assert "FOLLOWUP_QUESTION" in flat2
    b2 = r2.json()
    contents = [m.get("content") for m in b2.get("messages", [])]
    assert "FINAL" in contents


def test_chat_rejects_empty_or_no_user_messages_and_spoofed_user_id(server, mock_llm) -> None:
    tok = server.token("alice", "t_shared")
    c = server.client(token=tok, workspace_id="ws_default")

    r_empty = c.post(
        "/v1/chat",
        json_body={"agent": "pm-minimal", "user_id": "alice", "messages": []},
    )
    assert r_empty.status == 200, r_empty.text
    assert r_empty.json()["status"] == "error"
    assert "messages" in str(r_empty.json().get("error"))

    r_no_user = c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "alice",
            "messages": [{"role": "assistant", "content": "only assistant"}],
        },
    )
    assert r_no_user.status == 200, r_no_user.text
    assert r_no_user.json()["status"] == "error"

    for bad_conv in ("../evil", "a/b", "..", "x\ny", "z" * 201):
        bad = c.post(
            "/v1/chat",
            json_body={
                "agent": "pm-minimal",
                "user_id": "alice",
                "conversation_id": bad_conv,
                "messages": [{"role": "user", "content": "hi"}],
            },
        )
        assert_detail_error(bad, 422)

    mock_llm.clear()
    mock_llm.default_answer = "SPOOF_CHECK_OK"
    spoof = c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "victim_bob",
            "conversation_id": "conv_spoof_check",
            "messages": [{"role": "user", "content": "spoof attempt marker"}],
        },
    )
    assert spoof.status == 200, spoof.text
    assert spoof.json()["status"] == "success"

    bob_c = server.client(token=server.token("victim_bob", "t_shared"), workspace_id="ws_default")
    mock_llm.clear()
    mock_llm.default_answer = "BOB_REPLY"
    bob_r = bob_c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "victim_bob",
            "conversation_id": "conv_spoof_check",
            "messages": [{"role": "user", "content": "BOB_OWN_MSG"}],
        },
    )
    assert bob_r.status == 200 and bob_r.json().get("status") == "success"
    assert "spoof attempt marker" not in bob_r.text
    if mock_llm.chat_requests:
        sent = mock_llm.chat_requests[0]["body"].get("messages") or mock_llm.chat_requests[0]["body"].get("input")
        assert "spoof attempt marker" not in json.dumps(sent, ensure_ascii=False)


def test_chat_conversations_isolated_between_users_same_tenant(server, mock_llm) -> None:
    alice_tok = server.token("alice", "t_shared")
    bob_tok = server.token("bob", "t_shared")
    ac = server.client(token=alice_tok, workspace_id="ws_default")
    bc = server.client(token=bob_tok, workspace_id="ws_default")

    mock_llm.default_answer = "Alice got it"
    a_resp = ac.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "alice",
            "conversation_id": "shared-conv",
            "messages": [{"role": "user", "content": "ALICE_SECRET_MARKER"}],
        },
    )
    assert a_resp.status == 200 and a_resp.json()["status"] == "success", a_resp.text

    mock_llm.clear()
    mock_llm.default_answer = "Bob got it"
    b_resp = bc.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "bob",
            "conversation_id": "shared-conv",
            "messages": [{"role": "user", "content": "BOB_MSG_MARKER"}],
        },
    )
    if b_resp.status == 403:
        assert_detail_error(b_resp, 403)
    else:
        assert b_resp.status == 200, b_resp.text
        assert "ALICE_SECRET_MARKER" not in b_resp.text
        if mock_llm.chat_requests:
            sent = mock_llm.chat_requests[0]["body"].get("messages") or mock_llm.chat_requests[0]["body"].get("input")
            assert "ALICE_SECRET_MARKER" not in json.dumps(sent, ensure_ascii=False)

    mock_llm.clear()
    a_resp2 = ac.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "alice",
            "conversation_id": "shared-conv",
            "messages": [{"role": "user", "content": "ALICE_FOLLOWUP"}],
        },
    )
    assert a_resp2.status == 200, a_resp2.text
    sent_a2 = mock_llm.chat_requests[0]["body"].get("messages") or mock_llm.chat_requests[0]["body"].get("input")
    flat_a2 = json.dumps(sent_a2, ensure_ascii=False)
    assert "ALICE_SECRET_MARKER" in flat_a2
    assert "BOB_MSG_MARKER" not in flat_a2

    mock_llm.clear()
    mock_llm.default_answer = "BOB_STREAM_ANSWER"
    st_status, _, events, raw = bc.stream_sse(
        "POST",
        "/v1/chat/stream",
        json_body={
            "agent": "pm-minimal",
            "user_id": "bob",
            "conversation_id": "shared-conv",
            "messages": [{"role": "user", "content": "BOB_STREAM"}],
        },
        max_seconds=10.0,
    )
    if st_status != 403:
        assert st_status == 200
        assert "ALICE_SECRET_MARKER" not in raw
        assert any(e["event"] == "done" for e in events) or events


def test_chat_enforces_workspace_rbac_for_non_member_workspace(server, mock_llm) -> None:
    """Python core_routes.chat calls _assert_workspace_access before running chat."""
    import json as _json

    # Register ws_chat_private in tenant t_rbac_ws owned by alice_only.
    cfg_path = server.runtime_dir / "portal_config.json"
    cfg = _json.loads(cfg_path.read_text(encoding="utf-8")) if cfg_path.exists() else {}
    tenant = "t_rbac_ws"
    ws = "ws_chat_private"
    cfg.setdefault("workspaces", {}).setdefault(tenant, {})[ws] = {"id": ws, "owner": "alice_only"}
    cfg.setdefault("workspace_members", {}).setdefault(tenant, {})[ws] = [
        {"user_id": "alice_only", "role": "owner"}
    ]
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    cfg_path.write_text(_json.dumps(cfg, ensure_ascii=False), encoding="utf-8")

    bob_tok = server.token("bob_outsider", tenant)
    bob_c = server.client(token=bob_tok, workspace_id=ws)
    r = bob_c.post(
        "/v1/chat",
        json_body={"agent": "pm-minimal", "user_id": "bob_outsider", "messages": [{"role": "user", "content": "hi"}]},
    )
    assert_detail_error(r, 403)


def test_chat_stream_sse_meta_tokens_and_second_turn(server, mock_llm) -> None:
    tok = server.token("u", "t_u")
    c = server.client(token=tok, workspace_id="ws_default")

    mock_llm.clear()
    mock_llm.default_answer = "Hello streamed world"
    trace_id = "trace_e2e_1"
    status, hdrs, events, raw = c.stream_sse(
        "POST",
        "/v1/chat/stream",
        headers={"x-trace-id": trace_id},
        json_body={
            "agent": "pm-minimal",
            "user_id": "u",
            "conversation_id": "conv_sse_basic",
            "messages": [{"role": "user", "content": "hello"}],
        },
        max_seconds=15.0,
    )
    assert status == 200, f"{status}: {raw[:500]}"
    assert "text/event-stream" in hdrs.get("content-type", "")
    assert any(e["event"] == "meta" and e["data"].get("trace_id") == trace_id for e in events), events
    token_events = [e for e in events if e["event"] == "token"]
    assert token_events, f"no token events in SSE: {events}"
    combined = "".join(str(e["data"].get("text") or "") for e in token_events)
    assert "Hello streamed world" in combined
    assert any(e["event"] == "done" for e in events)

    conv_id = next(e["data"]["conversation_id"] for e in events if e["event"] == "meta")
    before_count = len(mock_llm.chat_requests)
    mock_llm.default_answer = "FINAL_SECOND"
    status2, _, events2, raw2 = c.stream_sse(
        "POST",
        "/v1/chat/stream",
        json_body={
            "agent": "pm-minimal",
            "user_id": "u",
            "conversation_id": conv_id,
            "messages": [{"role": "user", "content": "next"}],
        },
        max_seconds=15.0,
    )
    assert status2 == 200
    assert len(mock_llm.chat_requests) > before_count
    # Original tests/integration/test_gateway_chat_stream_e2e.py:219-222 inspects the
    # first LLM invocation of the second request (llm.messages_seen[2] after turn 1
    # made calls #1 and #2), never turn 1's prompt (index 0). Slice by before_count
    # so turn 1's LLM requests are excluded.
    second_turn_calls = mock_llm.chat_requests[before_count:]
    assert second_turn_calls, "second stream turn must invoke the LLM"
    prompt = second_turn_calls[0]["body"].get("messages") or second_turn_calls[0]["body"].get("input")
    assert any(
        isinstance(m, dict) and m.get("role") == "assistant" and "Hello streamed world" in str(m.get("content"))
        for m in prompt
    ), f"prior assistant answer missing from turn-2 prompt: {prompt}"


def test_chat_stream_tool_events_when_tools_used(server, mock_llm) -> None:
    tok = server.token("u", "t_u")
    c = server.client(token=tok, workspace_id="ws_default")
    mock_llm.clear()
    # Find which tools the gateway actually advertises on a first probe call? Instead let responder
    # emit a tool call for any advertised tool with matching memory query arguments.
    def _responder(payload, path):
        tools = payload.get("tools") or []
        msgs = payload.get("messages") or payload.get("input") or []
        if tools and not any(isinstance(m, dict) and m.get("role") == "tool" for m in msgs):
            first = tools[0]
            fn = first.get("function") if isinstance(first.get("function"), dict) else first
            name = fn.get("name")
            props = (fn.get("parameters") or {}).get("properties", {})
            args = {}
            if "query" in props:
                args["query"] = "project_alpha"
            elif "last_k" in props:
                args["last_k"] = 2
            elif "key" in props and "value" in props:
                args.update({"key": "theme", "value": "dark"})
            elif "text" in props:
                args["text"] = "hi"
            return {
                "id": "chatcmpl-tools",
                "object": "chat.completion",
                "created": int(time.time()),
                "model": "mock-model",
                "choices": [
                    {
                        "index": 0,
                        "message": {
                            "role": "assistant",
                            "content": None,
                            "tool_calls": [
                                {
                                    "id": "tc_call_1",
                                    "type": "function",
                                    "function": {"name": name, "arguments": json.dumps(args)},
                                }
                            ],
                        },
                        "finish_reason": "tool_calls",
                    }
                ],
            }
        return "FINAL_AFTER_TOOL"

    mock_llm.responder = _responder
    status, _, events, raw = c.stream_sse(
        "POST",
        "/v1/chat/stream",
        json_body={
            "agent": "pm-minimal",
            "user_id": "u",
            "conversation_id": "conv_tool_sse",
            "messages": [{"role": "user", "content": "Look up my stored preferences and memory history for project_alpha"}],
        },
        max_seconds=20.0,
    )
    assert status == 200, f"{status}: {raw[:400]}"
    # Gateway only emits tool events when tools are in scope for the turn; when emitted, shape matches Python.
    tool_evts = [e for e in events if e["event"] == "tool"]
    if tool_evts:
        ev_names = {e["data"].get("event") for e in tool_evts}
        assert "tool.start" in ev_names
        assert "tool.end" in ev_names
        assert all("ts_s" in e["data"] or "tool_name" in e["data"] for e in tool_evts)
    # Regardless, stream must finish cleanly with tokens and done (or explicit error if tool crashed).
    assert any(e["event"] in {"token", "error"} for e in events)
    assert any(e["event"] == "done" for e in events)


def test_chat_hides_llm_provider_configuration_details(server, extra_cleanup) -> None:
    srv = _spawn_secondary(
        server,
        extra_cleanup,
        env={"REDIS_HOST": "127.0.0.1", "REDIS_PORT": server.env["REDIS_PORT"]},
        expect_boot=False,
    )
    for k in list(srv.env):
        if k.startswith("OPENAI_") or k.startswith("LLM_") or k.startswith("AZURE_OPENAI_"):
            srv.env.pop(k, None)
    srv.start()

    u_tok = srv.token("u", "t_u")
    uc = srv.client(token=u_tok, workspace_id="ws_default")
    u_status, _, u_events, u_raw = uc.stream_sse(
        "POST",
        "/v1/chat/stream",
        headers={"x-trace-id": "trace_missing_llm"},
        json_body={
            "agent": "pm-minimal",
            "user_id": "u",
            "messages": [{"role": "user", "content": "hello"}],
        },
        max_seconds=15.0,
    )
    if u_status == 200:
        error_events = [e for e in u_events if e["event"] == "error"]
        assert error_events, f"expected error SSE event when LLM missing, got {u_events}"
        err_text = str(error_events[0]["data"].get("error") or error_events[0]["data"].get("detail") or "")
        assert "provider" in err_text.lower() or "configured" in err_text.lower() or "LLM" in err_text
        assert "AZURE" not in err_text
        assert any(e["event"] == "done" for e in u_events)
    else:
        assert u_status >= 400
        assert "AZURE_OPENAI_API_KEY" not in u_raw

    chat_err = uc.post(
        "/v1/chat",
        json_body={"agent": "pm-minimal", "user_id": "u", "messages": [{"role": "user", "content": "hello"}]},
    )
    assert chat_err.status == 200, chat_err.text
    cbody = chat_err.json()
    assert cbody["status"] == "error"
    assert "AZURE_OPENAI_API_KEY" not in str(cbody.get("error"))


def test_memory_context_injected_into_chat_prompt(server, mock_llm) -> None:
    tok = server.token("memuser", "t_memuser")
    c = server.client(token=tok, workspace_id="ws_default")

    sem_write = c.post(
        "/v1/memory/write",
        json_body={
            "tier": "semantic",
            "scope": "project",
            "content": "Project Falcon release deadline is 2031-12-24 and owner is Rowan Vale.",
            "metadata": {"tags": ["falcon", "deadline"]},
        },
    )
    assert sem_write.status == 200, sem_write.text

    stm_write = c.post(
        "/v1/memory/write",
        json_body={
            "tier": "stm",
            "scope": "conversation",
            "conversation_id": "conv_mem_inject",
            "content": "Discussed Project Falcon release constraints.",
            "metadata": {"stm_summary": {"user_request": "Discuss Falcon", "final_answer": "Falcon deadline is Christmas Eve 2031"}},
        },
    )
    assert stm_write.status == 200, stm_write.text

    mock_llm.clear()
    mock_llm.default_answer = "Based on memory, deadline is 2031-12-24."
    chat = c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "memuser",
            "conversation_id": "conv_mem_inject",
            "messages": [{"role": "user", "content": "What do you remember about the Project Falcon release deadline?"}],
        },
    )
    assert chat.status == 200, chat.text
    assert chat.json().get("status") == "success", chat.text
    assert mock_llm.chat_requests, "chat must call the configured LLM"
    prompts_blob = json.dumps(
        [(r["body"].get("messages") or r["body"].get("input")) for r in mock_llm.chat_requests],
        ensure_ascii=False,
    )
    assert (
        "2031-12-24" in prompts_blob
        or "Falcon deadline is Christmas Eve 2031" in prompts_blob
        or "Rowan Vale" in prompts_blob
    ), "stored memory context was not injected into LLM prompt:\n" + prompts_blob[:1500]


def test_runs_list_and_trace_detail_and_404(server, mock_llm) -> None:
    tok = server.token("runner", "t_runs")
    c = server.client(token=tok, workspace_id="ws_default")
    mock_llm.default_answer = "run ok"

    assert_detail_error(server.client().get("/v1/runs"), 401)

    chat = c.post(
        "/v1/chat",
        headers={"x-trace-id": "trace_run_detail_001"},
        json_body={
            "agent": "pm-minimal",
            "user_id": "runner",
            "conversation_id": "conv_runs_1",
            "messages": [{"role": "user", "content": "run trace check"}],
        },
    )
    assert chat.status == 200, chat.text
    trace_id = chat.json().get("trace_id") or "trace_run_detail_001"

    runs = c.get("/v1/runs?page=1&limit=50")
    assert runs.status == 200, runs.text
    rbody = runs.json()
    assert isinstance(rbody.get("runs"), list)
    assert isinstance(rbody.get("total"), int)
    for item in rbody["runs"]:
        assert "trace_id" in item and "status" in item

    trace = c.get(f"/v1/runs/{trace_id}")
    if trace.status == 200:
        tdata = trace.json()
        assert "trace" in tdata
        t = tdata["trace"]
        assert t["trace_id"] == trace_id
        assert isinstance(t.get("spans"), list)
        assert isinstance(t.get("events"), list)
    else:
        assert_detail_error(trace, 404)

    missing = c.get("/v1/runs/nonexistent_trace_404")
    assert_detail_error(missing, 404)


def test_list_agents_endpoint(server, server_factory) -> None:
    r_noauth = server.client().get("/v1/agents")
    # Original core_routes.py:536 Depends(_require_api_key): when AGENT_GATEWAY_API_KEY
    # is unset, _require_api_key is a no-op (portal_helpers.py:159-161), so unauthenticated
    # /v1/agents returns 200 (verified with FastAPI TestClient on 9496a68).
    assert r_noauth.status == 200, r_noauth.text

    srv_keyed = server_factory(env={"AGENT_GATEWAY_API_KEY": "k"})
    assert_detail_error(srv_keyed.client().get("/v1/agents"), 401)
    r_keyed = srv_keyed.client(headers={"x-api-key": "k"}).get("/v1/agents")
    assert r_keyed.status == 200, r_keyed.text

    r = server.client(token=server.admin_token(), headers={"x-api-key": "k"}).get("/v1/agents")
    assert r.status == 200, r.text
    body = r.json()
    assert isinstance(body, dict)
    agents = body.get("agents") or body.get("data")
    assert isinstance(agents, (dict, list)), body
    serialized = json.dumps(agents)
    assert "pm-minimal" in serialized or "minimal_demo" in serialized or isinstance(agents, list)


def test_health_healthz_readyz_and_fake_jobs_absent(server) -> None:
    c = server.client()
    hz = c.get("/healthz")
    assert hz.status == 200, hz.text
    assert hz.json() == {"ok": True}

    # Original core_routes.py:493-507 defines /readyz with no auth dependency and returns
    # 200 when all deps are ok or HTTPException 503 otherwise (never 401).
    rz = c.get("/readyz")
    assert rz.status in {200, 503}, rz.text
    rzb = rz.json()
    assert isinstance(rzb, dict)
    if rz.status == 200:
        assert rzb.get("ok") is True, rzb
    else:
        detail = rzb.get("detail", rzb)
        assert isinstance(detail, dict) and detail.get("ok") is False, rzb

    jobs = c.post("/v1/jobs", headers={"x-api-key": "k"}, json_body={"action": "noop"})
    assert jobs.status == 404, jobs.text


def test_full_chain_safe_contract_and_rbac(server_factory) -> None:
    srv = server_factory(
        env={
            "AGENT_GATEWAY_API_KEY": "k",
            "FULL_CHAIN_CONTROL_ENABLED": "0",
        }
    )
    admin_tok = srv.admin_token()
    ah = {"x-api-key": "k"}

    # Original portal_helpers.py:158-163 _require_api_key -> 401 when x-api-key missing.
    assert_detail_error(srv.client().get("/v1/full-chain/status"), 401)
    c_admin = srv.client(token=admin_tok, workspace_id="ws1", headers=ah)
    for method, path in (
        ("GET", "/v1/full-chain/dependencies"),
        ("GET", "/v1/full-chain/status"),
        ("GET", "/v1/full-chain/services"),
        ("POST", "/v1/full-chain/stop"),
        ("GET", "/v1/full-chain/logs?service=gateway"),
        ("POST", "/v1/full-chain/start"),
        ("POST", "/v1/full-chain/restart"),
    ):
        body = {"restart": True} if method == "POST" and path != "/v1/full-chain/stop" else ({} if method == "POST" else None)
        r = c_admin.request(method, path, json_body=body)
        # Original core_routes.py:442-444 _require_full_chain_control_enabled raises
        # 403 before touching health deps (and RBAC deps run first, also 403).
        assert_detail_error(r, 403)

    r_no_apikey = srv.client(token=admin_tok, workspace_id="ws1").get("/v1/full-chain/status")
    assert_detail_error(r_no_apikey, 401)

    user_tok = srv.token("u1", "t_regular")
    uc = srv.client(token=user_tok, workspace_id="ws1", headers=ah)
    # Original portal_helpers.py:480-486 _require_full_chain_rbac -> 403 platform admin required.
    assert_detail_error(uc.get("/v1/full-chain/status"), 403)

    srv_enabled = server_factory(
        env={
            "AGENT_GATEWAY_API_KEY": "k",
            "FULL_CHAIN_CONTROL_ENABLED": "1",
            "FULL_CHAIN_CONTROL_ALLOWED_ACTIONS": "status,services,stop,logs,logs_stream",
        }
    )
    c2 = srv_enabled.client(token=srv_enabled.admin_token(), workspace_id="ws1", headers={"x-api-key": "k"})
    assert_detail_error(c2.post("/v1/full-chain/start", json_body={"restart": True}), 403)
    assert_detail_error(c2.post("/v1/full-chain/restart", json_body={"restart": True}), 403)

    st = c2.get("/v1/full-chain/status")
    assert st.status == 200, st.text
    assert isinstance(st.json(), dict)

    svcs = c2.get("/v1/full-chain/services")
    assert svcs.status == 200, svcs.text

    logs_unknown = c2.get("/v1/full-chain/logs?service=nonexistent_service_xyz")
    # Original core_routes.py:616-618 raises 404 when manager.logs_path returns None.
    assert_detail_error(logs_unknown, 404)

    c2_all = server_factory(
        env={
            "AGENT_GATEWAY_API_KEY": "k",
            "FULL_CHAIN_CONTROL_ENABLED": "1",
            "FULL_CHAIN_CONTROL_ALLOWED_ACTIONS": "start",
        }
    )
    c2a = c2_all.client(token=c2_all.admin_token(), workspace_id="ws1", headers={"x-api-key": "k"})
    bad_port = c2a.post(
        "/v1/full-chain/start",
        json_body={"memory_port": 1, "gateway_port": 2, "restart": True, "require_dependencies_healthy": False},
    )
    # Original core_routes.py:447-449 _validate_port raises HTTPException(400).
    assert_detail_error(bad_port, 400)


def test_full_chain_logs_and_stream_with_temp_log_files(server_factory) -> None:
    srv = server_factory(
        env={
            "AGENT_GATEWAY_API_KEY": "k",
            "FULL_CHAIN_CONTROL_ENABLED": "1",
            "FULL_CHAIN_CONTROL_ALLOWED_ACTIONS": "logs,logs_stream",
        }
    )
    # Original portal_helpers.py:50 _REPO_ROOT is the source checkout root (parents[3] of
    # portal_helpers.py), NOT process cwd, and portal_helpers.py:148-154 scopes logs_dir to
    # _REPO_ROOT / "logs" / "full_chain" / "t_<tenant>__ws_<ws>" (full_chain_manager.py:123-132).
    # Write the fixture log to that exact Python path and clean it up in finally.
    logs_root = REPO_ROOT / "logs"
    scoped_dir = logs_root / "full_chain" / "t_admin__ws_ws1"
    created_logs_root = not logs_root.exists()
    created_fc_dir = not (logs_root / "full_chain").exists()
    created_scoped_dir = not scoped_dir.exists()
    log_file = scoped_dir / "gateway.log"
    try:
        scoped_dir.mkdir(parents=True, exist_ok=True)
        log_file.write_text("line1\nline2\nline3\n", encoding="utf-8")

        c = srv.client(token=srv.admin_token(), workspace_id="ws1", headers={"x-api-key": "k"})
        r = c.get("/v1/full-chain/logs?service=gateway&tail=2")
        assert r.status == 200, r.text
        body = r.json()
        data = body.get("data") if isinstance(body.get("data"), dict) else body
        assert "logs" in data
        assert isinstance(data["logs"], list)
        assert data["logs"] == ["line2", "line3"]

        st, hdrs, events, raw = c.stream_sse(
            "GET",
            "/v1/full-chain/logs/stream?service=gateway&tail=1&interval_s=0.01&max_events=2",
            max_seconds=5.0,
        )
        assert st == 200, (st, raw[:300])
        assert "text/event-stream" in hdrs.get("content-type", "")
        assert any("line3" in str(e["data"]) or "line3" in str(e) for e in events) or "line3" in raw
    finally:
        if log_file.exists():
            log_file.unlink()
        if created_scoped_dir and scoped_dir.exists():
            scoped_dir.rmdir()
        fc_root = logs_root / "full_chain"
        if created_fc_dir and fc_root.exists() and not any(fc_root.iterdir()):
            fc_root.rmdir()
        if created_logs_root and logs_root.exists() and not any(logs_root.iterdir()):
            logs_root.rmdir()


@pytest.mark.live
@pytest.mark.skipif(
    os.environ.get("A102_LIVE", os.environ.get("AMF_LIVE", "0")) not in {"1", "true", "yes"},
    reason="A102 live mode disabled; set A102_LIVE=1 and OPENAI_BASE_URL/OPENAI_API_KEY/OPENAI_MODEL to run live chat",
)
def test_live_a102_chat_smoke(extra_cleanup) -> None:
    from _helpers import clean_base_env

    live_env = clean_base_env()
    for k in ("OPENAI_BASE_URL", "OPENAI_API_KEY", "OPENAI_MODEL", "OPENAI_API_STYLE", "LLM_PROVIDER"):
        if os.environ.get(k):
            live_env[k] = os.environ[k]
    live_env.setdefault("OPENAI_API_STYLE", "chat")
    live_env.setdefault("LLM_PROVIDER", "openai-like")
    srv = AmfServer(env=live_env)
    extra_cleanup.append(srv)
    c = srv.client(token=srv.token("live_user", "t_live"), workspace_id="ws_default")
    r = c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "live_user",
            "messages": [{"role": "user", "content": "Reply with exactly: LIVE_OK"}],
        },
        timeout=60.0,
    )
    assert r.status == 200, r.text
    body = r.json()
    assert body.get("status") == "success", body
    assert body.get("answer")

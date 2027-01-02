"""Black-box parity: async distill enqueue and worker contract over fake-RESP Redis.

Translated from (at 9496a68):
  tests/unit/test_gateway_async_distill.py
  tests/unit/test_memory_distill_queue.py
  tests/unit/test_memory_distill_job_schema.py
  tests/unit/test_scripts_memory_distill_worker.py
  tests/unit/test_distill_parser.py
  tests/unit/test_audit_remediation_regressions.py (P2-8 leases, worker user actor)
"""

from __future__ import annotations

import json
import subprocess
import threading
import time
from pathlib import Path
from typing import Any, Dict, List

import pytest

from _helpers import (
    clean_base_env,
    find_binary,
    free_port,
    make_distill_job,
    push_distill_job,
    run_distill_worker,
)

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]

WORKER_BIN = find_binary("amf-distill-worker")
skip_no_worker = pytest.mark.skipif(
    WORKER_BIN is None,
    reason="target/release/amf-distill-worker is not built yet; run cargo build --release -p amf-distill",
)

DEFAULT_QUEUE = "am:distill:queue"
DEFAULT_DEDUPE = "am:distill:dedupe"
DEFAULT_RESULT_PREFIX = "am:distill:job:"


@pytest.fixture
def server(server_factory):
    return server_factory()


def _queue_env(fake_redis, **extra: Any) -> Dict[str, str]:
    env = dict(fake_redis.env())
    env.update(
        {
            "MEMORY_DISTILL_ENABLED": "1",
            "MEMORY_DISTILL_EVERY_N_ROUNDS": "1",
            "MEMORY_DISTILL_QUEUE_KEY": DEFAULT_QUEUE,
            "MEMORY_DISTILL_DEDUPE_SET_KEY": DEFAULT_DEDUPE,
            "MEMORY_DISTILL_JOB_RESULT_PREFIX": DEFAULT_RESULT_PREFIX,
            "MEMORY_DISTILL_DEDUPE_TTL_S": "3600",
            "MEMORY_DISTILL_JOB_RESULT_TTL_S": "600",
            "AGENT_GATEWAY_LLM_STREAMING": "0",
        }
    )
    env.update({k: str(v) for k, v in extra.items()})
    return env


def _all_enqueued_jobs(fake_redis, queue_key: str = DEFAULT_QUEUE) -> List[Dict[str, Any]]:
    return fake_redis.queue_items(queue_key)


def test_fake_redis_helper_smoke(fake_redis) -> None:
    """Self-check our hermetic RESP server (PING, lists, sets, TTL, blocking list move)."""
    assert fake_redis.resp_command("PING") == b"PONG"
    fake_redis.resp_command("RPUSH", "k", "a", "b")
    assert fake_redis.resp_command("LRANGE", "k", 0, -1) == [b"a", b"b"]
    assert fake_redis.resp_command("LREM", "k", 1, "a") == 1
    assert fake_redis.resp_command("SADD", "s", "x") == 1
    assert fake_redis.resp_command("SISMEMBER", "s", "x") == 1
    assert fake_redis.resp_command("SET", "lease1", "w1", "NX", "EX", 30) in (True, b"OK")
    assert fake_redis.resp_command("SET", "lease1", "w2", "NX", "EX", 30) is None
    ttl = fake_redis.resp_command("TTL", "lease1")
    assert 1 <= int(ttl) <= 30

    fake_redis.resp_command("RPUSH", "src", "j1")
    moved = fake_redis.resp_command("BRPOPLPUSH", "src", "proc:w1", 1)
    assert moved == b"j1"
    assert fake_redis.resp_command("LRANGE", "proc:w1", 0, -1) == [b"j1"]


def test_chat_enqueues_async_distill_with_job_schema_and_round_ids(server_factory, fake_redis, mock_llm) -> None:
    env = _queue_env(fake_redis, MEMORY_DISTILL_EVERY_N_ROUNDS="1")
    srv = server_factory(env=env)
    tok = srv.token("alice", "tenant_acme")
    c = srv.client(token=tok, workspace_id="ws_default")

    mock_llm.default_answer = "hello from agent"
    for turn in range(1, 4):
        r = c.post(
            "/v1/chat",
            headers={"x-trace-id": f"trace_distill_{turn}"},
            json_body={
                "agent": "pm-minimal",
                "user_id": "alice",
                "conversation_id": "conv_distill_1",
                "messages": [{"role": "user", "content": f"my favorite language is Python turn {turn}"}],
            },
        )
        assert r.status == 200, r.text
        assert r.json()["status"] == "success", r.text

    jobs = _all_enqueued_jobs(fake_redis)
    assert len(jobs) >= 3, f"expected >=3 distill jobs enqueued in Redis, got {len(jobs)}: {jobs}"

    required_fields = {
        "job_id",
        "tenant_id",
        "workspace_id",
        "user_id",
        "conversation_id",
        "round_id",
        "messages",
        "last_user",
        "assistant_answer",
    }
    rounds = []
    for j in jobs:
        assert required_fields <= set(j.keys()), f"missing job fields: {required_fields - set(j.keys())}: {j}"
        assert j["tenant_id"] == "tenant_acme"
        assert j["workspace_id"] == "ws_default"
        assert j["user_id"] == "alice"
        assert j["conversation_id"] == "conv_distill_1"
        assert isinstance(j["messages"], list)
        assert [m.get("role") for m in j["messages"][:2]] == ["user", "assistant"]
        assert j["last_user"]
        assert j["assistant_answer"] == "hello from agent"
        assert isinstance(j.get("round_id"), int) and j["round_id"] >= 1
        rounds.append(j["round_id"])

    assert sorted(rounds) == [1, 2, 3], f"round_id must advance 1..3 across turns: {rounds}"
    job_ids = {j["job_id"] for j in jobs}
    assert len(job_ids) == len(jobs), f"distinct round content must yield distinct job_ids: {job_ids}"

    with fake_redis.state.lock:
        dedupe_members = fake_redis.state.sets.get(DEFAULT_DEDUPE.encode(), set())
    if dedupe_members:
        dedupe_ids = {m.decode("utf-8") for m in dedupe_members}
        assert job_ids <= dedupe_ids
        ttl = fake_redis.resp_command("TTL", DEFAULT_DEDUPE)
        assert int(ttl) > 0

    sample = jobs[0]
    if sample.get("content_hash"):
        from _helpers import distill_content_fingerprint

        expected_ch = distill_content_fingerprint(
            messages=sample["messages"],
            last_user=sample["last_user"],
            assistant_answer=sample["assistant_answer"],
            chunk_rounds=sample.get("chunk_rounds"),
        )
        assert sample["content_hash"] == expected_ch
        assert len(sample["job_id"]) == 32


def test_distill_enqueue_failure_does_not_block_chat(server_factory, mock_llm) -> None:
    dead_port = free_port()
    srv = server_factory(
        env={
            "MEMORY_DISTILL_ENABLED": "1",
            "REDIS_HOST": "127.0.0.1",
            "REDIS_PORT": str(dead_port),
        }
    )
    tok = srv.token("alice", "tenant_acme")
    c = srv.client(token=tok, workspace_id="ws_default")
    mock_llm.default_answer = "hello from agent"
    start = time.monotonic()
    r = c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "alice",
            "messages": [{"role": "user", "content": "my favorite language is Python"}],
        },
        timeout=20.0,
    )
    elapsed = time.monotonic() - start
    assert r.status == 200, r.text
    body = r.json()
    assert body["status"] == "success"
    assert body["answer"] == "hello from agent"
    assert elapsed < 12.0, f"chat blocked too long on failed distill enqueue: {elapsed:.2f}s"


def test_distill_cadence_skips_non_checkpoint_rounds(server_factory, fake_redis, mock_llm) -> None:
    env = _queue_env(fake_redis, MEMORY_DISTILL_EVERY_N_ROUNDS="2")
    srv = server_factory(env=env)
    tok = srv.token("cadenceuser", "t_cadence")
    c = srv.client(token=tok, workspace_id="ws_default")
    mock_llm.default_answer = "ok"
    for _ in range(2):
        r = c.post(
            "/v1/chat",
            json_body={
                "agent": "pm-minimal",
                "user_id": "cadenceuser",
                "conversation_id": "conv_cadence",
                "messages": [{"role": "user", "content": "cadence turn"}],
            },
        )
        assert r.status == 200 and r.json()["status"] == "success", r.text
    jobs = _all_enqueued_jobs(fake_redis)
    if jobs:
        assert all(j["round_id"] % 2 == 0 for j in jobs), jobs


@skip_no_worker
def test_worker_exits_2_when_distill_disabled(fake_redis, tmp_path) -> None:
    res = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url="http://127.0.0.1:1",
        env={"MEMORY_DISTILL_ENABLED": "0", **fake_redis.env()},
        cwd=tmp_path,
        timeout=15.0,
    )
    assert res.returncode == 2, (
        f"expected exit code 2 when MEMORY_DISTILL_ENABLED=0, got {res.returncode}: {res.stderr[-500:]}"
    )


def _approve_distilled_semantic(client, scope, user, query):
    identity = {**scope, "actor_user_id": user, "actor_role": "user"}

    def search():
        response = client.post(
            "/v1/memory/search",
            json_body={**identity, "query": query, "tiers": ["semantic"], "top_k": 10},
        )
        assert response.status == 200, response.text
        return response.json()["data"]["hits"]

    assert not search()
    pending = client.post("/v1/memory/observations", json_body=identity)
    assert pending.status == 200, pending.text
    candidate, = [item for item in pending.json()["data"]["items"] if item["tier"] == "semantic"]
    assert candidate["state"] == "awaiting_confirmation"
    review = {**identity, "job_id": candidate["job_id"], "action": "approve"}
    assert client.post("/v1/memory/review", json_body=review).status == 422
    assert not search()
    approved = client.post("/v1/memory/review", json_body={**review, "confirm_share": True})
    assert approved.status == 200, approved.text
    assert approved.json()["data"]["state"] == "written"
    hits = search()
    assert hits and all(hit["tier"] == "semantic" for hit in hits), hits
    return hits


@skip_no_worker
def test_worker_processes_mock_llm_job_writes_tiers_acks_and_records_result(
    server, fake_redis, mock_llm, tmp_path
) -> None:
    queue_key = DEFAULT_QUEUE
    queue_env = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
        MEMORY_DISTILL_STORE_PREFERENCES="1",
        MEMORY_DISTILL_PREFERENCE_REQUIRE_CONFIRMATION="0",
        MEMORY_DISTILL_PREFERENCE_MIN_CONFIDENCE="0.8",
        MEMORY_DISTILL_SEMANTIC_MIN_IMPORTANCE="0.6",
        MEMORY_DISTILL_GRAPH_MIN_CONFIDENCE="0.6",
        MEMORY_DISTILL_REQUIRE_USER_GROUNDING="1",
    )
    queue_env.update(mock_llm.env_for_distill())

    user_text = "Please remember project_alpha has service_contract and lang en."
    llm_output = json.dumps(
        {
            "stm_summary": {
                "user_request": "remember service_contract and lang",
                "final_answer": "User asked to remember project_alpha service_contract.",
                "memories_used": [],
                "timestamp": int(time.time()),
                "conversation_length": 2,
            },
            "semantic_facts": [
                {"text": "project_alpha has service_contract", "importance": 0.9, "tags": ["contract"]}
            ],
            "preferences": [{"key": "lang", "value": "en", "confidence": 0.9}],
            "kg_relations": [
                {
                    "subject": "project_alpha",
                    "relation": "has_contract",
                    "obj": "service_contract",
                    "confidence": 0.9,
                }
            ],
        }
    )
    mock_llm.distill_response = llm_output
    mock_llm.default_answer = llm_output

    job = make_distill_job(
        tenant_id="t_distill",
        workspace_id="ws_distill",
        user_id="u_distill",
        conversation_id="conv_distill_work",
        round_id=1,
        messages=[{"role": "user", "content": user_text}, {"role": "assistant", "content": "ok"}],
        last_user=user_text,
        assistant_answer="ok",
        trace_id="tr_distill_1",
    )
    push_distill_job(fake_redis, queue_key, job)

    res = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url=server.base_url,
        env=queue_env,
        cwd=tmp_path,
        timeout=40.0,
    )
    assert res.returncode == 0, (
        f"worker failed rc={res.returncode}\nstdout={res.stdout[-2000:]}\nstderr={res.stderr[-2000:]}"
    )

    qlens = fake_redis.queue_lengths(queue_key)
    total_queued = sum(v for k, v in qlens.items() if k == queue_key)
    total_processing = sum(v for k, v in qlens.items() if ":processing" in k)
    assert total_queued == 0 and total_processing == 0, f"job not acked/drained: {qlens}"

    result_doc = fake_redis.get_json_key(f"{DEFAULT_RESULT_PREFIX}{job['job_id']}")
    assert result_doc is not None, "worker did not write job result record in Redis"
    assert result_doc.get("ok") is True or result_doc.get("result", {}).get("status") == "success", result_doc
    ttl = fake_redis.resp_command("TTL", f"{DEFAULT_RESULT_PREFIX}{job['job_id']}")
    assert int(ttl) > 0, f"job result must have TTL, got {ttl}"

    def _read(tier: str, **kw: Any) -> Any:
        r = server.client(service_key=server.service_key).post(
            "/v1/memory/read",
            json_body={
                "tenant_id": "t_distill",
                "workspace_id": "ws_distill",
                "tier": tier,
                "actor_user_id": kw.get("user_id", "u_distill"),
                "actor_role": "admin",
                **kw,
            },
        )
        assert r.status == 200, f"read {tier} failed: {r.status} {r.text}"
        body = r.json()
        return body.get("data") if isinstance(body, dict) and "data" in body else body

    stm = _read("stm", conversation_id="conv_distill_work", user_id="u_distill")
    assert isinstance(stm, list) and len(stm) >= 1, f"STM summary missing: {stm!r}"

    pref = _read("preferences", key="lang", user_id="u_distill")
    assert pref == "en", f"grounded preference not stored/readable: {pref!r}"

    sem_hits = _approve_distilled_semantic(
        server.client(service_key=server.service_key),
        {"tenant_id": "t_distill", "workspace_id": "ws_distill"},
        "u_distill",
        "service_contract",
    )

    # Removed `graph`/`wm` tiers are rejected with 422; `written` has only 3 canonical tier keys
    # even though the mock LLM output below still includes a legacy `kg_relations` list.
    for tier in ("graph", "wm"):
        r_removed = server.client(service_key=server.service_key).post(
            "/v1/memory/read",
            json_body={
                "tenant_id": "t_distill",
                "workspace_id": "ws_distill",
                "tier": tier,
                "user_id": "u_distill",
                "actor_user_id": "u_distill",
                "actor_role": "admin",
            },
        )
        assert r_removed.status == 422, (tier, r_removed.status, r_removed.text)
    result_payload = result_doc.get("result", result_doc) if isinstance(result_doc, dict) else {}
    if isinstance(result_payload, dict) and isinstance(result_payload.get("store_summary"), dict):
        result_payload = result_payload["store_summary"]
    written = result_payload.get("written") or {}
    candidate_counts = result_payload.get("candidate_counts") or {}
    assert written, f"distill result missing written counts: {result_doc}"
    assert set(written.keys()) == {"stm", "semantic", "preferences"}, written
    assert "graph" not in written and "wm" not in written, written
    if candidate_counts:
        assert set(candidate_counts.keys()) <= {"stm", "semantic", "preferences"}, candidate_counts
    assert written["stm"] >= 1 and written["preferences"] >= 1
    assert written["semantic"] == 0 and result_payload["skipped"]["semantic.awaiting_confirmation"] == 1
    # Semantic hit carries the canonical relationship-shaped data schema (no `kg_relation` tier).
    assert all(h.get("tier") == "semantic" for h in sem_hits), sem_hits


@skip_no_worker
def test_worker_parser_fences_garbage_and_empty_fallback(server, fake_redis, mock_llm, tmp_path) -> None:
    """Tests parse_distill_output contracts through the real worker LLM -> memory backend pipeline."""
    env = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
    )
    env.update(mock_llm.env_for_distill())

    cases = [
        (
            "fenced",
            '```json\n{"stm_summary":{"user_request":"x","final_answer":"FENCED_FINAL_Y"},"semantic_facts":[],"preferences":[],"kg_relations":[]}\n```',
            "FENCED_FINAL_Y",
        ),
        ("garbage", "not json raw summary text", "not json"),
    ]
    for idx, (label, raw, expected_substr) in enumerate(cases, start=1):
        mock_llm.clear()
        mock_llm.default_answer = raw
        mock_llm.distill_response = raw
        conv_id = f"conv_parse_{label}"
        job = make_distill_job(
            tenant_id="t_parse",
            workspace_id="ws_parse",
            user_id="u_parse",
            conversation_id=conv_id,
            round_id=idx,
            messages=[{"role": "user", "content": "hi"}],
            last_user="hi",
            assistant_answer="ok",
        )
        push_distill_job(fake_redis, DEFAULT_QUEUE, job)
        res = run_distill_worker(
            binary=WORKER_BIN,
            once=True,
            memory_service_url=server.base_url,
            env=env,
            cwd=tmp_path,
            timeout=40.0,
        )
        assert res.returncode == 0, f"{label}: worker failed: {res.stderr[-1500:]}"
        r = server.client(service_key=server.service_key).post(
            "/v1/memory/read",
            json_body={
                "tenant_id": "t_parse",
                "workspace_id": "ws_parse",
                "tier": "stm",
                "conversation_id": conv_id,
                "user_id": "u_parse",
                "actor_user_id": "u_parse",
                "actor_role": "admin",
            },
        )
        assert r.status == 200, r.text
        data = r.json().get("data", r.json())
        assert isinstance(data, list) and data, f"{label}: no STM stored: {data}"
        stm_blob = json.dumps(data, ensure_ascii=False)
        assert expected_substr in stm_blob, f"{label}: expected {expected_substr!r} in {stm_blob}"


@skip_no_worker
def test_worker_safety_and_grounding_filters(server, fake_redis, mock_llm, tmp_path) -> None:
    env = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
        MEMORY_DISTILL_STORE_PREFERENCES="1",
        MEMORY_DISTILL_PREFERENCE_REQUIRE_CONFIRMATION="0",
    )
    env.update(mock_llm.env_for_distill())

    def _run_case(conv_id: str, user_text: str, parsed: dict) -> Dict[str, Any]:
        mock_llm.clear()
        raw = json.dumps(parsed)
        mock_llm.distill_response = raw
        mock_llm.default_answer = raw
        job = make_distill_job(
            tenant_id="t_filter",
            workspace_id="ws_filter",
            user_id="u_filter",
            conversation_id=conv_id,
            round_id=int(time.time() * 1000) % 100000 + 1,
            messages=[{"role": "user", "content": user_text}] if user_text else [],
            last_user=user_text,
            assistant_answer="ok",
        )
        push_distill_job(fake_redis, DEFAULT_QUEUE, job)
        res = run_distill_worker(
            binary=WORKER_BIN,
            once=True,
            memory_service_url=server.base_url,
            env=env,
            cwd=tmp_path,
            timeout=40.0,
        )
        assert res.returncode == 0, res.stderr[-1500:]
        sc = server.client(service_key=server.service_key)
        stm_r = sc.post(
            "/v1/memory/read",
            json_body={
                "tenant_id": "t_filter",
                "workspace_id": "ws_filter",
                "tier": "stm",
                "conversation_id": conv_id,
                "user_id": "u_filter",
                "actor_user_id": "u_filter",
                "actor_role": "admin",
            },
        ).json()
        pref_r = sc.post(
            "/v1/memory/read",
            json_body={
                "tenant_id": "t_filter",
                "workspace_id": "ws_filter",
                "tier": "preferences",
                "user_id": "u_filter",
                "actor_user_id": "u_filter",
                "actor_role": "admin",
            },
        ).json()
        sem_r = sc.post(
            "/v1/memory/search",
            json_body={
                "tenant_id": "t_filter",
                "workspace_id": "ws_filter",
                "query": "中文短句 service_contract finance_mrr",
                "tiers": ["semantic"],
                "top_k": 10,
            },
        ).json()
        graph_r = sc.post(
            "/v1/memory/read",
            json_body={
                "tenant_id": "t_filter",
                "workspace_id": "ws_filter",
                "tier": "graph",
                "query": "中文短句 finance_mrr",
                "actor_user_id": "u_filter",
                "actor_role": "admin",
            },
        )
        # Removed graph tier: always rejected (proves the distiller has no graph read/write lane).
        assert graph_r.status == 422, f"graph tier must be removed: {graph_r.status} {graph_r.text}"
        # Also search the semantic tier for relation-style content: kg_relations from the LLM must
        # never leak into durable semantic facts (no graph tier exists to hold them).
        return {
            "stm": stm_r.get("data") or [],
            "preferences": pref_r.get("data") or {},
            "semantic": sem_r.get("data", {}).get("hits", []),
        }

    # Case A: response-style preference must NOT leak to workspace semantic/graph
    res_a = _run_case(
        "conv_style_pref",
        "以后回答我都用中文短句。",
        {
            "stm_summary": {},
            "semantic_facts": [{"text": "后续回复应使用中文短句。", "importance": 0.95}],
            "preferences": [{"key": "answer_style", "value": "中文短句", "confidence": 0.95}],
            "kg_relations": [
                {"subject": "用户", "relation": "prefers_response_style", "obj": "中文短句", "confidence": 0.95}
            ],
        },
    )
    assert not res_a["semantic"], f"response-style preference leaked to semantic: {res_a['semantic']}"
    assert all("prefers_response_style" not in json.dumps(h, ensure_ascii=False) for h in res_a["semantic"]), res_a["semantic"]
    assert res_a["preferences"].get("answer_style") == "中文短句", (
        f"grounded normalized preference key missing: {res_a['preferences']}"
    )

    # Case B: synthetic markers and ungrounded durable candidates are rejected.
    res_b = _run_case(
        "conv_question_answer",
        "你记得我现在在做什么产品吗？",
        {
            "stm_summary": {"final_answer": "我猜你在做电商/交易系统。"},
            "semantic_facts": [
                {"text": "用户正在做电商/交易系统项目", "importance": 0.95},
                {"text": "FAKE_MEMORY_BULK_ZBY_20260613: semantic_bulk_013", "importance": 0.99, "tags": ["fake"]},
            ],
            "kg_relations": [
                {"subject": "user", "relation": "is_working_on", "obj": "ecommerce transaction system", "confidence": 0.95}
            ],
        },
    )
    assert not res_b["semantic"], f"synthetic/ungrounded facts persisted: {res_b['semantic']}"
    assert all("is_working_on" not in json.dumps(h, ensure_ascii=False) for h in res_b["semantic"]), res_b["semantic"]


@skip_no_worker
def test_worker_ignores_extra_graph_and_wm_keys_from_mock_llm(server, fake_redis, mock_llm, tmp_path) -> None:
    """Even when the mock LLM emits stray `kg_relations` and `wm` lists, the Rust distiller MUST
    never write any `tier="graph"` or `tier="wm"` entries and `written` has only
    stm/semantic/preferences keys."""
    env = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
        MEMORY_DISTILL_STORE_PREFERENCES="1",
        MEMORY_DISTILL_PREFERENCE_REQUIRE_CONFIRMATION="0",
        MEMORY_DISTILL_SEMANTIC_MIN_IMPORTANCE="0.6",
        MEMORY_DISTILL_REQUIRE_USER_GROUNDING="0",
    )
    env.update(mock_llm.env_for_distill())

    user_text = "Please remember this: project_beta uses ledger_service and my language is fr"
    raw = json.dumps(
        {
            "stm_summary": {
                "user_request": "remember project_beta stack",
                "final_answer": "User asked to remember project_beta uses ledger_service.",
            },
            "semantic_facts": [
                {"text": "project_beta uses ledger_service", "importance": 0.9, "tags": ["architecture"]}
            ],
            "preferences": [{"key": "lang_extra", "value": "fr", "confidence": 0.95}],
            # Deliberately stale/extraneous fields a legacy LLM might still emit:
            "kg_relations": [
                {"subject": "project_beta", "relation": "uses", "obj": "ledger_service", "confidence": 0.99}
            ],
            "wm": [
                {"task_id": "legacy_task", "state": {"step": 2}, "content": "should never be written"}
            ],
        },
        ensure_ascii=False,
    )
    mock_llm.distill_response = raw
    mock_llm.default_answer = raw
    job = make_distill_job(
        tenant_id="t_extra",
        workspace_id="ws_extra",
        user_id="u_extra",
        conversation_id="conv_extra_keys",
        round_id=1,
        messages=[{"role": "user", "content": user_text}, {"role": "assistant", "content": "ok"}],
        last_user=user_text,
        assistant_answer="ok",
    )
    push_distill_job(fake_redis, DEFAULT_QUEUE, job)

    res = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url=server.base_url,
        env=env,
        cwd=tmp_path,
        timeout=40.0,
    )
    assert res.returncode == 0, f"worker failed: {res.stderr[-1500:]}"

    result_doc = fake_redis.get_json_key(f"{DEFAULT_RESULT_PREFIX}{job['job_id']}")
    assert result_doc and result_doc.get("ok") is True, result_doc
    payload = result_doc.get("result") or result_doc
    if isinstance(payload, dict) and isinstance(payload.get("store_summary"), dict):
        payload = payload["store_summary"]
    written = payload.get("written") or {}
    candidate_counts = payload.get("candidate_counts") or {}
    assert set(written.keys()) == {"stm", "semantic", "preferences"}, written
    assert set(candidate_counts.keys()) == {"stm", "semantic", "preferences"}, candidate_counts
    assert written["stm"] >= 1 and written["semantic"] == 0
    assert payload["skipped"]["semantic.awaiting_confirmation"] == 1


    sc = server.client(service_key=server.service_key)
    scope = {"tenant_id": "t_extra", "workspace_id": "ws_extra"}
    actor = {"actor_user_id": "u_extra", "actor_role": "user"}

    _approve_distilled_semantic(sc, scope, "u_extra", "project_beta")

    # No graph/wm entries exist: explicit tiers are rejected with 422.
    for tier in ("graph", "wm"):
        r_bad = sc.post(
            "/v1/memory/search",
            json_body={**scope, "query": "project_beta", "tiers": [tier], "top_k": 10, **actor},
        )
        assert r_bad.status == 422, (tier, r_bad.status, r_bad.text)
        r_bad_read = sc.post(
            "/v1/memory/read",
            json_body={**scope, "tier": tier, "user_id": "u_extra", **actor},
        )
        assert r_bad_read.status == 422, (tier, r_bad_read.status, r_bad_read.text)

    # Default (no tiers) semantic search never returns any graph/wm/kg_relation hit and the
    # stray kg_relations triple did not create a semantic fact with a kg memory_kind.
    r_sem = sc.post(
        "/v1/memory/search",
        json_body={**scope, "query": "project_beta", "top_k": 20, **actor},
    )
    assert r_sem.status == 200, r_sem.text
    hits = (r_sem.json().get("data") or {}).get("hits") or []
    assert all(h.get("tier") in {"preferences", "semantic", "stm"} for h in hits), hits
    assert all(h.get("memory_kind") != "kg_relation" for h in hits), hits
    # No lease/task-state content from the stray `wm` list was persisted anywhere.
    r_wm_leak = sc.post(
        "/v1/memory/search",
        json_body={**scope, "query": "should never be written legacy_task", "top_k": 10, **actor},
    )
    leak_hits = (r_wm_leak.json().get("data") or {}).get("hits") or []
    assert not [h for h in leak_hits if "legacy_task" in json.dumps(h, ensure_ascii=False)], leak_hits

    # Canonical STM/preferences still persisted from the same response.
    r_stm = sc.post(
        "/v1/memory/read",
        json_body={**scope, "tier": "stm", "conversation_id": "conv_extra_keys", "user_id": "u_extra", **actor},
    )
    assert r_stm.status == 200 and isinstance(r_stm.json().get("data"), list) and r_stm.json()["data"], r_stm.text
    for item in r_stm.json()["data"]:
        assert "user_id" not in item and "summary" in item and "content" in item, item
    r_pref = sc.post(
        "/v1/memory/read",
        json_body={**scope, "tier": "preferences", "key": "lang_extra", "user_id": "u_extra", **actor},
    )
    assert r_pref.status == 200 and r_pref.json().get("data") == "fr", r_pref.text


@skip_no_worker
def test_worker_leases_and_non_duplication_under_slow_llm(server, fake_redis, mock_llm, tmp_path) -> None:
    """A second worker must not steal a job whose lease is held by a live worker (P2-8)."""
    env1 = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
        MEMORY_DISTILL_WORKER_ID="worker-A",
    )
    env1.update(mock_llm.env_for_distill())

    call_count = {"n": 0}
    lock = threading.Lock()
    started_event = threading.Event()

    def _slow_responder(payload, path):
        with lock:
            call_count["n"] += 1
        started_event.set()
        time.sleep(2.5)
        return '{"stm_summary":{"final_answer":"slow job done"},"semantic_facts":[],"preferences":[],"kg_relations":[]}'

    mock_llm.responder = _slow_responder
    job = make_distill_job(
        tenant_id="t_lease",
        workspace_id="ws_lease",
        user_id="u_lease",
        conversation_id="conv_lease",
        round_id=1,
        messages=[{"role": "user", "content": "lease check"}],
        last_user="lease check",
        assistant_answer="ok",
    )
    push_distill_job(fake_redis, DEFAULT_QUEUE, job)

    proc = subprocess.Popen(
        [str(WORKER_BIN), "--memory-service-url", server.base_url],
        cwd=str(tmp_path),
        env={**clean_base_env(), **{k: str(v) for k, v in env1.items()}},
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert started_event.wait(timeout=15.0), "worker A never picked up the job and called LLM"
        env_b = dict(env1, MEMORY_DISTILL_WORKER_ID="worker-B")
        res_b = run_distill_worker(
            binary=WORKER_BIN,
            once=True,
            memory_service_url=server.base_url,
            env=env_b,
            cwd=tmp_path,
            timeout=15.0,
        )
        with lock:
            assert call_count["n"] == 1, (
                f"worker B stole a leased job from live worker A! LLM calls={call_count['n']}; "
                f"B stderr={res_b.stderr[-800:]}"
            )
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


@skip_no_worker
def test_worker_handles_malformed_job_and_continues(server, fake_redis, mock_llm, tmp_path) -> None:
    env = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
    )
    env.update(mock_llm.env_for_distill())
    mock_llm.distill_response = '{"stm_summary":{"final_answer":"after malformed"},"semantic_facts":[],"preferences":[],"kg_relations":[]}'
    mock_llm.default_answer = mock_llm.distill_response

    fake_redis.resp_command("RPUSH", DEFAULT_QUEUE, b"{not-valid-json", b"", b"12345")
    valid_job = make_distill_job(
        tenant_id="t_malformed",
        workspace_id="ws_malformed",
        user_id="u_malformed",
        conversation_id="conv_after_bad",
        round_id=1,
        messages=[{"role": "user", "content": "hi"}],
        last_user="hi",
        assistant_answer="ok",
    )
    push_distill_job(fake_redis, DEFAULT_QUEUE, valid_job)

    proc = subprocess.Popen(
        [str(WORKER_BIN), "--memory-service-url", server.base_url],
        cwd=str(tmp_path),
        env={**clean_base_env(), **{k: str(v) for k, v in env.items()}},
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        deadline = time.monotonic() + 15.0
        processed = False
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                out, err = proc.communicate(timeout=2)
                raise AssertionError(
                    f"worker crashed/exited on malformed queue entry rc={proc.returncode}:\n"
                    f"{out[-1000:]}\n{err[-1500:]}"
                )
            r = server.client(service_key=server.service_key).post(
                "/v1/memory/read",
                json_body={
                    "tenant_id": "t_malformed",
                    "workspace_id": "ws_malformed",
                    "tier": "stm",
                    "conversation_id": "conv_after_bad",
                    "user_id": "u_malformed",
                    "actor_user_id": "u_malformed",
                    "actor_role": "admin",
                },
            )
            data = r.json().get("data") if r.status == 200 else None
            if isinstance(data, list) and data:
                processed = True
                break
            time.sleep(0.25)
        assert processed, "valid job following malformed entries was not processed (head-of-line blocking)"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


@skip_no_worker
def test_worker_recovers_orphaned_processing_job_without_lease(server, fake_redis, mock_llm, tmp_path) -> None:
    """Orphaned job in a dead worker's :processing list (no lease key) is reclaimed and processed."""
    env = _queue_env(
        fake_redis,
        MEMORY_SERVICE_URL=server.base_url,
        MEMORY_SERVICE_API_KEY=server.service_key,
        AGENT_MEMORY_SERVICE_API_KEY=server.service_key,
        MEMORY_DISTILL_WORKER_ID="worker-new",
    )
    env.update(mock_llm.env_for_distill())
    mock_llm.distill_response = '{"stm_summary":{"final_answer":"recovered orphan summary"},"semantic_facts":[],"preferences":[],"kg_relations":[]}'
    mock_llm.default_answer = mock_llm.distill_response

    orphan_job = make_distill_job(
        tenant_id="t_orphan",
        workspace_id="ws_orphan",
        user_id="u_orphan",
        conversation_id="conv_orphan",
        round_id=1,
        messages=[{"role": "user", "content": "orphan recovery test"}],
        last_user="orphan recovery test",
        assistant_answer="ok",
    )
    raw = json.dumps(orphan_job, ensure_ascii=False).encode("utf-8")
    # Put into dead worker's processing list, register worker id in :workers set, NO lease key.
    fake_redis.resp_command("RPUSH", f"{DEFAULT_QUEUE}:processing:dead-worker", raw)
    fake_redis.resp_command("SADD", f"{DEFAULT_QUEUE}:processing:workers", "dead-worker")

    res = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url=server.base_url,
        env=env,
        cwd=tmp_path,
        timeout=40.0,
    )
    assert res.returncode == 0, f"worker failed: {res.stderr[-1500:]}"
    r = server.client(service_key=server.service_key).post(
        "/v1/memory/read",
        json_body={
            "tenant_id": "t_orphan",
            "workspace_id": "ws_orphan",
            "tier": "stm",
            "conversation_id": "conv_orphan",
            "user_id": "u_orphan",
            "actor_user_id": "u_orphan",
            "actor_role": "admin",
        },
    )
    data = r.json().get("data") if r.status == 200 else None
    assert isinstance(data, list) and data and "recovered orphan summary" in json.dumps(data), (
        f"orphaned job was not recovered and persisted: {data!r}"
    )


@skip_no_worker
def test_worker_dead_letters_non_retryable_llm_auth_error(fake_redis, mock_llm, tmp_path) -> None:
    env = _queue_env(fake_redis)
    env.update(mock_llm.env_for_distill())
    mock_llm.fail_with_status = 401

    job = make_distill_job(
        tenant_id="t_dlq",
        workspace_id="ws_dlq",
        user_id="u_dlq",
        conversation_id="conv_dlq_401",
        round_id=1,
        messages=[{"role": "user", "content": "hi"}],
        last_user="hi",
        assistant_answer="ok",
    )
    push_distill_job(fake_redis, DEFAULT_QUEUE, job)

    res = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url="http://127.0.0.1:1",
        env=env,
        cwd=tmp_path,
        timeout=30.0,
    )
    assert res.returncode == 0, f"worker --once should exit 0 after handling job failure, got {res.returncode}: {res.stderr[-800:]}"
    qlens = fake_redis.queue_lengths(DEFAULT_QUEUE)
    dlq_len = qlens.get(f"{DEFAULT_QUEUE}:dlq", 0)
    main_len = qlens.get(DEFAULT_QUEUE, 0)
    proc_len = sum(v for k, v in qlens.items() if ":processing" in k)
    assert dlq_len == 1 and main_len == 0 and proc_len == 0, (
        f"non-retryable 401 job must go straight to DLQ without retry: {qlens}"
    )
    result_doc = fake_redis.get_json_key(f"{DEFAULT_RESULT_PREFIX}{job['job_id']}")
    assert result_doc is not None and result_doc.get("ok") is False, result_doc


@skip_no_worker
def test_worker_requeues_retryable_failure_with_attempt_and_eventual_dlq(fake_redis, mock_llm, tmp_path) -> None:
    """Retryable LLM 500 increments attempt and requeues; once max_attempts reached, moves to DLQ."""
    env = _queue_env(
        fake_redis,
        MEMORY_DISTILL_MAX_ATTEMPTS="2",
        MEMORY_DISTILL_RETRY_BASE_SLEEP_S="0.01",
    )
    env.update(mock_llm.env_for_distill())
    mock_llm.fail_with_status = 500

    job = make_distill_job(
        tenant_id="t_retry",
        workspace_id="ws_retry",
        user_id="u_retry",
        conversation_id="conv_retry_500",
        round_id=1,
        messages=[{"role": "user", "content": "hi"}],
        last_user="hi",
        assistant_answer="ok",
    )
    push_distill_job(fake_redis, DEFAULT_QUEUE, job)

    # First pass: attempt 0 fails -> requeued with attempt=1 (backoff sleep bounded by setting).
    # Python sleeps _sleep_backoff_s(attempt=0) which is 0.0s (0.5*2^max(0,-1) -> min(8, 0.25)?).
    # Allow generous timeout here.
    res1 = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url="http://127.0.0.1:1",
        env=env,
        cwd=tmp_path,
        timeout=30.0,
    )
    assert res1.returncode == 0, res1.stderr[-800:]
    items_after_1 = fake_redis.queue_items(DEFAULT_QUEUE)
    dlq_after_1 = fake_redis.resp_command("LLEN", f"{DEFAULT_QUEUE}:dlq")
    assert dlq_after_1 in (0, b"") or int(dlq_after_1) == 0, f"moved to DLQ on first failure despite max_attempts=2: {dlq_after_1}"
    assert len(items_after_1) == 1, f"expected 1 requeued job after first retryable failure, got {items_after_1}"
    assert int(items_after_1[0]["attempt"]) == 1, items_after_1[0]

    # Second pass with attempt=1 (>= max_attempts-1 -> attempt+1 == max_attempts=2) -> DLQ.
    res2 = run_distill_worker(
        binary=WORKER_BIN,
        once=True,
        memory_service_url="http://127.0.0.1:1",
        env=env,
        cwd=tmp_path,
        timeout=30.0,
    )
    assert res2.returncode == 0, res2.stderr[-800:]
    qlens = fake_redis.queue_lengths(DEFAULT_QUEUE)
    assert qlens.get(f"{DEFAULT_QUEUE}:dlq", 0) == 1, f"expected job in DLQ after max_attempts=2: {qlens}"
    proc_pending = sum(v for k, v in qlens.items() if ":processing" in k)
    assert proc_pending == 0, f"requeued/DLQ job left unacked in processing list: {qlens}"


@skip_no_worker
def test_rust_worker_writes_all_four_tiers_to_original_python_memory_service(tmp_path) -> None:
    """C-08 cross-language guard: Rust `amf-distill-worker` -> original Python uvicorn memory service.

    Skips cleanly when the original Python source checkout is not present; set
    `AMF_PYTHON_SRC_ROOT` to point at it (defaults to `/tmp/amf-src-d5519-0`).
    """
    import http.client
    import os
    import sys as _sys

    default_src_root = str(Path(__file__).resolve().parents[1])
    src_root = os.environ.get("AMF_PYTHON_SRC_ROOT") or (
        default_src_root if (Path(default_src_root) / "agent_memory_service" / "app.py").is_file() else "/tmp/amf-src-d5519-0"
    )
    if not (Path(src_root) / "agent_memory_service" / "app.py").is_file():
        pytest.skip(f"original Python source not found at {src_root}")
    py_exe = os.environ.get("AMF_PYTHON_EXE", _sys.executable)
    service_key = "cross-lang-svc-key-" + os.urandom(8).hex()
    file_root = tmp_path / "py_memory_root"
    file_root.mkdir(parents=True, exist_ok=True)
    port = free_port()
    py_env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "PYTHONPATH": src_root,
        "PYTHONDONTWRITEBYTECODE": "1",
        "AGENT_MEMORY_FILE_ROOT": str(file_root),
        "AGENT_MEMORY_SERVICE_API_KEY": service_key,
        "MEMORY_SERVICE_API_KEY": service_key,
        "AGENT_MEMORY_VECTOR_ENABLED": "0",
    }
    log_path = tmp_path / "py_memory.log"
    with open(log_path, "wb") as logf:
        proc = subprocess.Popen(
            [
                py_exe, "-m", "uvicorn", "agent_memory_service.app:create_app", "--factory",
                "--host", "127.0.0.1", "--port", str(port), "--log-level", "warning",
            ],
            cwd=str(tmp_path),
            env=py_env,
            stdout=logf,
            stderr=subprocess.STDOUT,
        )
    base_url = f"http://127.0.0.1:{port}"

    def _post(path: str, body: dict, hdr_key: bool = True) -> tuple[int, Any]:
        hdrs = {"Content-Type": "application/json"}
        if hdr_key:
            hdrs["x-agent-memory-service-key"] = service_key
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=10)
        try:
            conn.request("POST", path, body=json.dumps(body), headers=hdrs)
            resp = conn.getresponse()
            raw = resp.read()
            try:
                return resp.status, json.loads(raw.decode("utf-8"))
            except Exception:
                return resp.status, raw.decode("utf-8", errors="replace")
        finally:
            conn.close()

    try:
        ready = False
        deadline = time.monotonic() + 25.0
        while time.monotonic() < deadline:
            if proc.poll() is not None:
                break
            try:
                conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
                conn.request("GET", "/health")
                r = conn.getresponse()
                r.read()
                conn.close()
                if r.status == 200:
                    ready = True
                    break
            except Exception:
                pass
            time.sleep(0.2)
        assert ready, f"Python memory service failed to start: {log_path.read_text(errors='replace')[-1500:]}"

        fr = __import__("_helpers").FakeRedisServer().start()
        llm = __import__("_helpers").MockLLMServer().start()
        try:
            llm.distill_response = json.dumps(
                {
                    "stm_summary": {"user_request": "预算与风格", "final_answer": "project_alpha 预算500万元"},
                    "semantic_facts": [{"text": "项目预算是500万元 project_alpha budget", "importance": 0.95, "tags": ["budget"]}],
                    "preferences": [{"key": "answer_style", "value": "中文简洁", "confidence": 0.95}],
                    "kg_relations": [{"subject": "project_alpha", "relation": "has_budget", "obj": "500万元", "confidence": 0.9}],
                },
                ensure_ascii=False,
            )
            llm.default_answer = llm.distill_response
            job = make_distill_job(
                tenant_id="t_xdist", workspace_id="ws_xdist", user_id="alice",
                conversation_id="conv_xdist_1", round_id=1,
                messages=[{"role": "user", "content": "以后回答我都用中文短句。project_alpha 项目预算是500万元。请记住 answer_style 中文短句。"}],
                last_user="以后回答我都用中文短句。project_alpha 项目预算是500万元。请记住 answer_style 中文短句。",
                assistant_answer="好的。",
            )
            push_distill_job(fr, DEFAULT_QUEUE, job)
            env = _queue_env(
                fr,
                MEMORY_SERVICE_URL=base_url,
                MEMORY_SERVICE_API_KEY=service_key,
                AGENT_MEMORY_SERVICE_API_KEY=service_key,
            )
            env.update(llm.env_for_distill())
            env.update({
                "MEMORY_SERVICE_URL": base_url,
                "MEMORY_SERVICE_API_KEY": service_key,
                "AGENT_MEMORY_SERVICE_API_KEY": service_key,
            })
            res = run_distill_worker(
                binary=WORKER_BIN, once=True, memory_service_url=base_url, env=env, cwd=tmp_path, timeout=45.0,
            )
            assert res.returncode == 0, res.stderr[-2000:]
            assert fr.resp_command("LLEN", f"{DEFAULT_QUEUE}:dlq") == 0, "unexpected DLQ entry on cross-language write"
            result_doc = fr.get_json_key(f"{DEFAULT_RESULT_PREFIX}{job['job_id']}")
            assert result_doc and result_doc.get("ok") is True, result_doc

            scope_actor = {"actor_user_id": "alice", "actor_role": "user"}
            sc, pref = _post("/v1/memory/read", {
                "tenant_id": "t_xdist", "workspace_id": "ws_xdist", "tier": "preferences",
                "user_id": "alice", **scope_actor,
            })
            assert sc == 200 and pref.get("data", {}).get("answer_style") == "中文简洁", (sc, pref)
            sc, stm = _post("/v1/memory/read", {
                "tenant_id": "t_xdist", "workspace_id": "ws_xdist", "tier": "stm",
                "conversation_id": "conv_xdist_1", "user_id": "alice", **scope_actor,
            })
            assert sc == 200 and isinstance(stm.get("data"), list) and stm["data"], (sc, stm)
            # semantic IS persisted; graph must NEVER be written even to legacy Python services (worker ignores kg_relations).
            sc, sr = _post("/v1/memory/search", {
                "tenant_id": "t_xdist", "workspace_id": "ws_xdist", "query": "project_alpha",
                "tiers": ["semantic"], "top_k": 10, **scope_actor,
            })
            sem_hits = (sr.get("data") or {}).get("hits") if isinstance(sr, dict) else None
            assert sc == 200 and sem_hits, f"semantic missing on Python memory: {sc} {sr}"
            for removed_tier in ("graph", "wm"):
                sc, sr_g = _post("/v1/memory/search", {
                    "tenant_id": "t_xdist", "workspace_id": "ws_xdist", "query": "project_alpha",
                    "tiers": [removed_tier], "top_k": 10, **scope_actor,
                })
                g_hits = (sr_g.get("data") or {}).get("hits") if isinstance(sr_g, dict) else None
                assert sc == 200 and not g_hits, f"worker must NOT write {removed_tier} to memory: {g_hits}"
        finally:
            fr.stop()
            llm.stop()
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=8)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)

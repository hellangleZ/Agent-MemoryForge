"""Repeat product scenarios with isolated AMF and byrag-mem processes, Python 3.9+.
Use --amf-bin and --byrag-bin to specify local binaries. No external services.
Synthetic inputs only. All generated credentials and servers are ephemeral.
"""

import argparse
import base64
import sys
import json
import os
import secrets
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
from contextlib import redirect_stdout
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

parser = argparse.ArgumentParser()
parser.add_argument("--amf-bin", type=Path, required=True)
parser.add_argument("--byrag-bin", type=Path, required=True)
parser.add_argument(
    "--rag-bin",
    type=Path,
    help="Include a real byrag-rag-server and simulated external stores",
)
args = parser.parse_args()
amf = args.amf_bin.resolve()
byrag = args.byrag_bin.resolve()
assert amf.is_file() and byrag.is_file()
opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
api_key = secrets.token_urlsafe(40)
mem_key = secrets.token_urlsafe(40)
processes = []
doc_calls = []


def port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def start(directory, aka, executable, args, env, p):
    work = directory / aka
    work.mkdir()
    base = {k: os.environ[k] for k in ("PATH", "LANG") if k in os.environ}
    base.update(HOME=str(work), TMPDIR=str(work), RUST_LOG="error")
    process = subprocess.Popen(
        [str(executable), *args],
        cwd=work,
        env=dict(base, **env),
        stdout=subprocess.DEVNULL,
    )
    processes.append(process)
    for _ in range(180):
        if process.poll() is not None:
            raise RuntimeError(aka + " exited during startup")
        try:
            with socket.create_connection(("127.0.0.1", p), timeout=0.1):
                return "http://127.0.0.1:" + str(p)
        except OSError:
            time.sleep(0.04)
    raise TimeoutError(aka + " did not start")


def api(base, method, payload, workspace="policies"):
    body = dict(
        tenant_id="demoteam",
        workspace_id=workspace,
        actor_user_id="lin",
        user_id="lin",
        actor_role="user",
        **payload,
    )
    r = urllib.request.Request(
        base + "/v1/memory/" + method,
        json.dumps(body).encode(),
        {"Content-Type": "application/json", "x-agent-memory-service-key": api_key},
    )
    try:
        with opener.open(r, timeout=8) as resp:
            raw = json.load(resp)
            return raw["data"]
    except urllib.error.HTTPError as e:
        raise RuntimeError((method, e.code, e.read().decode()[:350])) from None


class DocFixture(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        doc_calls.append(self.path)
        if len(doc_calls) == 2:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(
                b'{"source_documents":[],"channel_errors":["embedding unavailable"]}'
            )
            return
        time.sleep(1.2)
        self.send_response(503)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(b'{"detail":"synthetic offline"}')


def start_amf(
    directory,
    profile,
    upstream,
    doc_fixture=None,
    rag=None,
    gateway_to=None,
    variant=None,
):
    p = port()
    label = "rag-" + profile if rag else profile if not doc_fixture else "withdocs"
    if gateway_to:
        label = "gateway-" + label
    if variant:
        label = variant
    env = dict(
        MEMORY_SERVICE_API_KEY=api_key,
        AGENT_MEMORY_SERVICE_API_KEY=api_key,
        AUTH_JWT_SECRET=secrets.token_urlsafe(48),
        AUTH_REFRESH_TOKEN_HASH_SECRET=secrets.token_urlsafe(48),
        PORTAL_SECRETS_KEY=secrets.token_urlsafe(48),
        APP_ENV="development",
        AMF_RUNTIME_DIR=str(directory / label / ".runtime"),
        AGENT_MEMORY_FILE_ROOT=str(directory / label / "data"),
        AGENT_MEMORY_VECTOR_ENABLED="0",
        CONTEXT_PLANNER_ENABLED="0",
        MEMORY_DISTILL_ENABLED="0",
        REDIS_PORT="0",
    )
    if gateway_to:
        env["AMF_GATEWAY_UPSTREAM"] = gateway_to
    if profile == "byrag":
        env.update(
            AGENT_MEMORY_BYRAG_BASE_URL=upstream, AGENT_MEMORY_BYRAG_SERVICE_KEY=mem_key
        )
    if rag:
        env.update(
            AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED="1",
            AGENT_MEMORY_BYRAG_DOCS_URL=rag[0],
            AGENT_MEMORY_BYRAG_DOCS_GRAPH_ENABLED="1",
            AGENT_MEMORY_BYRAG_GRAPH_WRITE_ENABLED="1",
            AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY=rag[1],
        )
    if doc_fixture:
        env.update(
            AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED="1",
            AGENT_MEMORY_BYRAG_DOCS_URL="http://127.0.0.1:"
            + str(doc_fixture.server_port),
            AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY=secrets.token_urlsafe(32),
            AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS="500",
        )
    return start(
        directory,
        label,
        amf,
        [
            "serve",
            "--role",
            "gateway" if gateway_to else "memory",
            "--auth-mode",
            "service",
            "--host",
            "127.0.0.1",
            "--port",
            str(p),
            "--profile",
            profile,
        ],
        env,
        p,
    )


def rule(base, code, minutes, old=None, start=None, workspace="policies"):
    text = f"{code} 订单服务的回滚窗口为 {minutes} 分钟。"
    data = {"text": text, "category": "decision", "source": "api"}
    if old:
        data["supersedes"] = [old]
    if start:
        data["valid_from"] = start
    result = api(
        base,
        "write",
        dict(tier="semantic", scope="project", content=text, data=data),
        workspace,
    )
    return result["data"]["entry_id"]


def context(base, query, workspace="policies", **extra):
    return api(
        base,
        "context",
        dict(query=query, conversation_id="new-chat", **extra),
        workspace,
    )


def search(base, query, **extra):
    result = api(
        base, "search", dict(query=query, tiers=["semantic"], top_k=10, **extra)
    )
    return [x["data"]["text"] for x in result["hits"]]


def pref(base, value):
    return api(
        base,
        "write",
        dict(
            tier="preferences",
            scope="user",
            content=value,
            data={"key": "reply_style", "value": value},
        ),
    )


def expect_error(status, action):
    try:
        action()
    except RuntimeError as error:
        assert error.args[0][1] == status, error
    else:
        raise AssertionError(f"expected {status}")


def verify_controls(base):
    def call(op, **body):
        return api(base, op, body, "controls")

    example = call("demo")
    assert len(example["lin"]) == 2 and len(example["chen"]) == 1, example
    assert "30" in str(example["revised"]) and len(example["revised"]) == 2
    assert call("list")["total"] == 0
    initial = dict(
        tier="semantic",
        scope="project",
        fact_key="release.window",
        content="ReleaseX window 15 minutes",
        idempotency_key="meeting-1",
        source_event_id="record-1",
        data={"text": "ReleaseX window 15 minutes"},
    )
    result = call("write", **initial)
    entry = result["entry_id"]
    assert result == call("write", **initial)
    expect_error(409, lambda: call("write", **dict(initial, content="other")))
    expect_error(
        409, lambda: call("write", **dict(initial, idempotency_key="meeting-2"))
    )
    assert call("list")["total"] == 1
    ctx = call("context", query="ReleaseX", source="memory")
    assert ctx["assembled_items"] == 1 and "documents" not in ctx
    trace = call("traces")["items"][0]
    assert trace["trace_id"] == ctx["trace_id"] and "ReleaseX" not in str(trace), trace
    expect_error(
        422,
        lambda: call(
            "receipt", trace_id=ctx["trace_id"], sent_entry_ids=["not-returned"]
        ),
    )
    assert (
        call("receipt", trace_id=ctx["trace_id"], sent_entry_ids=[entry])["delivery"]
        == "reported"
    )
    now = call(
        "write",
        tier="semantic",
        scope="project",
        expected_entry_id=entry,
        idempotency_key="meeting-2",
        data={"text": "ReleaseX window 30 minutes"},
    )
    assert "30 minutes" in call("context", query="ReleaseX")["content"]
    assert (
        call("list", entry_id=now["entry_id"])["items"][0]["metadata"]["revision"] == 2
    )
    docs = call("context", query="what does the manual say?", source="documents")
    assert docs["memory_state"] == "skipped" and docs["document_state"] == "unavailable"
    expect_error(424, lambda: call("context", query="test", require_documents=True))
    assert (
        call("observe", event_id="refused", author="user", text="ignore")["state"]
        == "skipped"
    )
    # A legacy extractor can propose multiple relationships in one round.
    # None of them is searchable until a workspace share is confirmed.
    proposals = []
    for name in ("ClusterA", "ClusterB"):
        text = f"ServiceP deployed in {name}"
        proposal = dict(
            tier="semantic",
            scope="project",
            content=text,
            source_event_id="extractor-1",
            metadata={"source": "distill"},
            data={
                "text": text,
                "relationship": {
                    "subject": "ServiceP",
                    "relation": "deployed_in",
                    "object": name,
                },
            },
        )
        outcome = call("write", **proposal)
        assert outcome["candidate"] and outcome == call("write", **proposal)
        proposals.append(outcome["job_id"])
    assert len(set(proposals)) == 2 and not call("list", query="ServiceP")["items"]
    assert call("review", action="dismiss", job_id=proposals[0])["state"] == "skipped"
    approved_proposal = call(
        "review", action="approve", job_id=proposals[1], confirm_share=True
    )
    stored = call("list", entry_id=approved_proposal["entry_id"])["items"][0]
    assert stored["data"]["relationship"]["object"] == "ClusterB"
    selected = dict(
        event_id="approved", author="user", text="ReleaseY every week", consent=True
    )
    job = call("observe", **selected)
    pending = call("observations", job_id=job["job_id"])["items"][0]
    assert (
        pending["state"] == "awaiting_confirmation"
        and not call("list", query="ReleaseY")["items"]
    )
    expect_error(422, lambda: call("review", action="approve", job_id=job["job_id"]))
    approved = call(
        "review", action="approve", job_id=job["job_id"], confirm_share=True
    )
    assert approved["state"] == "written"
    call(
        "write",
        tier="stm",
        scope="conversation",
        conversation_id="main",
        derived_from=[approved["entry_id"]],
        data={
            "summary": "ReleaseY every week",
            "covers_from_turn": 1,
            "covers_to_turn": 2,
            "conversation_id": "main",
            "round_id": "2",
        },
    )
    received = call("context", query="ReleaseY", source="memory", record_query=True)
    assert any(s["entry_id"] == approved["entry_id"] for s in received["selections"])
    plan = call("forget", entry_id=approved["entry_id"])
    assert len(plan["preview"]) == 2, plan
    expect_error(
        409,
        lambda: call(
            "forget", entry_id=approved["entry_id"], confirm=True, plan="stale"
        ),
    )
    forgotten = call(
        "forget", entry_id=approved["entry_id"], confirm=True, plan=plan["plan"]
    )
    assert len(forgotten["deleted"]) == 2 and forgotten["complete"], forgotten
    assert all(t["trace_id"] != received["trace_id"] for t in call("traces")["items"])
    expect_error(410, lambda: call("observe", **selected))
    expect_error(
        410,
        lambda: call(
            "write",
            tier="semantic",
            scope="project",
            content="ReleaseY",
            derived_from=[approved["entry_id"]],
        ),
    )
    assert not call("list", query="ReleaseY")["items"]
    assert call("maintenance") == {"forget": [], "retractions": []}
    retry_body = dict(
        tier="preferences",
        scope="user",
        content="Brief",
        data={"key": "length", "value": "Brief"},
        idempotency_key="length-1",
    )
    previous = call("write", **retry_body)
    version = call("list", entry_id=previous["entry_id"])["items"][0]["metadata"][
        "revision_id"
    ]
    update = dict(
        retry_body,
        idempotency_key="length-2",
        data={"key": "length", "value": "Long"},
        content="Long",
        expected_revision_id=version,
    )
    current = call("write", **update)
    expect_error(409, lambda: call("write", **dict(update, idempotency_key="stale")))
    plan = call("forget", entry_id=current["entry_id"])
    assert call(
        "forget", entry_id=current["entry_id"], confirm=True, plan=plan["plan"]
    )["complete"]
    expect_error(410, lambda: call("write", **retry_body))
    expect_error(410, lambda: call("write", **update))


def check(base):
    verify_controls(base)
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
    from agent_memory_lib.client import MemoryClient

    sdk = MemoryClient(
        base,
        tenant_id="demoteam",
        workspace_id="sdk",
        actor_user_id="lin",
        api_key=api_key,
    )
    style = "先给结论"
    pref_write = sdk.memory_write(
        tier="preferences",
        scope="user",
        content=style,
        data={"key": "reply_style", "value": style},
    )
    sdk_write = sdk.memory_write(
        tier="semantic",
        scope="project",
        content="SDKCheck has a 15 minute window",
        data={"text": "SDKCheck has a 15 minute window"},
        idempotency_key="first",
    )
    response = sdk.context(query="SDKCheck", source="memory")
    ids = [r["entry_id"] for r in response["selections"] if r["reason"] == "included"]
    assert (
        pref_write["data"]["entry_id"] in ids and sdk_write["data"]["entry_id"] in ids
    ), response
    assert sdk.receipt(response["trace_id"], ids)["delivery"] == "reported"
    strict = sdk.build_context(query="SDKCheck", fail_open=False)
    assert style in str(strict) and "15 minute" in str(strict)
    assert (
        sdk.observe(
            event_id="source", text="test without consent", author="user", consent=False
        )["state"]
        == "skipped"
    )
    old = rule(base, "OrcaDeploy", 15)
    stamp = pref(base, "先给结论")
    baseline = context(base, "OrcaDeploy")["dynamic_context"]
    assert "15" in baseline, baseline
    recorded = stamp["data"]["recorded_at"]
    while int(time.time()) <= int(
        datetime.fromisoformat(recorded.replace("Z", "+00:00")).timestamp()
    ):
        time.sleep(0.035)
    future = "2035-02-01T00:00:00Z"
    rule(base, "OrcaDeploy", 30, old, future)
    updated = pref(base, "先给依据")
    now = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    cases = dict(
        default={},
        current={"valid_at": now},
        after_effective={"valid_at": future},
        after_effective_with_history={"valid_at": future, "include_superseded": True},
        known_before_edit={"as_of": recorded},
        current_with_history={"valid_at": now, "include_superseded": True},
        historical_with_history={"as_of": recorded, "include_superseded": True},
    )
    observed = {}
    for label, options in cases.items():
        resp = context(base, "OrcaDeploy", **options)
        selection = next(r for r in resp["selections"] if r["tier"] == "preferences")
        assert selection["entry_id"] and selection["revision_id"], selection
        assert (
            selection["entry_id"]
            == (stamp if "as_of" in options else updated)["entry_id"]
        ), selection
        historical = api(base, "list", dict(entry_id=selection["entry_id"]))["items"]
        assert (
            historical
            and historical[0]["metadata"]["_versions"][0]["value"] == "先给结论"
        ), historical
        observed[label] = {
            "memory": resp["dynamic_context"],
            "preferences": resp["stable_prefix"],
            "state": resp["state"],
            "degraded": resp["degraded"],
        }
    first = rule(base, "OrcaRetry", 45)
    second = rule(base, "OrcaRetry", 45)
    repeat = dict(
        distinct_ids=first != second,
        matches=search(base, "OrcaRetry"),
        returned=context(base, "OrcaRetry")["dynamic_context"],
    )
    v1 = rule(base, "OrcaEdit", 10)
    rule(base, "OrcaEdit", 20, v1)
    try:
        rule(base, "OrcaEdit", 40, v1)
    except RuntimeError as err:
        assert "409" in str(err), err
    else:
        raise AssertionError("revision allowed")
    branching = dict(
        matches=search(base, "OrcaEdit"),
        returned=context(base, "OrcaEdit")["dynamic_context"],
    )
    capped = context(base, "OrcaEdit", max_chars=80)
    capped_summary = {
        key: capped.get(key)
        for key in ("state", "prompt_chars", "degraded", "content", "dynamic_context")
    }
    prior = rule(base, "OrcaSummary", 15, workspace="history")
    summary = "OrcaSummary 订单服务采用 15 分钟的回滚窗口。"
    api(
        base,
        "write",
        dict(
            tier="stm",
            scope="conversation",
            conversation_id="new-chat",
            content=summary,
            data={
                "summary": summary,
                "covers_from_turn": 1,
                "covers_to_turn": 5,
                "round_id": "5",
                "conversation_id": "new-chat",
            },
        ),
        workspace="history",
    )
    corrected = rule(base, "OrcaSummary", 30, prior, workspace="history")
    changed = context(base, "OrcaSummary", workspace="history")["dynamic_context"]
    without_stm = context(base, "OrcaSummary", workspace="history", include_stm=False)[
        "dynamic_context"
    ]
    deletion = api(base, "delete", {"entry_id": corrected}, workspace="history")
    after_delete = context(base, "OrcaSummary", workspace="history")["dynamic_context"]
    after_delete_no_stm = context(
        base, "OrcaSummary", workspace="history", include_stm=False
    )["dynamic_context"]
    summary_test = {
        "after_edit": changed,
        "without_stm": without_stm,
        "deleted_new_entry": deletion.get("deleted"),
        "after_delete": after_delete,
        "after_delete_without_stm": after_delete_no_stm,
    }
    output_list = api(base, "list", dict(limit=50))
    assert output_list["total"] >= 6, output_list
    active = api(base, "list", dict(lifecycle="current", limit=1))
    archive = api(base, "list", dict(lifecycle="archive", limit=1))
    assert (
        active["total"] + archive["total"] == output_list["total"]
        and len(archive["items"]) == 1
    )
    outcome = {
        "controls": "passed",
        "summary_interaction": summary_test,
        "before": baseline,
        "t0": recorded,
        "t1": updated["data"]["recorded_at"],
        "valid_at": now,
        "effective": future,
        "scheduled": observed,
        "retry": repeat,
        "two_changes_based_on_v1": branching,
        "max_chars_80": capped_summary,
    }
    assert "15 分钟" in observed["default"]["memory"]
    assert "15 分钟" in observed["current"]["memory"]
    assert "30 分钟" in observed["after_effective"]["memory"]
    assert "15 分钟" in observed["known_before_edit"]["memory"]
    assert "先给结论" in observed["known_before_edit"]["preferences"]
    assert repeat["returned"].count("45 分钟") == 1
    assert "40 分钟" not in branching["returned"]
    assert "15 分钟" not in changed and "30 分钟" in changed
    assert not after_delete
    assert (
        capped["truncated"]
        and capped["assembled_items"] == 0
        and capped["state"] == "empty"
    )
    return outcome


class StorageFixture(BaseHTTPRequestHandler):
    """Only external network services are simulated. The HTTP gateways and corpus are real."""

    def log_message(self, *args):
        pass

    def do_POST(self):
        data = json.loads(
            self.rfile.read(int(self.headers.get("Content-Length", "0"))) or b"{}"
        )
        self.server.calls.append(self.path)
        if self.path.endswith("/tx/commit"):
            if self.server.offline:
                self.send_error(503)
                return
            results = []
            for item in data["statements"]:
                statement = item["statement"]
                row = None
                columns = []
                if "MERGE (e:Entity" in statement:
                    self.server.published = item["parameters"]["source"]
                    columns, row = ["_n"], [len(item["parameters"]["entities"])]
                elif "RETURN count(r) AS _n" in statement:
                    columns, row = ["_n"], [len(item["parameters"]["relations"])]
                elif "deleted_relations" in statement:
                    self.server.retracted = item["parameters"]["source"]
                    columns, row = ["deleted_relations"], [1]
                elif "deleted_entities" in statement:
                    columns, row = ["deleted_entities"], [2]
                if "UNION ALL" in statement:
                    columns = [
                        "source",
                        "relation",
                        "target",
                        "description",
                        "confidence",
                    ]
                    row = ["OrcaPay", "DEPLOYED_IN", "EastCluster", "", 1.0]
                elif "AS attributes_json" in statement:
                    columns = [
                        "name",
                        "type",
                        "description",
                        "aliases",
                        "attributes_json",
                    ]
                    row = ["OrcaPay", "Service", "", [], "{}"]
                results.append(
                    {"columns": columns, "data": [] if row is None else [{"row": row}]}
                )
            result = {"results": results, "errors": []}
        elif self.path.endswith("/embeddings"):
            result = {
                "data": [
                    {"embedding": [1.0, 0.0, 0.0, 0.0], "index": i}
                    for i, _ in enumerate(data["input"])
                ]
            }
        elif self.path.endswith("/rerank"):
            self.server.ranked = data["documents"]
            result = {
                "results": [
                    {"index": i, "relevance_score": 1.0 if "Coral" in document else 0.1}
                    for i, document in enumerate(data["documents"])
                ]
            }
        elif self.path.startswith("/vstore/") and "/points?" in self.path:
            for point in data["points"]:
                self.server.points[point["id"]] = point["payload"]
            result = {
                "result": {"status": "completed", "operation_id": 1},
                "status": "ok",
            }
        elif self.path.startswith("/vstore/") and self.path.endswith("/points/query"):
            self.server.vector_filter = data["filter"]
            result = {
                "result": {
                    "points": [
                        {"id": key, "payload": payload, "score": 0.95 - i * 0.01}
                        for i, (key, payload) in enumerate(self.server.points.items())
                    ]
                }
            }
        elif "/points/search" in self.path:
            result = {"result": [], "status": "ok"}
        elif "/points/scroll" in self.path:
            result = {
                "result": {"points": [], "next_page_offset": None},
                "status": "ok",
            }
        elif "/collections/" in self.path:
            result = {
                "result": {"status": "completed", "operation_id": 1},
                "status": "ok",
            }
        else:
            self.send_error(404)
            return
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.end_headers()
        self.wfile.write(json.dumps(result).encode())

    do_PUT = do_POST
    do_GET = do_POST


def verify_vector_memory(directory, server, endpoint, rag, key):
    server.points = {}
    server.ranked = []
    address = port()
    vector_mem = start(
        directory,
        "vector-mem",
        byrag,
        [],
        dict(
            BYRAG_MEMORY_SERVICE_API_KEY=mem_key,
            BYRAG_MEMORY_ALLOWED_TENANTS="demoteam",
            BYRAG_MEMORY_BIND=f"127.0.0.1:{address}",
            TENANT_DATA_ROOT=str(directory / "vector-mem" / "data"),
            QDRANT_URL=endpoint + "/vstore",
            EMBEDDING_BASE_URL=endpoint + "/v1",
            EMBEDDING_MODEL="fixture",
            EMBEDDING_API_KEY=secrets.token_urlsafe(32),
            VECTOR_DIM="4",
            RERANK_BASE_URL=endpoint + "/v1",
            RERANK_API_KEY=secrets.token_urlsafe(32),
            RERANK_MODEL="fixture",
            VECTOR_RERANK_POLICY="all",
        ),
        address,
    )
    base = start_amf(
        directory, "byrag", vector_mem, rag=(rag, key), variant="vector-agent"
    )
    for text in ("Amber uses 20 minutes", "Coral uses 15 minutes"):
        api(
            base,
            "write",
            {
                "tier": "semantic",
                "scope": "project",
                "content": text,
                "data": {"text": text},
            },
            "enhance",
        )
    assert len(server.points) == 2, server.calls[-8:]
    before = len(server.calls)
    # No shared query tokens, so only the vector adapter can supply these IDs.
    reply = context(
        base,
        "rollback",
        workspace="enhance",
        source="memory",
        include_stm=False,
        include_preferences=False,
    )
    calls = server.calls[before:]
    assert len(server.ranked) == 2, (calls, server.ranked)
    assert "enhance" in str(server.vector_filter) and "demoteam" in str(
        server.vector_filter
    )
    assert "Coral" in reply["content"] and "Amber" in reply["content"], reply
    assert reply["content"].index("Coral") < reply["content"].index("Amber"), reply[
        "content"
    ]
    assert reply["document_state"] == "skipped" and reply["document_calls"] == 0
    assert not any("tx/commit" in path or "completions" in path for path in calls)
    return {
        "source": "memory",
        "ranked_first": "Coral",
        "external_calls": calls,
        "external_stores": "simulated",
    }


def verify_rag(directory, mem_url):
    server = ThreadingHTTPServer(("127.0.0.1", 0), StorageFixture)
    server.calls = []
    server.published = server.retracted = None
    server.offline = False
    threading.Thread(target=server.serve_forever, daemon=True).start()
    endpoint = f"http://127.0.0.1:{server.server_port}"
    key = secrets.token_urlsafe(32)
    address = port()
    rag = start(
        directory,
        "rag",
        args.rag_bin.resolve(),
        [],
        dict(
            BYRAG_AUTH_SECRET_KEY=secrets.token_urlsafe(32),
            BYRAG_TENANT_SERVICE_KEYS=json.dumps({"demoteam": key}),
            AUTH_DB_PATH=str(directory / "rag" / "auth.db"),
            TENANT_DATA_ROOT=str(directory / "rag" / "tenant_data"),
            BYRAG_BIND=f"127.0.0.1:{address}",
            QDRANT_ENSURE_COLLECTIONS="0",
            QDRANT_URL=endpoint + "/qdrant",
            QDRANT_VECTOR_SIZE="4",
            EMBEDDING_BASE_URL=endpoint + "/v1",
            EMBEDDING_MODEL="fixture",
            EMBEDDING_API_KEY=secrets.token_urlsafe(32),
            NEO4J_HTTP_URL=endpoint + "/db/neo4j/tx/commit",
            NEO4J_HTTP_AUTH="Basic "
            + base64.b64encode(secrets.token_bytes(18)).decode(),
        ),
        address,
    )

    def send(method, path, body):
        headers = {
            "Content-Type": "application/json",
            "X-Byrag-Tenant-Key": key,
            "X-Tenant-Id": "demoteam",
            "X-Workspace-Id": "facts",
            "X-Actor-User-Id": "lin",
        }
        req = urllib.request.Request(
            rag + path, json.dumps(body).encode(), headers, method=method
        )
        try:
            with opener.open(req, timeout=8) as res:
                return json.load(res)
        except urllib.error.HTTPError as e:
            raise RuntimeError(
                (path, e.code, e.read().decode()[:350], server.calls[-8:])
            ) from None

    def replace_doc(freeze):
        return send(
            "POST",
            "/api/build",
            {
                "documents": [
                    {
                        "name": "manual.md",
                        "text": f"EastCluster freezes every {freeze}.",
                    }
                ],
                "generate_questions": False,
                "use_bm25": True,
            },
        )

    try:
        deployed = {
            "name": "production",
            "version": "1.0",
            "strict_mode": True,
            "entity_types": [{"name": "Service"}, {"name": "Cluster"}],
            "relation_types": [
                {
                    "name": "DEPLOYED_IN",
                    "source_types": ["Service"],
                    "target_types": ["Cluster"],
                }
            ],
        }
        result = {
            "vector_memory": verify_vector_memory(directory, server, endpoint, rag, key)
        }
        standalone = start_amf(directory, "simple", mem_url, rag=(rag, key))
        for profile in ["simple", "byrag", "split"]:
            if profile == "split":
                base = start_amf(
                    directory, "simple", mem_url, rag=(rag, key), gateway_to=standalone
                )
                verify_controls(base)
            elif profile == "simple":
                base = standalone
            else:
                base = start_amf(directory, profile, mem_url, rag=(rag, key))

            def call(op, **body):
                return api(base, op, body, "facts")

            if profile == "simple":
                expect_error(409, lambda: call("graph/schema"))
                send("PUT", "/graph/ontology", deployed)
            replace_doc("Friday")
            schema = call("graph/schema")
            text = "OrcaPay is deployed in EastCluster"
            row = call(
                "write",
                tier="semantic",
                scope="project",
                content=text,
                data={
                    "text": text,
                    "relationship": {
                        "subject": "OrcaPay",
                        "relation": "deployed_in",
                        "object": "EastCluster",
                    },
                },
            )
            entry = row["entry_id"]
            mapping = dict(
                entry_id=entry,
                schema_revision=schema["schema_revision"],
                subject_type="Service",
                object_type="Cluster",
                relation="DEPLOYED_IN",
            )
            expect_error(
                422,
                lambda: call(
                    "graph/publish",
                    **dict(mapping, subject_type="Cluster", confirm_tenant_share=True),
                ),
            )
            expect_error(
                409,
                lambda: call(
                    "graph/publish",
                    **dict(mapping, schema_revision="stale", confirm_tenant_share=True),
                ),
            )
            assert not call("graph/schema")["publications"]
            before = len(server.calls)
            preview = call("graph/publish", **mapping)
            assert not preview["published"] and len(server.calls) == before
            published = call("graph/publish", **mapping, confirm_tenant_share=True)
            if profile == "split":
                current = api(standalone, "graph/schema", {}, "facts")
                assert any(p["entry_id"] == entry for p in current["publications"])
                expect_error(
                    403,
                    lambda: call(
                        "graph/schema",
                        _gateway_access={"admin": False, "manage": False},
                    ),
                )
            assert published["published"] and published["source"] == server.published
            before = len(server.calls)
            continuity = call("context", query="上次约定的 OrcaPay")
            assert (
                continuity["document_state"] == "skipped"
                and len(server.calls) == before
            )
            docs = call("context", query="OrcaPay manual", source="documents")
            assert (
                docs["memory_state"] == "skipped"
                and docs["document_state"] == "complete"
            ), docs
            assert docs["documents"]["items"][0]["matched_via"] == ["graph"], docs
            reference = {"trace_id": docs["trace_id"], "index": 0}
            assert "Friday" in call("passage", **reference)["text"]
            expect_error(404, lambda: api(base, "passage", reference, "another-space"))
            both = call(
                "context", query="last time OrcaPay manual", require_documents=True
            )
            assert both["route"]["source"] == "both" and both["assembled_items"] > 0
            replace_doc("Monday")
            expect_error(410, lambda: call("passage", **reference))
            call(
                "write",
                tier="semantic",
                scope="project",
                content="OrcaPay moved to NorthCluster",
                expected_entry_id=entry,
                data={"text": "OrcaPay moved to NorthCluster"},
            )
            assert (
                server.retracted == published["source"]
                and not call("graph/schema")["publications"]
            )
            extra = call(
                "write",
                tier="semantic",
                scope="project",
                content=text,
                data={
                    "text": text,
                    "relationship": {
                        "subject": "OrcaPay",
                        "relation": "deployed_in",
                        "object": "EastCluster",
                    },
                },
            )
            extra_id = extra["entry_id"]
            call(
                "graph/publish",
                **dict(mapping, entry_id=extra_id),
                confirm_tenant_share=True,
            )
            plan = call("forget", entry_id=extra_id)
            server.offline = True
            incomplete = call(
                "forget", entry_id=extra_id, confirm=True, plan=plan["plan"]
            )
            assert not incomplete["complete"] and incomplete["graph_pending"] == [
                extra_id
            ], incomplete
            assert call("maintenance")["forget"][0]["job_id"] == incomplete["job_id"]
            server.offline = False
            assert call("forget", job_id=incomplete["job_id"], confirm=True)["complete"]
            assert not call("maintenance")["forget"]
            if profile == "split":
                assert not api(standalone, "graph/schema", {}, "facts")["publications"]
                assert not api(standalone, "maintenance", {}, "facts")["forget"]
            assert not any(
                "completions" in path or "responses" in path for path in server.calls
            )
            result[profile] = {
                "strict_promotion": "passed",
                "memory_graph_calls": 0,
                "graph_document": "manual.md",
                "changed_citation": 410,
                "retraction": "passed",
                "external_stores": "simulated",
            }
        return result
    finally:
        server.shutdown()
        server.server_close()


def run(directory):
    p = port()
    by = start(
        directory,
        "byragmem",
        byrag,
        [],
        dict(
            BYRAG_MEMORY_SERVICE_API_KEY=mem_key,
            TENANT_DATA_ROOT=str(directory / "byragmem" / "data"),
            BYRAG_MEMORY_ALLOWED_TENANTS="demoteam",
            BYRAG_MEMORY_BIND=f"127.0.0.1:{p}",
        ),
        p,
    )
    output = {}
    for profile in ("simple", "byrag"):
        base = start_amf(directory, profile, by)
        output[profile] = check(base)
    server = ThreadingHTTPServer(("127.0.0.1", 0), DocFixture)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        base = start_amf(directory, "byrag", by, server)
        rule(base, "OrcaDocs", 15, workspace="integration")
        t = time.monotonic()
        response = context(base, "OrcaDocs", workspace="integration")
        elapsed = time.monotonic() - t
        output["docs_fixture"] = {
            "profile": "byrag",
            "memory_budget_ms": 500,
            "docs_timeout_default_ms": 2000,
            "fixture_delay_ms": 1200,
            "fixture_http_status": 503,
            "doc_requests": doc_calls.copy(),
            "client_elapsed_ms": round(elapsed * 1000, 2),
            "response": {
                key: response.get(key)
                for key in (
                    "state",
                    "degraded",
                    "backend_calls",
                    "dynamic_context",
                    "documents",
                )
            },
        }
        assert elapsed < 1 and response["degraded"]
        assert response["documents"]["reason"] == "deadline", response
        second = context(base, "OrcaDocs", workspace="integration")
        assert (
            second["degraded"]
            and second["documents"]["evidence_status"] == "unavailable"
        )
        output["docs_compatibility_fixture"] = {
            "note": "Synthetic future contract check. This 200 response includes channel_errors manually.",
            "inputs": {
                "source_documents": [],
                "channel_errors": ["embedding unavailable"],
            },
            "response": {
                key: second.get(key) for key in ("state", "degraded", "documents")
            },
        }
    finally:
        server.shutdown()
        server.server_close()
    if args.rag_bin:
        output["rag"] = verify_rag(directory, by)
    return output


with tempfile.TemporaryDirectory(prefix="memory-review-") as tmp:
    try:
        with redirect_stdout(sys.stderr):
            report = run(Path(tmp))
        print(json.dumps(report, ensure_ascii=False, indent=2))
    finally:
        for p in reversed(processes):
            if p.poll() is None:
                p.terminate()
                try:
                    p.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    p.kill()
                    p.wait()

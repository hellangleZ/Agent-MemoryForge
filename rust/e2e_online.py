#!/usr/bin/env python3
"""AMF Rust online end-to-end benchmark & functional verifier.

No secrets are written to disk or printed. All endpoints and keys come from
environment variables, or can be read into process memory at runtime via
`--fetch-a102-keys-from-ssh user@host`.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import http.client
import http.server
import json
import os
import re
import secrets
import socket
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple

ROOT = Path(__file__).resolve().parent.parent


def http_json(method: str, url: str, body: Optional[dict] = None,
              headers: Optional[dict] = None, timeout: float = 20.0) -> Tuple[int, Any, float]:
    data = json.dumps(body, ensure_ascii=False).encode("utf-8") if body is not None else None
    hdrs = {"content-type": "application/json"}
    if headers:
        hdrs.update(headers)
    req = urllib.request.Request(url, data=data, headers=hdrs, method=method)
    t0 = time.perf_counter()
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, json.loads(raw) if raw else {}, (time.perf_counter() - t0) * 1000.0
    except urllib.error.HTTPError as e:
        raw = e.read().decode("utf-8", errors="replace")
        dt = (time.perf_counter() - t0) * 1000.0
        try:
            return e.code, json.loads(raw), dt
        except Exception:
            return e.code, {"raw": raw[:300]}, dt
    except Exception as e:
        return 0, {"error": str(e)}, (time.perf_counter() - t0) * 1000.0


def summarize(samples: List[float], wall_s: float, ops: int, extra: Optional[dict] = None) -> dict:
    s = sorted(samples)
    n = len(s)
    pct = lambda p: round(s[min(n - 1, int(round((n - 1) * p)))], 2) if n else 0.0
    out = {
        "count": n, "wall_s": round(wall_s, 3),
        "throughput_ops_per_s": round(ops / max(wall_s, 1e-9), 1),
        "p50_ms": pct(0.50), "p95_ms": pct(0.95), "p99_ms": pct(0.99),
        "max_ms": round(s[-1], 2) if n else 0.0,
    }
    if extra:
        out.update(extra)
    return out


class ThreadingProxy(http.server.ThreadingHTTPServer):
    def __init__(self, upstream: str, mode: str, service_key: str, muse_upstream: str = ""):
        super().__init__(("127.0.0.1", 0), ProxyHandler)
        self.upstream = upstream.rstrip("/")
        self.mode = mode
        self.service_key = service_key
        self.muse_upstream = muse_upstream.rstrip("/")
        self.counts: Dict[str, int] = {}
        self.lock = threading.Lock()
        self.muse_calls = 0

    def record(self, key: str, n: int = 1) -> None:
        with self.lock:
            self.counts[key] = self.counts.get(key, 0) + n

    def reset_counts(self) -> None:
        with self.lock:
            self.counts.clear()

    def snapshot(self) -> dict:
        with self.lock:
            return dict(self.counts)

    def handle_error(self, request, client_address):
        pass


class ProxyHandler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        pass

    def _send(self, code: int, payload: dict) -> None:
        raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(raw)))
        self.end_headers()
        try:
            self.wfile.write(raw)
        except BrokenPipeError:
            pass

    def do_GET(self):
        self._forward(None)

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        self._forward(self.rfile.read(length) if length else b"")

    def _forward(self, raw: Optional[bytes]):
        srv = self.server
        path = self.path
        if srv.mode == "count_muse":
            if path.startswith(("/v1/chat", "/v1/responses")):
                srv.muse_calls += 1
            if srv.muse_upstream and path.startswith(("/v1/chat", "/v1/responses", "/v1/embeddings", "/v1/rerank")):
                req = urllib.request.Request(
                    srv.muse_upstream + path, data=raw, method="POST",
                    headers={"content-type": "application/json", "authorization": self.headers.get("authorization", "")},
                )
                try:
                    with urllib.request.urlopen(req, timeout=30) as r:
                        return self._send(r.status, json.loads(r.read().decode("utf-8")))
                except urllib.error.HTTPError as e:
                    return self._send(e.code, {"detail": "upstream model error"})
            return self._send(200, {"ok": True})

        srv.record(path)
        body: dict = {}
        if raw:
            try:
                body = json.loads(raw.decode("utf-8"))
            except Exception:
                body = {}
        if srv.mode == "force_404" and path == "/v1/memory/retrieve":
            return self._send(404, {"detail": "Not Found"})
        if srv.mode == "shim_batch" and path == "/v1/memory/retrieve":
            queries = body.get("queries", [])
            hdrs = {"x-agent-memory-service-key": srv.service_key}
            tenant, ws = body.get("tenant_id", ""), body.get("workspace_id", "")

            def run_one(q):
                t0 = time.perf_counter()
                if q.get("kind") == "read":
                    req_b = {
                        "tenant_id": tenant, "workspace_id": ws, "tier": q.get("tier", "semantic"),
                        "user_id": q.get("user_id"), "conversation_id": q.get("conversation_id"),
                        "key": q.get("key"), "limit": q.get("limit"),
                        "actor_user_id": body.get("actor_user_id"), "actor_role": body.get("actor_role"),
                    }
                    st, val, _ = http_json("POST", f"{srv.upstream}/v1/memory/read",
                                        {k: v for k, v in req_b.items() if v is not None}, hdrs)
                else:
                    req_b = {
                        "tenant_id": tenant, "workspace_id": ws, "query": q.get("query") or "",
                        "top_k": q.get("top_k") or 5,
                        "tiers": q.get("tiers") or ([q["tier"]] if q.get("tier") else None),
                        "scopes": q.get("scopes"),
                        "actor_user_id": body.get("actor_user_id"), "actor_role": body.get("actor_role"),
                    }
                    st, val, _ = http_json("POST", f"{srv.upstream}/v1/memory/search",
                                        {k: v for k, v in req_b.items() if v is not None}, hdrs)
                dt = (time.perf_counter() - t0) * 1000.0
                data = val.get("data", val) if st == 200 else None
                return {
                    "name": q.get("name", ""), "ok": st == 200, "data": data,
                    "error": None if st == 200 else val, "latency_ms": round(dt, 2),
                }

            with concurrent.futures.ThreadPoolExecutor(max_workers=max(1, min(8, len(queries)))) as ex:
                results = list(ex.map(run_one, queries))
            srv.record("shim_backend_subcalls", len(results))
            return self._send(200, {"status": "success", "data": {"results": results, "backend_calls": len(results)}})

        up = srv.upstream.replace("http://", "").rstrip("/")
        host, port_s = up.split(":", 1)
        conn = http.client.HTTPConnection(host, int(port_s), timeout=15)
        conn.request("POST" if raw is not None else "GET", path, body=raw,
                     headers={"content-type": "application/json", "x-agent-memory-service-key": srv.service_key})
        resp = conn.getresponse()
        raw_resp = resp.read()
        code = resp.status
        conn.close()
        try:
            payload = json.loads(raw_resp.decode("utf-8"))
        except Exception:
            payload = {"raw": raw_resp.decode("utf-8", errors="replace")[:200]}
        return self._send(code, payload)


def start_proxy(upstream: str, mode: str, service_key: str, muse_upstream: str = "") -> Tuple[ThreadingProxy, str]:
    srv = ThreadingProxy(upstream, mode, service_key, muse_upstream)
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def wait_ready(url: str, svc_key: str, proc: Optional[subprocess.Popen] = None, timeout_s: float = 20.0) -> None:
    deadline = time.time() + timeout_s
    while time.time() < deadline:
        st, _, _ = http_json("GET", f"{url}/readyz", headers={"x-agent-memory-service-key": svc_key}, timeout=2.0)
        if st == 200:
            return
        if proc is not None and proc.poll() is not None:
            out = proc.stdout.read() if proc.stdout else ""
            raise RuntimeError(f"AMF exited early rc={proc.returncode}: {out[-1500:]}")
        time.sleep(0.2)
    raise RuntimeError(f"AMF server at {url} did not become ready")


def start_amf(binary: str, profile: str, port: int, env_extra: dict) -> subprocess.Popen:
    env = os.environ.copy()
    for k in ["AGENT_MEMORY_VECTOR_ENABLED", "CONTEXT_PLANNER_ENABLED", "TYPESAFE_API_KEY", "MUSE_API_KEY"]:
        env.pop(k, None)
    env.update(env_extra)
    return subprocess.Popen(
        [binary, "serve", "--host", "127.0.0.1", "--port", str(port), "--profile", profile, "--auth-mode", "service"],
        env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )


def stop_proc(proc: Optional[subprocess.Popen]) -> None:
    if proc is None:
        return
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        proc.kill()


def fetch_a102_keys_via_ssh(target: str) -> dict:
    script = (
        'docker exec orbyt-decision-edge grep -o "Bearer [^\\"]*" /etc/decision/auth.conf 2>/dev/null '
        '| awk \'{print "DKEY="$2}\'; '
        'grep "os.getenv(\\"JINA_API_KEY\\"" /home/root123/jina-api/server.py 2>/dev/null '
        '| sed -E \'s/.*"JINA_API_KEY",\\s*"([^"]+)".*/JKEY=\\1/\''
    )
    out = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=8", target, script],
        capture_output=True, text=True, timeout=20, check=False,
    )
    keys: dict = {}
    for line in out.stdout.splitlines():
        if line.startswith("DKEY=") and len(line) > 6:
            keys["DECISION_API_KEY"] = line[5:].strip()
        elif line.startswith("JKEY=") and len(line) > 6:
            keys["JINA_API_KEY"] = line[5:].strip()
            keys["EMBEDDING_API_KEY"] = line[5:].strip()
    return keys


def seed_memories(base_url: str, svc_key: str, tenant: str, ws: str, user: str, tag: str) -> None:
    hdrs = {"x-agent-memory-service-key": svc_key}
    items = [
        {
            "tenant_id": tenant, "workspace_id": ws, "tier": "preferences", "scope": "user",
            "user_id": user, "key": f"editor_{tag}", "value": "neovim-astro", "content": "prefers neovim-astro editor",
            "metadata": {"key": f"editor_{tag}", "value": "neovim-astro", "user_id": user},
            "actor_user_id": user, "actor_role": "user",
        },
        {
            "tenant_id": tenant, "workspace_id": ws, "tier": "stm", "scope": "user",
            "user_id": user, "conversation_id": f"conv-{tag}",
            "content": f"昨天确认了灰度发布代号 {tag}_release 需要周三前完成",
            "metadata": {"conversation_id": f"conv-{tag}", "user_id": user,
                         "stm_summary": {"final_answer": f"昨天确认了灰度发布代号 {tag}_release 需要周三前完成"}},
            "actor_user_id": user, "actor_role": "user",
        },
        {
            "tenant_id": tenant, "workspace_id": ws, "tier": "semantic", "scope": "project",
            "content": f"Payment service billing SLA is T+1 09:00 Beijing time. Project marker {tag}_semantic_fact.",
            "metadata": {"memory_kind": "fact"}, "actor_user_id": "service", "actor_role": "service",
        },
        {
            "tenant_id": tenant, "workspace_id": ws, "tier": "graph", "scope": "project",
            "content": "PaymentService depends_on LedgerCluster",
            "subject": f"PaymentService_{tag}", "relation": "depends_on", "obj": "LedgerCluster",
            "metadata": {"subject": f"PaymentService_{tag}", "relation": "depends_on", "obj": "LedgerCluster"},
            "actor_user_id": "service", "actor_role": "service",
        },
    ]
    for w in items:
        st, resp, _ = http_json("POST", f"{base_url}/v1/memory/write", w, hdrs)
        if st != 200:
            raise RuntimeError(f"seed write failed ({st}): {resp}")


def context_body(tag: str, i: int = 0) -> dict:
    return {
        "tenant_id": "tenant_demo", "workspace_id": "ws_demo",
        "query": f"{tag}_semantic_fact billing SLA {i % 7}",
        "user_id": "alice", "conversation_id": f"conv-{tag}",
        "system_prompt": "You are a finance agent.",
    }


def bench_context(url: str, svc: str, tag: str, iterations: int, concurrency: int) -> dict:
    hdrs = {"x-agent-memory-service-key": svc}

    def one(i: int) -> Tuple[float, bool]:
        st, resp, dt = http_json("POST", f"{url}/v1/memory/context", context_body(tag, i), hdrs)
        d = resp.get("data") or {}
        return dt, st == 200 and tag in d.get("content", "") and d.get("prefix_stable") is True

    for i in range(5):
        _, ok = one(i)
        if not ok:
            raise AssertionError("warmup context missing expected seeded memory")
    samples: List[float] = []
    t0 = time.perf_counter()
    with concurrent.futures.ThreadPoolExecutor(max_workers=concurrency) as ex:
        for dt, ok in ex.map(one, range(iterations)):
            assert ok
            samples.append(dt)
    return summarize(samples, time.perf_counter() - t0, len(samples), {"concurrency": concurrency})


def scenario_simple_fts(binary: str, iterations: int, concurrency: int) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        svc, port = "svc-" + secrets.token_hex(8), free_port()
        url = f"http://127.0.0.1:{port}"
        proc = start_amf(binary, "simple", port, {
            "MEMORY_SERVICE_API_KEY": svc, "AGENT_MEMORY_FILE_ROOT": tmp, "AMF_PROFILE": "simple",
        })
        try:
            wait_ready(url, svc, proc)
            tag = "simplefts"
            seed_memories(url, svc, "tenant_demo", "ws_demo", "alice", tag)
            hdrs = {"x-agent-memory-service-key": svc}
            _, health, _ = http_json("GET", f"{url}/health")
            _, status, _ = http_json("GET", f"{url}/v1/memory/status", headers=hdrs)
            assert health["profile"] == "simple" and health["degraded"] is False, health
            assert status["data"]["vector_enabled"] is False and status["data"]["checks"]["fts"] is True
            return {
                "profile": "simple", "external_calls_required": 0,
                "capability_status": status["data"],
                "samples": bench_context(url, svc, tag, iterations, concurrency),
            }
        finally:
            stop_proc(proc)


def scenario_simple_a102(binary: str, iterations: int, concurrency: int, a102: dict) -> dict:
    jina_base = a102.get("JINA_BASE_URL", "http://40.162.41.233:8000").rstrip("/")
    decision_url = a102.get("DECISION_API_URL", "http://40.162.41.233:8031/decide")
    muse_base = a102.get("MUSE_BASE_URL", f"{jina_base}/v1").rstrip("/")
    jina_key = a102.get("JINA_API_KEY", "")
    decision_key = a102.get("DECISION_API_KEY", "")
    muse_key = a102.get("MUSE_API_KEY") or jina_key

    st_emb, emb, emb_ms = http_json(
        "POST", f"{jina_base}/v1/embeddings",
        {"model": a102.get("JINA_EMBEDDING_MODEL", "jinaai/jina-embeddings-v5-omni-small"), "input": ["billing SLA refresh"]},
        {"authorization": f"Bearer {jina_key}"}, timeout=30)
    assert st_emb == 200 and emb.get("data"), f"Jina embedding failed: {st_emb}"
    emb_dim = len(emb["data"][0]["embedding"])

    st_dec, dec, dec_ms = http_json(
        "POST", decision_url,
        {"state": "User query: remind me my preferred editor and billing SLA",
         "questions": {"include_preferences": {"type": "choice", "instructions": "Should retrieve preferences?", "criteria": {"include": "yes", "exclude": "no"}}}},
        {"authorization": f"Bearer {decision_key}"}, timeout=10)
    assert st_dec == 200 and "answers" in dec, f"Decision failed: {st_dec} {dec}"

    muse_model = a102.get("MUSE_MODEL", "meta-models/Muse-Glimmer-1.5-30B")
    st_muse, muse_resp, muse_ms = http_json(
        "POST", f"{muse_base}/chat/completions",
        {"model": muse_model, "messages": [{"role": "user", "content": "Reply with exactly: AMF_MUSE_OK"}],
         "max_tokens": 64, "temperature": 0, "reasoning": {"effort": "low"}},
        {"authorization": f"Bearer {muse_key}"}, timeout=60)
    assert st_muse == 200, f"Muse failed: {st_muse}"
    choice0 = (muse_resp.get("choices") or [{}])[0]
    visible = (choice0.get("message") or {}).get("content") or choice0.get("text") or ""

    monitor, monitor_url = start_proxy(jina_base, "count_muse", "", muse_upstream=muse_base)
    try:
        with tempfile.TemporaryDirectory() as tmp:
            svc, port = "svc-" + secrets.token_hex(8), free_port()
            url = f"http://127.0.0.1:{port}"
            proc = start_amf(binary, "simple", port, {
                "MEMORY_SERVICE_API_KEY": svc, "AGENT_MEMORY_FILE_ROOT": tmp, "AMF_PROFILE": "simple",
                "AGENT_MEMORY_VECTOR_ENABLED": "true", "JINA_BASE_URL": jina_base,
                "JINA_EMBEDDING_MODEL": a102.get("JINA_EMBEDDING_MODEL", "jinaai/jina-embeddings-v5-omni-small"),
                "JINA_API_KEY": jina_key, "JINA_RERANK_URL": f"{jina_base}/v1/rerank",
                "CONTEXT_PLANNER_ENABLED": "true", "CONTEXT_PLANNER_TIMEOUT_MS": "280",
                "DECISION_API_URL": decision_url, "DECISION_API_KEY": decision_key,
                "MUSE_BASE_URL": monitor_url + "/v1", "MUSE_API_KEY": muse_key, "MUSE_MODEL": muse_model,
            })
            try:
                wait_ready(url, svc, proc)
                tag = "a102live"
                seed_memories(url, svc, "tenant_demo", "ws_demo", "alice", tag)
                hdrs = {"x-agent-memory-service-key": svc}
                _, status, _ = http_json("GET", f"{url}/v1/memory/status", headers=hdrs)
                assert status["data"]["vector_enabled"] is True
                assert status["data"]["decision"] == "configured"
                st_vs, vs, _ = http_json("POST", f"{url}/v1/memory/search", {
                    "tenant_id": "tenant_demo", "workspace_id": "ws_demo",
                    "query": "preferred editor and billing SLA", "top_k": 5,
                    "actor_user_id": "alice", "actor_role": "user",
                }, hdrs)
                assert st_vs == 200 and len((vs.get("data") or {}).get("hits", [])) > 0
                samples = bench_context(url, svc, tag, iterations, concurrency)
                assert monitor.muse_calls == 0, f"memory paths called LLM {monitor.muse_calls} times!"
                return {
                    "profile": "simple+a102", "capability_status": status["data"],
                    "a102_direct_calls": {
                        "jina_embedding": {"http": st_emb, "dim": emb_dim, "latency_ms": round(emb_ms, 2)},
                        "decision": {"http": st_dec, "answers": dec.get("answers"), "latency_ms": round(dec_ms, 2)},
                        "muse_chat": {"http": st_muse, "model": muse_model, "visible_content": visible[:120], "latency_ms": round(muse_ms, 2)},
                    },
                    "amf_vector_search_http": st_vs,
                    "muse_llm_calls_during_context_and_search": monitor.muse_calls,
                    "samples": samples,
                }
            finally:
                stop_proc(proc)
    finally:
        monitor.shutdown()
        monitor.server_close()


def scenario_byrag(binary: str, iterations: int, concurrency: int, by_rag_bin: Optional[str]) -> dict:
    with tempfile.TemporaryDirectory() as tmp:
        svc_by = "byrag-" + secrets.token_hex(8)
        by_port = free_port()
        existing = os.environ.get("BYRAG_URL") or os.environ.get("AGENT_MEMORY_BYRAG_BASE_URL")
        by_proc: Optional[subprocess.Popen] = None
        if existing:
            by_url = existing.rstrip("/")
            by_key = os.environ.get("AGENT_MEMORY_BYRAG_SERVICE_KEY") or os.environ.get("BYRAG_SERVICE_KEY") or svc_by
        else:
            if not by_rag_bin or not Path(by_rag_bin).exists():
                raise RuntimeError("Set BYRAG_URL or pass --byrag-bin pointing to byrag-mem")
            data_root = Path(tmp) / "byrag_data"
            data_root.mkdir(parents=True, exist_ok=True)
            by_url, by_key = f"http://127.0.0.1:{by_port}", svc_by
            env = os.environ.copy()
            env.update({
                "BYRAG_MEMORY_SERVICE_API_KEY": by_key, "BYRAG_MEMORY_ALLOWED_TENANTS": "*",
                "TENANT_DATA_ROOT": str(data_root), "BYRAG_MEMORY_BIND": f"127.0.0.1:{by_port}",
            })
            by_proc = subprocess.Popen([by_rag_bin], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
            deadline = time.time() + 20
            while time.time() < deadline:
                st, _, _ = http_json("GET", f"{by_url}/health", timeout=2.0)
                if st == 200:
                    break
                time.sleep(0.2)
        try:
            hdrs_by = {"x-agent-memory-service-key": by_key}
            st_h, _, _ = http_json("GET", f"{by_url}/health", headers=hdrs_by)
            assert st_h == 200, "BY_RAG server not healthy"
            tag = "byraglive"
            seed_memories(by_url, by_key, "tenant_demo", "ws_demo", "alice", tag)
            st_rt, _, _ = http_json("POST", f"{by_url}/v1/memory/retrieve", {
                "tenant_id": "tenant_demo", "workspace_id": "ws_demo",
                "queries": [{"name": "p", "kind": "read", "tier": "preferences", "user_id": "alice"}],
            }, hdrs_by)
            native_batch = st_rt == 200
            results: Dict[str, Any] = {
                "byrag_url": by_url, "native_retrieve_probe_http_status": st_rt,
                "native_retrieve_supported": native_batch,
            }
            if native_batch:
                modes = [
                    ("native_batch_1_http_call", by_url, "record"),
                    ("forced_404_fallback_fanout_over_real_byrag", by_url, "force_404"),
                ]
            else:
                modes = [
                    ("real_404_fallback_fanout", by_url, "record"),
                    ("batch_1_http_call_shim_over_real_byrag", by_url, "shim_batch"),
                ]
            for label, upstream, pmode in modes:
                proxy, proxy_url = start_proxy(upstream, pmode, by_key)
                try:
                    svc_amf, port = "amf-" + secrets.token_hex(8), free_port()
                    url = f"http://127.0.0.1:{port}"
                    proc = start_amf(binary, "byrag", port, {
                        "MEMORY_SERVICE_API_KEY": svc_amf,
                        "AGENT_MEMORY_BYRAG_BASE_URL": proxy_url,
                        "AGENT_MEMORY_BYRAG_SERVICE_KEY": by_key,
                        "AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED": "true",
                    })
                    try:
                        wait_ready(url, svc_amf, proc)
                        hdrs = {"x-agent-memory-service-key": svc_amf}
                        _, st_v, _ = http_json("GET", f"{url}/v1/memory/status", headers=hdrs)
                        proxy.reset_counts()
                        st_ctx, ctx1, _ = http_json("POST", f"{url}/v1/memory/context", context_body(tag), hdrs)
                        assert st_ctx == 200, ctx1
                        first_counts = proxy.snapshot()
                        first_calls = sum(v for k, v in first_counts.items() if k.startswith("/v1/"))
                        proxy.reset_counts()
                        samples = bench_context(url, svc_amf, tag, iterations, concurrency)
                        after = proxy.snapshot()
                        total_http = sum(v for k, v in after.items() if k.startswith("/v1/"))
                        results[label] = {
                            "upstream_http_calls_on_single_context": first_calls,
                            "avg_upstream_http_calls_per_context_in_bench": round(total_http / (iterations + 5), 3),
                            "upstream_call_breakdown_in_bench": after,
                            "backend_calls_reported": ctx1["data"]["backend_calls"],
                            "context_prefix_stable": ctx1["data"]["prefix_stable"],
                            "status_retrieve": st_v["data"].get("retrieve"),
                            "status_bulk_retrieve": st_v["data"].get("bulk_retrieve"),
                            "samples": samples,
                        }
                    finally:
                        stop_proc(proc)
                finally:
                    proxy.shutdown()
                    proxy.server_close()
            return results
        finally:
            stop_proc(by_proc)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--binary", default=str(ROOT / "target/release/amf"))
    ap.add_argument("--byrag-bin", default=os.environ.get("BYRAG_MEM_BIN", ""))
    ap.add_argument("--iterations", type=int, default=60)
    ap.add_argument("--concurrency", type=int, default=8)
    ap.add_argument("--fetch-a102-keys-from-ssh", default="")
    ap.add_argument("--skip-simple", action="store_true")
    ap.add_argument("--skip-a102", action="store_true")
    ap.add_argument("--skip-byrag", action="store_true")
    ap.add_argument("--output", default="")
    args = ap.parse_args()

    a102: dict = {
        k: os.environ[k]
        for k in ["JINA_API_KEY", "EMBEDDING_API_KEY", "DECISION_API_KEY", "MUSE_API_KEY",
                  "JINA_BASE_URL", "DECISION_API_URL", "MUSE_BASE_URL", "MUSE_MODEL", "JINA_EMBEDDING_MODEL"]
        if os.environ.get(k)
    }
    if not a102.get("JINA_API_KEY") and a102.get("EMBEDDING_API_KEY"):
        a102["JINA_API_KEY"] = a102["EMBEDDING_API_KEY"]
    if args.fetch_a102_keys_from_ssh:
        for k, v in fetch_a102_keys_via_ssh(args.fetch_a102_keys_from_ssh).items():
            a102.setdefault(k, v)

    report: Dict[str, Any] = {"generated_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()), "scenarios": {}}
    if not args.skip_simple:
        report["scenarios"]["simple_fts"] = scenario_simple_fts(args.binary, args.iterations, args.concurrency)
        print("simple_fts:", json.dumps(report["scenarios"]["simple_fts"]["samples"]), flush=True)
    if not args.skip_a102:
        report["scenarios"]["simple_a102"] = scenario_simple_a102(args.binary, args.iterations, args.concurrency, a102)
        print("simple_a102 calls:", json.dumps(report["scenarios"]["simple_a102"]["a102_direct_calls"]), flush=True)
        print("simple_a102:", json.dumps(report["scenarios"]["simple_a102"]["samples"]), flush=True)
    if not args.skip_byrag:
        report["scenarios"]["byrag"] = scenario_byrag(args.binary, args.iterations, args.concurrency, args.byrag_bin or None)
        b = report["scenarios"]["byrag"]
        print("byrag:", json.dumps({k: v["samples"] for k, v in b.items() if isinstance(v, dict) and "samples" in v}), flush=True)
        print("byrag calls:", json.dumps({k: v["avg_upstream_http_calls_per_context_in_bench"] for k, v in b.items() if isinstance(v, dict) and "samples" in v}), flush=True)

    if args.output:
        Path(args.output).write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""Hard Rust acceptance gates owned by W6:

1. `--role memory` (pure memory service process role) route surface.
2. Python `python_client_smoke.py` subprocess gate (must exit 0 with `mismatches == []`).
3. Original Python `agent_memory_lib.MemoryClient` roundtrip against real Rust `amf`
   (canonical 3-tier behavior; removed `wm`/`graph` calls through the unchanged SDK
   helpers are asserted to fail with HTTP 422 / MemoryServiceError(status_code=422)).
4. Side-by-side differential gate: shared-behavior HTTP & SDK sequences run against the
   original Python `agent_memory_service.app:create_app()` (spawned via `uvicorn` with
   `sys.executable`) AND against Rust `amf serve`, plus Rust-only 3-tier contract
   assertions (`_rust_only_three_tier_contract`) for the intentionally removed
   `wm`/`graph` tiers and canonical search-hit `data` shape (the untouched Python
   reference still implements the legacy 5-tier layout).

These tests are hermetic (temp dirs, temp ports, service-key auth, no external network).
"""

from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Any, Dict, List, Tuple

import pytest

from _helpers import python_reference_root
from _helpers import DEFAULT_SERVICE_KEY, REPO_ROOT, AmfServer, HttpClient, find_binary

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]

DIFF_KEY = "diff-internal-memory-service-key-2027"
DIFF_TENANT = "t_diff"
DIFF_WS = "ws_diff"


def _scope() -> Dict[str, str]:
    return {"tenant_id": DIFF_TENANT, "workspace_id": DIFF_WS}


def test_role_memory_cli_exposes_only_memory_routes(amf_binary: Path) -> None:
    srv = AmfServer(
        binary=amf_binary,
        auth_mode="service",
        service_key=DEFAULT_SERVICE_KEY,
        env={
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0",
        },
        args=["--role", "memory"],
    )
    try:
        c = srv.client(service_key=srv.service_key)
        assert c.get("/health").status == 200
        st = c.get("/v1/memory/status")
        assert st.status == 200, st.text
        assert st.json().get("status") == "success"
        # Pure Python memory service (`agent_memory_service/app.py`) has none of these routes.
        assert srv.client().get("/v1/agents").status == 404
        assert c.get("/v1/agents").status == 404
        assert srv.client().get("/portal/v1/me").status == 404
        assert c.get("/portal/v1/me").status == 404
        assert c.post("/v1/chat", json_body={"messages": []}).status == 404
        assert c.get("/v1/full-chain/status").status == 404
        assert c.get("/healthz").status == 404
    finally:
        srv.close()


def test_azure_embedding_provider_e2e_through_rust_server(amf_binary: Path, tmp_path: Path) -> None:
    """When EMBEDDING_PROVIDER=azure, `JinaClient` (used by LocalFileBackend vector search)
    must POST `{model: AZURE_EMBEDDING_DEPLOYMENT, input: [...]}` to `<AZURE_EMBEDDING_BASE_URL>/embeddings`
    with `Authorization: Bearer <AZURE_EMBEDDING_API_KEY>` and NO Jina `task` field (M-22/C-14).
    """
    import http.server
    import threading

    received: List[Tuple[str, str | None, Dict[str, Any]]] = []

    class _AzureMock(http.server.BaseHTTPRequestHandler):
        def log_message(self, *args):
            pass

        def do_POST(self):
            n = int(self.headers.get("content-length") or "0")
            body = json.loads(self.rfile.read(n) or b"{}")
            received.append((self.path, self.headers.get("authorization"), body))
            data = [
                {"index": i, "embedding": [0.2 * (i + 1), 0.4, 0.7]}
                for i in range(len(body.get("input") or []))
            ]
            payload = json.dumps({"object": "list", "data": data}).encode("utf-8")
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _AzureMock)
    t = threading.Thread(target=httpd.serve_forever, daemon=True)
    t.start()
    az_base = f"http://127.0.0.1:{httpd.server_address[1]}/openai/deployments/emb"
    srv = None
    try:
        srv = AmfServer(
            binary=amf_binary,
            auth_mode="service",
            service_key=DEFAULT_SERVICE_KEY,
            env={
                "EMBEDDING_PROVIDER": "azure",
                "AZURE_EMBEDDING_BASE_URL": az_base,
                "AZURE_EMBEDDING_API_KEY": "azure-e2e-secret-key",
                "AZURE_EMBEDDING_DEPLOYMENT": "emb-deploy-azure",
                "AGENT_MEMORY_VECTOR_ENABLED": "1",
            },
            args=["--role", "memory"],
        )
        c = srv.client(service_key=srv.service_key)
        w = c.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t_az",
                "workspace_id": "ws_az",
                "tier": "semantic",
                "scope": "project",
                "content": "azure vector embedding probe unique",
            },
        )
        assert w.status == 200, w.text
        time.sleep(0.2)
        s = c.post(
            "/v1/memory/search",
            json_body={
                "tenant_id": "t_az",
                "workspace_id": "ws_az",
                "query": "azure vector embedding probe unique",
                "top_k": 3,
            },
        )
        assert s.status == 200, s.text
        assert received, "server never called the configured Azure embedding endpoint"
        for path, auth, body in received:
            assert path == "/openai/deployments/emb/embeddings", path
            assert auth == "Bearer azure-e2e-secret-key", "missing/incorrect Bearer auth header"
            assert body.get("model") == "emb-deploy-azure"
            assert isinstance(body.get("input"), list)
            assert "task" not in body, f"Azure embedding request must not include task: {body}"
    finally:
        if srv is not None:
            srv.close()
        httpd.shutdown()
        httpd.server_close()


def test_python_client_smoke_subprocess_exits_zero(amf_binary: Path, tmp_path: Path) -> None:
    report_path = tmp_path / "smoke_report.json"
    script = REPO_ROOT / "sdk-compat" / "python_client_smoke.py"
    env = dict(os.environ)
    env["AMF_BIN"] = str(amf_binary)
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    proc = subprocess.run(
        [
            sys.executable,
            str(script),
            "--no-build",
            "--bin",
            str(amf_binary),
            "--report",
            str(report_path),
        ],
        cwd=str(tmp_path),
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    assert report_path.is_file(), (
        f"smoke script did not write report: rc={proc.returncode}\n"
        f"stdout={proc.stdout[-2000:]}\nstderr={proc.stderr[-2000:]}"
    )
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert "mismatches" in report and "checks" in report
    assert proc.returncode == 0, (
        f"python_client_smoke failed rc={proc.returncode}:\n"
        f"mismatches={json.dumps(report['mismatches'], ensure_ascii=False, indent=2)}\n"
        f"stderr={proc.stderr[-2000:]}"
    )
    assert report["mismatches"] == [], report["mismatches"]
    assert report["mismatch_count"] == 0
    assert all(v.get("ok") is True for v in report["checks"].values()), report["checks"]


def test_original_memory_client_roundtrip_against_rust(amf_binary: Path) -> None:
    sys.path.insert(0, str(REPO_ROOT))
    from agent_memory_lib import MemoryClient  # noqa: WPS433

    srv = AmfServer(
        binary=amf_binary,
        auth_mode="unified",
        service_key=DEFAULT_SERVICE_KEY,
        env={
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0",
            "AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1",
        },
    )
    try:
        # Unauthenticated public health check.
        assert MemoryClient(srv.base_url).health_check() is True

        base = MemoryClient(srv.base_url, api_key=DEFAULT_SERVICE_KEY).with_scope(
            tenant_id="t_sdk_rt", workspace_id="ws_sdk_rt"
        )
        alice = base.with_actor(actor_user_id="alice", actor_role="user")
        admin = base.with_actor(actor_user_id="svc_admin", actor_role="admin")

        # Preferences roundtrip.
        w_pref = alice.store_ltm_preference("alice", "favorite_language", "zh-CN")
        assert w_pref["status"] == "success"
        assert alice.retrieve_ltm_preference("alice", "favorite_language")["data"] == "zh-CN"
        prefs = alice.list_ltm_preferences("alice", limit=10)["data"]
        assert prefs.get("favorite_language") == "zh-CN"
        assert alice.memory_read(tier="preferences", user_id="alice", key="favorite_language")["data"] == "zh-CN"

        # STM roundtrip.
        assert alice.store_stm("conv_sdk_rt", 1, "first summary", user_id="alice")["status"] == "success"
        assert alice.store_stm("conv_sdk_rt", 2, "second summary", user_id="alice")["status"] == "success"
        stm = alice.retrieve_stm("conv_sdk_rt", last_k=5, user_id="alice")["data"]
        answers = [s.get("summary") for s in stm if isinstance(s, dict)]
        assert "first summary" in answers and "second summary" in answers, stm
        assert all(s.get("content") == s.get("summary") for s in stm if isinstance(s, dict)), stm

        # Removed wm tier: the unchanged Python SDK helper still sends `tier="wm"` over HTTP and
        # the Rust server rejects it with HTTP 422 (surfaced as MemoryServiceError(422)).
        from utils.exceptions import MemoryServiceError as _MSE

        with pytest.raises(_MSE) as wm_exc:
            alice.store_wm("alice", "task_sdk_rt", {"phase": "build", "n": 3}, ttl_s=300)
        assert wm_exc.value.status_code == 422, wm_exc.value
        with pytest.raises(_MSE) as wm_read_exc:
            alice.retrieve_wm("alice", "task_sdk_rt")
        assert wm_read_exc.value.status_code == 422, wm_read_exc.value

        # Canonical 3-tier preferences helpers via Python SDK.
        assert alice.store_ltm_preference("alice", "max_tokens", 15)["status"] == "success"
        assert alice.retrieve_ltm_preference("alice", "max_tokens")["data"] == 15
        prefs_all = alice.list_ltm_preferences("alice", limit=10)["data"]
        assert prefs_all.get("max_tokens") == 15 and isinstance(prefs_all.get("max_tokens"), int), prefs_all

        # Semantic write/search/get/index/stats (relationship embedded in semantic data).
        w_sem = alice.memory_write(
            tier="semantic", scope="project", target="daily",
            content="sdk_rt_semantic_marker durable architecture decision",
            metadata={"topic": "sdk_rt"},
        )
        assert w_sem["status"] == "success"
        sem_path = w_sem["data"]["path"]
        got_sem = alice.memory_get(path=sem_path)
        assert got_sem["status"] == "success" and "sdk_rt_semantic_marker" in got_sem["data"]["content"]
        assert alice.memory_get(path=sem_path, start_line=2, max_lines=2)["data"]["content"]

        w_rel = alice.memory_write(
            tier="semantic", scope="project", target="daily",
            content="sdk_rt_node uses sqlite",
            metadata={"relationship": {"subject": "sdk_rt_node", "relation": "uses", "object": "sqlite"}},
        )
        assert w_rel["status"] == "success"

        # Removed graph tier is rejected with 422 by the Rust server.
        with pytest.raises(_MSE) as graph_exc:
            alice.memory_write(
                tier="graph", scope="project", content="sdk_rt_node uses sqlite",
                metadata={"subject": "sdk_rt_node", "relation": "uses", "obj": "sqlite"},
            )
        assert graph_exc.value.status_code == 422, graph_exc.value

        s_hits = alice.memory_search(query="sdk_rt_semantic_marker", top_k=5, tiers=["semantic"])["data"]["hits"]
        assert any("sdk_rt_semantic_marker" in (h.get("snippet") or "") for h in s_hits), s_hits
        g_hits = alice.memory_search(query="sdk_rt_node", top_k=5, tiers=["semantic"])["data"]["hits"]
        assert len(g_hits) >= 1, g_hits
        assert g_hits[0]["data"]["relationship"] == {
            "subject": "sdk_rt_node",
            "relation": "uses",
            "object": "sqlite",
        }, g_hits[0]["data"]
        with pytest.raises(_MSE) as tier_exc:
            alice.memory_search(query="sdk_rt_node", top_k=5, tiers=["graph"])
        assert tier_exc.value.status_code == 422, tier_exc.value

        stats = admin.stats()["data"]
        assert stats["stm"]["count"] >= 2 and stats["preferences"]["count"] >= 2 and stats["semantic"]["count"] >= 2
        assert "wm" not in stats and "knowledge_graph" not in stats, sorted(stats.keys())
        assert stats["ltm"]["count"] == stats["preferences"]["count"] + stats["semantic"]["count"]

        rb = admin.memory_index_rebuild()
        assert rb["status"] == "success"

        status_r = requests_get_status(srv.base_url)
        assert status_r == 200

        # Client-side build_context assembled over the wire (Python SDK logic).
        ctx = alice.build_context(
            query="sdk_rt_semantic_marker",
            user_id="alice",
            conversation_id="conv_sdk_rt",
            system_prompt="You are an assistant.",
            top_k=5,
            stm_last_k=2,
        )
        assert isinstance(ctx, list) and ctx and ctx[0]["role"] == "system"
        text = ctx[0]["content"]
        assert "zh-CN" in text and "second summary" in text and "sdk_rt_semantic_marker" in text, text

        # Least-privilege checks for bare service key vs matching actor vs wrong actor.
        from utils.exceptions import MemoryServiceError

        with pytest.raises(MemoryServiceError) as exc_info:
            base.store_ltm_preference("alice", "denied_key", "x")
        assert exc_info.value.status_code == 403

        bob = base.with_actor(actor_user_id="bob", actor_role="user")
        with pytest.raises(MemoryServiceError) as exc_info:
            bob.retrieve_ltm_preference("alice", "favorite_language")
        assert exc_info.value.status_code == 403
    finally:
        srv.close()


def requests_get_status(base_url: str) -> int:
    import urllib.request

    req = urllib.request.Request(
        f"{base_url}/v1/memory/status",
        headers={"x-agent-memory-service-key": DEFAULT_SERVICE_KEY},
    )
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status
    except Exception as exc:
        return int(getattr(exc, "code", 0) or 0)


class _SpawnedPythonMemory:
    """Original Python `agent_memory_service` served by `uvicorn` on an ephemeral port."""

    def __init__(self, base_dir: Path) -> None:
        self.base_dir = base_dir.resolve()
        self.cwd = self.base_dir / "cwd"
        self.file_root = self.base_dir / "py_workspaces"
        self.cwd.mkdir(parents=True, exist_ok=True)
        self.file_root.mkdir(parents=True, exist_ok=True)
        self.port = self._free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.log_path = self.base_dir / "py_uvicorn.log"
        self._logf = open(self.log_path, "w", encoding="utf-8")
        env = dict(os.environ)
        for k in list(env):
            if k.startswith("PORTAL_") or k.startswith("AMF_"):
                env.pop(k, None)
        env.pop("DOTENV_PATH", None)
        env.update(
            {
                "PYTHONPATH": str(python_reference_root()) + os.pathsep + env.get("PYTHONPATH", ""),
                "PYTHONDONTWRITEBYTECODE": "1",
                "AGENT_MEMORY_FILE_ROOT": str(self.file_root),
                "AGENT_MEMORY_BACKEND": "file_first",
                "MEMORY_SERVICE_API_KEY": DIFF_KEY,
                "AGENT_MEMORY_SERVICE_API_KEY": DIFF_KEY,
                "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0",
                "AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1",
                "AGENT_MEMORY_VECTOR_ENABLED": "0",
                "AGENT_MEMORY_GRAPH_ENABLED": "",
                "APP_ENV": "development",
                "ENVIRONMENT": "development",
            }
        )
        self.proc = subprocess.Popen(
            [
                sys.executable,
                "-m",
                "uvicorn",
                "--factory",
                "agent_memory_service.app:create_app",
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
                "--log-level",
                "warning",
            ],
            cwd=str(self.cwd),
            env=env,
            stdout=self._logf,
            stderr=subprocess.STDOUT,
        )
        import urllib.request

        deadline = time.monotonic() + 30.0
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"Python uvicorn exited early rc={self.proc.returncode}:\n"
                    f"{self.log_path.read_text(encoding='utf-8')[-2000:]}"
                )
            try:
                with urllib.request.urlopen(f"{self.base_url}/health", timeout=1.0) as resp:
                    if resp.status == 200:
                        return
            except Exception:
                time.sleep(0.1)
        raise RuntimeError(
            f"Python uvicorn did not become ready:\n{self.log_path.read_text(encoding='utf-8')[-2000:]}"
        )

    @staticmethod
    def _free_port() -> int:
        with socket.socket() as s:
            s.bind(("127.0.0.1", 0))
            return int(s.getsockname()[1])

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=8)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self._logf.close()


def _http_json(base: str, method: str, path: str, body: Dict[str, Any] | None = None, key: str | None = DIFF_KEY) -> Tuple[int, Any]:
    import urllib.error
    import urllib.request

    data = json.dumps(body).encode("utf-8") if body is not None else None
    req = urllib.request.Request(f"{base}{path}", data=data, method=method)
    if data is not None:
        req.add_header("content-type", "application/json")
    if key is not None:
        req.add_header("x-agent-memory-service-key", key)
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            raw = resp.read().decode("utf-8")
            return resp.status, (json.loads(raw) if raw else None)
    except urllib.error.HTTPError as exc:
        raw = exc.read().decode("utf-8")
        try:
            return exc.code, json.loads(raw)
        except Exception:
            return exc.code, {"raw": raw}


def _build_diff_cases() -> List[Tuple[str, str, str, Dict[str, Any] | None, str | None]]:
    """Python-vs-Rust differential cases retained after the 3-tier refactor.

    Only behaviors shared by the untouched Python reference server and the Rust server are
    compared side by side. Removed-tier (`wm`/`graph`), canonical-`data` and bitemporal
    cases were intentionally moved to Rust-only contract assertions below.
    """
    alice_u = {"actor_user_id": "alice", "actor_role": "user"}
    alice_omit_role = {"actor_user_id": "alice"}
    bob_u = {"actor_user_id": "bob", "actor_role": "user"}
    admin_u = {"actor_role": "admin"}

    cases: List[Tuple[str, str, str, Dict[str, Any] | None, str | None]] = [
        ("health_public", "GET", "/health", None, None),
        ("status_with_key", "GET", "/v1/memory/status", None, DIFF_KEY),
        ("wrong_key_unauthorized", "POST", "/v1/memory/stats", {**_scope()}, "wrong-key"),
        ("empty_body_stats_422", "POST", "/v1/memory/stats", {}, DIFF_KEY),
        ("empty_tenant_stats_400", "POST", "/v1/memory/stats", {"tenant_id": "", "workspace_id": "w"}, DIFF_KEY),
        ("anon_stats_ok", "POST", "/v1/memory/stats", _scope(), DIFF_KEY),
        ("write_missing_tier_422", "POST", "/v1/memory/write", {**_scope(), "scope": "project", "content": "x"}, DIFF_KEY),
        ("write_bogus_tier_422", "POST", "/v1/memory/write", {**_scope(), "tier": "bogus_tier", "scope": "project", "content": "x"}, DIFF_KEY),
        ("anon_pref_write_403", "POST", "/v1/memory/write", {**_scope(), "tier": "preferences", "scope": "user", "content": "dark", "metadata": {"key": "theme", "user_id": "alice"}}, DIFF_KEY),
        ("alice_pref_write_200", "POST", "/v1/memory/write", {**_scope(), "tier": "preferences", "scope": "user", "content": "dark", "metadata": {"key": "theme", "value": "dark"}, **alice_u}, DIFF_KEY),
        ("alice_pref_read_key_200", "POST", "/v1/memory/read", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", **alice_u}, DIFF_KEY),
        ("alice_pref_omit_role_read_200", "POST", "/v1/memory/read", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", **alice_omit_role}, DIFF_KEY),
        ("bob_pref_write_200", "POST", "/v1/memory/write", {**_scope(), "tier": "preferences", "scope": "user", "content": "blue", "metadata": {"key": "color", "value": "blue"}, **bob_u}, DIFF_KEY),
        ("anon_pref_read_no_user_403", "POST", "/v1/memory/read", {**_scope(), "tier": "preferences"}, DIFF_KEY),
        ("anon_pref_read_other_403", "POST", "/v1/memory/read", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice"}, DIFF_KEY),
        ("bob_pref_read_alice_403", "POST", "/v1/memory/read", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", **bob_u}, DIFF_KEY),
        ("admin_pref_read_alice_200", "POST", "/v1/memory/read", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", **admin_u}, DIFF_KEY),
        ("pref_missing_key_422", "POST", "/v1/memory/write", {**_scope(), "tier": "preferences", "scope": "user", "content": "no key", **alice_u}, DIFF_KEY),
        ("alice_sem_write_200", "POST", "/v1/memory/write", {**_scope(), "tier": "semantic", "scope": "project", "content": "diffSemanticToken orbit velocity", "metadata": {"topic": "diff"}, **alice_u}, DIFF_KEY),
        ("wrong_target_422", "POST", "/v1/memory/write", {**_scope(), "tier": "semantic", "scope": "project", "content": "bad target", "target": "graph"}, DIFF_KEY),
        ("sem_search_top_k_0_422", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": 0}, DIFF_KEY),
        ("sem_search_top_k_neg1_422", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": -1}, DIFF_KEY),
        ("sem_search_top_k_101_422", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": 101}, DIFF_KEY),
        ("sem_search_top_k_5_200", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": 5}, DIFF_KEY),
        ("sem_search_scopes_filter_0", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": 5, "scopes": ["nonexistent_scope"]}, DIFF_KEY),
        ("sem_search_memory_kind_filter", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": 5, "memory_kinds": ["nonexistent_kind"]}, DIFF_KEY),
        ("sem_search_bad_prefix_422", "POST", "/v1/memory/search", {**_scope(), "query": "diffSemanticToken", "top_k": 5, "path_prefixes": ["../escape"]}, DIFF_KEY),
        ("sem_read_422", "POST", "/v1/memory/read", {**_scope(), "tier": "semantic", "query": "diffSemanticToken"}, DIFF_KEY),
        ("stm_write_200", "POST", "/v1/memory/write", {**_scope(), "tier": "stm", "scope": "user", "conversation_id": "conv_diff_1", "content": "diff stm round one", "metadata": {"stm_summary": {"final_answer": "diff stm round one", "round_id": 1}}, **alice_u}, DIFF_KEY),
        ("stm_read_anon_403", "POST", "/v1/memory/read", {**_scope(), "tier": "stm", "conversation_id": "conv_diff_1"}, DIFF_KEY),
        ("stm_search_anon_filtered_0", "POST", "/v1/memory/search", {**_scope(), "query": "diff stm round one", "tiers": ["stm"], "top_k": 10}, DIFF_KEY),
        ("stm_read_no_conv_422", "POST", "/v1/memory/read", {**_scope(), "tier": "stm", **admin_u}, DIFF_KEY),
        ("stm_invalid_conv_422", "POST", "/v1/memory/read", {**_scope(), "tier": "stm", "conversation_id": "../bad", **admin_u}, DIFF_KEY),
        ("get_path_traversal_422", "POST", "/v1/memory/get", {**_scope(), "path": "../outside.md", **admin_u}, DIFF_KEY),
        ("get_missing_path_404", "POST", "/v1/memory/get", {**_scope(), "path": "memory/1999-01-01.md", **admin_u}, DIFF_KEY),
        ("removed_store_route_404", "POST", "/store", _scope(), DIFF_KEY),
        ("v1_agents_not_on_memory_404", "GET", "/v1/agents", None, DIFF_KEY),
        ("rebuild_200", "POST", "/v1/memory/index/rebuild", {**_scope()}, DIFF_KEY),
        ("stats_after_writes_200", "POST", "/v1/memory/stats", {**_scope()}, DIFF_KEY),
    ]
    return cases


def _rust_only_three_tier_contract(rs_srv: AmfServer) -> None:
    """Rust-only assertions for behavior intentionally different from the legacy Python reference:
    removed `wm`/`graph` tiers (422) and the canonical `data` search-hit shape on Rust."""
    scope = _scope()

    # Removed tiers -> 422 with "Unsupported tier".
    for tier in ("wm", "graph"):
        st, body = _http_json(
            rs_srv.base_url, "POST", "/v1/memory/write",
            {**scope, "tier": tier, "scope": "user", "task_id": "wm_t1", "content": "x", "actor_user_id": "alice", "actor_role": "user"},
            DIFF_KEY,
        )
        assert st == 422 and "Unsupported tier" in json.dumps(body), (tier, st, body)
        st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/read", {**scope, "tier": tier, "user_id": "alice", "actor_user_id": "alice", "actor_role": "user"}, DIFF_KEY)
        assert st == 422 and "Unsupported tier" in json.dumps(body), (tier, st, body)
        st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/search", {**scope, "query": "diffSemanticToken", "tiers": [tier], "top_k": 5}, DIFF_KEY)
        assert st == 422, (tier, st, body)
    for target in ("wm", "graph"):
        st, body = _http_json(
            rs_srv.base_url, "POST", "/v1/memory/write",
            {**scope, "tier": "semantic", "scope": "project", "content": "bad target", "target": target},
            DIFF_KEY,
        )
        assert st == 422, (target, st, body)
    # task_id is accepted on canonical writes and never routes to wm.
    st, body = _http_json(
        rs_srv.base_url, "POST", "/v1/memory/write",
        {**scope, "tier": "semantic", "scope": "project", "content": "diffSemanticToken task_id accepted", "task_id": "legacy_tid"},
        DIFF_KEY,
    )
    assert st == 200, (st, body)

    st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/stats", scope, DIFF_KEY)
    assert st == 200, (st, body)
    stats = body["data"]
    for k in ("preferences", "semantic", "stm", "ltm", "entries", "file_first"):
        assert k in stats, (k, sorted(stats.keys()))
    assert "wm" not in stats and "knowledge_graph" not in stats, sorted(stats.keys())

    # Canonical data shape on Rust search hits (3 tiers).
    st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/search", {**scope, "query": "diffSemanticToken", "tiers": ["semantic"], "top_k": 5}, DIFF_KEY)
    assert st == 200, (st, body)
    sem_hits = body["data"]["hits"]
    assert sem_hits, body
    assert set(sem_hits[0]["data"].keys()) == {
        "text", "category", "tags", "importance", "source", "user_id", "occurred_at",
        "valid_from", "valid_until", "recorded_at", "created_at", "expires_at",
        "supersedes", "relationship", "entry_id",
    }, sem_hits[0]["data"]

    st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/search", {**scope, "query": "diff stm round one", "tiers": ["stm"], "top_k": 10, "actor_user_id": "alice", "actor_role": "user"}, DIFF_KEY)
    assert st == 200, (st, body)
    stm_hits = body["data"]["hits"]
    assert stm_hits, body
    assert set(stm_hits[0]["data"].keys()) == {
        "summary", "content", "covers_from_turn", "covers_to_turn", "round_id",
        "conversation_id", "key_points", "occurred_at", "occurred_from", "occurred_to",
        "recorded_at", "created_at", "expires_at", "relationship", "entry_id",
    }, stm_hits[0]["data"]

    st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/search", {**scope, "query": "theme", "tiers": ["preferences"], "top_k": 10, "actor_user_id": "alice", "actor_role": "user"}, DIFF_KEY)
    assert st == 200, (st, body)
    pref_hits = body["data"]["hits"]
    assert pref_hits, body
    assert set(pref_hits[0]["data"].keys()) == {
        "key", "value", "type", "user_id", "valid_from", "valid_until",
        "recorded_at", "created_at", "updated_at", "expires_at", "entry_id",
    }, pref_hits[0]["data"]

    # /read stm returns canonical 15-key items (metadata is NOT inside them).
    st, body = _http_json(rs_srv.base_url, "POST", "/v1/memory/read", {**scope, "tier": "stm", "conversation_id": "conv_diff_1", "user_id": "alice", "actor_user_id": "alice", "actor_role": "user"}, DIFF_KEY)
    assert st == 200, (st, body)
    items = body["data"]
    assert isinstance(items, list) and items, body
    assert set(items[0].keys()) == {
        "summary", "content", "covers_from_turn", "covers_to_turn", "round_id",
        "conversation_id", "key_points", "occurred_at", "occurred_from", "occurred_to",
        "recorded_at", "created_at", "expires_at", "relationship", "entry_id",
    }, items[0]


def test_side_by_side_differential_python_vs_rust(amf_binary: Path, tmp_path: Path) -> None:
    """Run identical HTTP cases + original `MemoryClient` calls against Python's real
    `uvicorn` memory service and Rust `amf serve --role memory` for behaviors retained in
    parity, then assert Rust-only 3-tier contract behavior for the intentionally removed
    `wm`/`graph` tiers and canonical `data` search-hit shape.
    """
    py_root = tmp_path / "py_backend"
    rs_root = tmp_path / "rs_backend"
    py_root.mkdir(parents=True, exist_ok=True)
    py_srv = _SpawnedPythonMemory(py_root)

    rs_srv = AmfServer(
        binary=amf_binary,
        auth_mode="service",
        service_key=DIFF_KEY,
        production=False,
        env={
            "AGENT_MEMORY_FILE_ROOT": str(rs_root.resolve()),
            "MEMORY_SERVICE_API_KEY": DIFF_KEY,
            "AGENT_MEMORY_SERVICE_API_KEY": DIFF_KEY,
            "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0",
            "AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1",
            "AGENT_MEMORY_VECTOR_ENABLED": "0",
            "AGENT_MEMORY_GRAPH_ENABLED": "",
        },
        args=["--role", "memory"],
    )

    # Test code must not leave repo root dirty even if this test fails.
    repo_runtime = REPO_ROOT / ".runtime"
    runtime_existed_before = repo_runtime.exists()

    try:
        # 1. Run deterministic HTTP differential sequence on shared-behavior cases.
        cases = _build_diff_cases()
        diffs: List[str] = []

        # Canonical semantic daily file path (`memory/<UTC date>.md`) for `get` comparisons.
        sem_file = f"memory/{time.strftime('%Y-%m-%d', time.gmtime())}.md"

        for label, method, path, body, key in cases:
            if label == "get_missing_path_404":
                # Before traversal check, also compare get on the semantic file written above,
                # with exact content slicing & line-range rules.
                for get_label, gb in [
                    ("get_sem_admin", {**_scope(), "path": sem_file, **{"actor_role": "admin"}}),
                    ("get_sem_anon", {**_scope(), "path": sem_file}),
                    ("get_sem_range", {**_scope(), "path": sem_file, "start_line": 2, "max_lines": 1, "actor_role": "admin"}),
                    ("get_sem_start_zero_422", {**_scope(), "path": sem_file, "start_line": 0, "actor_role": "admin"}),
                ]:
                    ps, pb = _http_json(py_srv.base_url, "POST", "/v1/memory/get", gb, DIFF_KEY)
                    rs_st, rb = _http_json(rs_srv.base_url, "POST", "/v1/memory/get", gb, DIFF_KEY)
                    _record_diff(diffs, get_label, ps, pb, rs_st, rb)

                # Private preference get: Rust stores preferences under a canonical hashed
                # path, so compare the status behavior of `/get` on a missing canonical path
                # (404 on both) and private `/read` isolation (403 for anon/bob, 200 for owner/admin).
                for get_label, gb in [
                    ("get_private_anon_403", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice"}),
                    ("get_private_bob_403", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", "actor_user_id": "bob", "actor_role": "user"}),
                    ("get_private_owner_200", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", "actor_user_id": "alice", "actor_role": "user"}),
                    ("get_private_admin_200", {**_scope(), "tier": "preferences", "key": "theme", "user_id": "alice", "actor_role": "admin"}),
                ]:
                    ps, pb = _http_json(py_srv.base_url, "POST", "/v1/memory/read", gb, DIFF_KEY)
                    rs_st, rb = _http_json(rs_srv.base_url, "POST", "/v1/memory/read", gb, DIFF_KEY)
                    _record_diff(diffs, get_label, ps, pb, rs_st, rb)
                continue

            ps, pb = _http_json(py_srv.base_url, method, path, body, key)
            rs_st, rb = _http_json(rs_srv.base_url, method, path, body, key)
            # Rust-only relaxed rules: /read with query (semantic) 422 detail differs; status compared.
            _record_diff(diffs, label, ps, pb, rs_st, rb)

        # 2. Rust-only 3-tier contract: removed tiers + canonical data shape.
        _rust_only_three_tier_contract(rs_srv)

        # 3. Original Python MemoryClient calls against BOTH servers (shared-behavior subset).
        sys.path.insert(0, str(REPO_ROOT))
        from agent_memory_lib import MemoryClient
        from utils.exceptions import MemoryServiceError

        sdk_cases: List[Tuple[str, Any]] = []
        for tag, url in (("py", py_srv.base_url), ("rs", rs_srv.base_url)):
            base_c = MemoryClient(url, api_key=DIFF_KEY).with_scope(tenant_id="t_sdk_diff", workspace_id="ws_sdk_diff")
            alice_c = base_c.with_actor(actor_user_id="alice", actor_role="user")
            admin_c = base_c.with_actor(actor_user_id="svc", actor_role="admin")
            results: Dict[str, Any] = {}
            results["health_check"] = base_c.health_check()
            results["pref_write"] = alice_c.store_ltm_preference("alice", "sdk_lang", "zh-CN")["status"]
            results["pref_read"] = alice_c.retrieve_ltm_preference("alice", "sdk_lang")["data"]
            prefs_list = alice_c.list_ltm_preferences("alice", limit=5)["data"]
            results["pref_list_has_sdk_lang"] = isinstance(prefs_list, dict) and prefs_list.get("sdk_lang") == "zh-CN"
            alice_c.store_stm("sdk_conv_1", 1, "sdk stm summary alpha", user_id="alice")
            results["stm_read_count"] = len(alice_c.retrieve_stm("sdk_conv_1", last_k=5, user_id="alice")["data"])
            alice_c.memory_write(tier="semantic", scope="project", target="daily", content="sdk_unique_fact_phoenix migration complete")
            sem_hits = alice_c.memory_search(query="sdk_unique_fact_phoenix", top_k=5, tiers=["semantic"])["data"]["hits"]
            results["sem_hits_paths"] = sorted({h["path"] for h in sem_hits})
            results["sem_hits_count"] = len(sem_hits)
            if sem_hits:
                g = alice_c.memory_get(path=sem_hits[0]["path"])["data"]
                results["sem_get_contains"] = "sdk_unique_fact_phoenix" in g["content"]
            results["stats_counts"] = {
                k: admin_c.stats()["data"][k]["count"]
                for k in ("stm", "ltm")
            }
            try:
                base_c.store_ltm_preference("alice", "denied", "x")
                results["anon_pref_write_status"] = 200
            except MemoryServiceError as exc:
                results["anon_pref_write_status"] = exc.status_code
            bob_c = base_c.with_actor(actor_user_id="bob", actor_role="user")
            results["bob_search_private_hits"] = len(bob_c.memory_search(query="sdk stm summary alpha", tiers=["stm"], top_k=5)["data"]["hits"])
            # Removed tiers: both SDK helpers are rejected by the Rust server with 422.
            for label, fn in (
                ("store_wm_status", lambda: alice_c.store_wm("alice", "sdk_wm_1", {"state": "running"}, ttl_s=120)),
                ("retrieve_wm_status", lambda: alice_c.retrieve_wm("alice", "sdk_wm_1")),
                ("graph_write_status", lambda: alice_c.memory_write(tier="graph", scope="project", content="Alpha depends_on Beta", metadata={"subject": "Alpha", "relation": "depends_on", "obj": "Beta"})),
                ("graph_search_status", lambda: alice_c.memory_search(query="Alpha depends_on Beta", top_k=5, tiers=["graph"])),
            ):
                try:
                    fn()
                    results[label] = 200
                except MemoryServiceError as exc:
                    results[label] = exc.status_code
            sdk_cases.append((tag, results))

        sdk_py = sdk_cases[0][1]
        sdk_rs = sdk_cases[1][1]
        # Shared-behavior SDK results must match exactly.
        shared_keys = [
            "health_check", "pref_write", "pref_read", "pref_list_has_sdk_lang",
            "stm_read_count", "sem_hits_paths", "sem_hits_count", "sem_get_contains",
            "anon_pref_write_status", "bob_search_private_hits",
        ]
        for key in shared_keys:
            if sdk_py[key] != sdk_rs[key]:
                diffs.append(f"SDK {key}: py={json.dumps(sdk_py[key], ensure_ascii=False)} != rs={json.dumps(sdk_rs[key], ensure_ascii=False)}")
        # Rust-only 3-tier SDK contract: removed tiers rejected with 422; stats have no wm.
        for label in ("store_wm_status", "retrieve_wm_status", "graph_write_status", "graph_search_status"):
            assert sdk_rs[label] == 422, (label, sdk_rs[label])
        rs_stats = _http_json(
            rs_srv.base_url, "POST", "/v1/memory/stats",
            {"tenant_id": "t_sdk_diff", "workspace_id": "ws_sdk_diff"}, DIFF_KEY,
        )[1]["data"]
        assert "wm" not in rs_stats and "knowledge_graph" not in rs_stats, sorted(rs_stats.keys())
        assert rs_stats["semantic"]["count"] >= 1 and rs_stats["preferences"]["count"] >= 1, rs_stats
        assert sdk_rs["stats_counts"]["stm"] >= 1 and sdk_rs["stats_counts"]["ltm"] == rs_stats["ltm"]["count"]

        assert sdk_py["health_check"] is True and sdk_rs["health_check"] is True

        assert diffs == [], "Python vs Rust differential mismatches:\n" + "\n".join(diffs)
        assert not runtime_existed_before and not repo_runtime.exists(), "test created .runtime in repo root"
    finally:
        rs_srv.close()
        py_srv.close()


def _record_diff(
    diffs: List[str],
    label: str,
    ps: int,
    pb: Any,
    rs_st: int,
    rb: Any,
) -> None:
    if ps != rs_st:
        diffs.append(f"{label}: status py={ps} ({json.dumps(pb, ensure_ascii=False)[:240]}) != rs={rs_st} ({json.dumps(rb, ensure_ascii=False)[:240]})")
        return
    if ps == 404:
        # Both return 404 Not Found (FastAPI default detail string vs empty body for unmatched routes).
        return
    if ps == 422:
        # Python `app.py` + `file_first.py` raises HTTPException(422, detail:str) for domain validation
        # and Pydantic list[dict] for missing required fields. Status 422 is mandatory; when Python's
        # detail is a Pydantic missing-field list, Rust should also return `loc` entries (M-01).
        if not (isinstance(pb, dict) and isinstance(pb.get("detail"), list)):
            return
        py_locs = sorted(tuple(d.get("loc", [])) for d in pb["detail"] if isinstance(d, dict))
        rs_detail = rb.get("detail") if isinstance(rb, dict) else None
        if isinstance(rs_detail, list):
            rs_locs = sorted(tuple(d.get("loc", [])) for d in rs_detail if isinstance(d, dict))
        else:
            rs_locs = []
        if py_locs != rs_locs and py_locs:
            diffs.append(f"{label}: 422 detail loc mismatch py={py_locs} rs={json.dumps(rs_detail)[:200]}")
        return
    if ps != 200:
        return

    # Semantic payload comparison by endpoint.
    def extract(obj: Any, is_py: bool) -> Any:
        if label.startswith("health"):
            return obj.get("status") if isinstance(obj, dict) else None
        if label.startswith("status"):
            d = obj.get("data") or {}
            return {
                "backend": d.get("backend"),
                "has_file_root": bool(d.get("file_root")),
            }
        d = obj.get("data") if isinstance(obj, dict) else None
        if label.startswith("stats") or label == "anon_stats_ok":
            # Status codes match; stats payload shape intentionally differs (Rust reports
            # 3-tier canonical counts without `wm`/`knowledge_graph`). See
            # `_rust_only_three_tier_contract` for the Rust-only stats assertions.
            return None
        if "pref_" in label and "_read" in label or label.startswith("stm_read"):
            # Private read values must match EXACTLY on shared-behavior cases.
            return d
        if "search" in label:
            hits = (d or {}).get("hits") or []
            return sorted([(h.get("path"), h.get("line"), h.get("snippet"), h.get("tier"), h.get("memory_kind")) for h in hits])
        if label.startswith("get_"):
            d = d if isinstance(d, dict) else {}
            content = d.get("content") or ""
            body_lines = [ln for ln in content.splitlines() if not ln.startswith("<!-- am:entry")]
            return {"path": d.get("path"), "body": "\n".join(body_lines)}
        if label == "rebuild_200":
            return isinstance(d, dict) and d.get("status") == "success"
        # Write responses: deterministic `path` + `line_start` (relative paths use Python's safe_path_part hashes).
        if isinstance(d, dict) and "path" in d:
            return {"path": d["path"], "line_start": d.get("line_start")}
        return d

    cp = extract(pb, True)
    cr = extract(rb, False)
    if cp != cr:
        diffs.append(f"{label}: payload diff\n  py={json.dumps(cp, ensure_ascii=False)[:600]}\n  rs={json.dumps(cr, ensure_ascii=False)[:600]}")

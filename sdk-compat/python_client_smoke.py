#!/usr/bin/env python3
"""Black-box smoke test: Python `agent_memory_lib.MemoryClient` <-> Rust `amf serve` (simple profile).

Runs all 13 required methods against a temporary Rust server (isolated cwd with `.runtime`,
`AGENT_MEMORY_FILE_ROOT`, and `PORTAL_AUTH_DB` all under a TemporaryDirectory), plus probes
service-key `with_actor` and JWT `x-workspace-id` header edge cases and records exact contract
mismatches into a JSON report without modifying Python source files.

Usage:
    python3 sdk-compat/python_client_smoke.py [--release] [--report /tmp/amf_python_client_smoke.json]
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Dict, List

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

import requests  # noqa: E402

from agent_memory_lib import MemoryClient  # noqa: E402
from utils.exceptions import MemoryServiceError  # noqa: E402

JWT_SECRET = "sdk-smoke-jwt-secret-0123456789abcdef"
SERVICE_KEY = "sdk-smoke-internal-service-key"


def b64u(raw: bytes) -> str:
    return base64.urlsafe_b64encode(raw).rstrip(b"=").decode("ascii")


def make_jwt(sub: str, tenant_id: str, workspace_id: str | None = None, role: str = "user") -> str:
    header = b64u(json.dumps({"alg": "HS256", "typ": "JWT"}).encode())
    claims: Dict[str, Any] = {
        "sub": sub,
        "tenant_id": tenant_id,
        "role": role,
        "aud": "portal",
        "iat": int(time.time()),
        "exp": int(time.time()) + 3600,
    }
    if workspace_id:
        claims["workspace_id"] = workspace_id
    payload = b64u(json.dumps(claims).encode())
    sig = b64u(hmac.new(JWT_SECRET.encode(), f"{header}.{payload}".encode(), hashlib.sha256).digest())
    return f"{header}.{payload}.{sig}"


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class RunningAmf:
    def __init__(self, binary: Path, port: int, cwd: Path, file_root: Path) -> None:
        self.binary = binary
        self.port = port
        self.cwd = cwd
        self.file_root = file_root
        self.base_url = f"http://127.0.0.1:{port}"
        self.log_path = cwd / "server.log"
        runtime = cwd / ".runtime"
        runtime.mkdir(parents=True, exist_ok=True)
        portal_cfg = {
            "workspaces": {"tenant_smoke": {"ws_smoke": {"owner": "alice"}}},
            "workspace_members": {"tenant_smoke": {"ws_smoke": [{"user_id": "alice", "role": "owner"}]}},
        }
        (runtime / "portal_config.json").write_text(json.dumps(portal_cfg), encoding="utf-8")

        env = dict(os.environ)
        env.update(
            {
                "AMF_HOST": "127.0.0.1",
                "AMF_PORT": str(port),
                "AMF_PROFILE": "simple",
                "AMF_AUTH_MODE": "unified",
                "AGENT_MEMORY_FILE_ROOT": str(file_root),
                "PORTAL_CONFIG_PATH": str(runtime / "portal_config.json"),
                "PORTAL_AUTH_DB": str(runtime / "portal_auth.db"),
                "PORTAL_AUTH_DB_PATH": str(runtime / "portal_auth.db"),
                "PORTAL_USAGE_DB": str(runtime / "usage.db"),
                "USAGE_DB": str(runtime / "usage.db"),
                "AUTH_JWT_SECRET": JWT_SECRET,
                "AUTH_JWT_ALG": "HS256",
                "AUTH_JWT_AUDIENCE": "portal",
                "MEMORY_SERVICE_API_KEY": SERVICE_KEY,
                "AGENT_MEMORY_SERVICE_API_KEY": SERVICE_KEY,
                "AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1",
                "AGENT_MEMORY_VECTOR_ENABLED": "0",
                "CONTEXT_PLANNER_ENABLED": "0",
                "MEMORY_DISTILL_ENABLED": "0",
                "PORTAL_WORKSPACE_RBAC_STRICT": "0",
                "APP_ENV": "development",
                "ENVIRONMENT": "development",
            }
        )
        self._log = open(self.log_path, "w", encoding="utf-8")
        self.proc = subprocess.Popen(
            [
                str(binary),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(port),
                "--profile",
                "simple",
                "--auth-mode",
                "unified",
            ],
            cwd=str(cwd),
            env=env,
            stdout=self._log,
            stderr=subprocess.STDOUT,
        )

    def wait_ready(self, timeout: float = 30.0) -> None:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"amf serve exited rc={self.proc.returncode}: {self.log_path.read_text()[-2000:]}")
            try:
                r = requests.get(
                    f"{self.base_url}/health",
                    headers={"x-agent-memory-service-key": SERVICE_KEY},
                    timeout=1.0,
                )
                if r.status_code == 200:
                    return
            except Exception:
                pass
            time.sleep(0.1)
        raise TimeoutError(f"amf serve did not become healthy; logs: {self.log_path.read_text()[-2000:]}")

    def close(self) -> None:
        if self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=5)
        self._log.close()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--release", action="store_true", help="Use/build release binaries")
    parser.add_argument("--build", action="store_true", default=True, help="Run `cargo build --bin amf` first")
    parser.add_argument("--no-build", dest="build", action="store_false")
    parser.add_argument("--report", default="/tmp/amf_python_client_smoke_report.json")
    args = parser.parse_args()

    target_dir = "release" if args.release else "debug"
    amf_bin = ROOT / "target" / target_dir / "amf"
    if args.build or not amf_bin.is_file():
        cmd = ["cargo", "build", "--bin", "amf"]
        if args.release:
            cmd.append("--release")
        subprocess.run(cmd, cwd=str(ROOT), check=True, timeout=900)

    report: Dict[str, Any] = {"checks": {}, "mismatches": [], "mismatch_count": 0}
    mismatches: List[Dict[str, Any]] = report["mismatches"]

    with tempfile.TemporaryDirectory(prefix="amf-py-sdk-smoke-") as tmp:
        tmp_path = Path(tmp)
        cwd = tmp_path / "cwd"
        cwd.mkdir(parents=True)
        file_root = tmp_path / "workspaces"
        file_root.mkdir(parents=True)
        port = free_port()
        server = RunningAmf(amf_bin, port, cwd, file_root)
        try:
            server.wait_ready()

            # Service-key client scoped to tenant/workspace (with_actor not used so Rust's
            # server-derived actor="service" authorizes private-tier writes via user_id).
            svc = MemoryClient(
                server.base_url,
                api_key=SERVICE_KEY,
                tenant_id="tenant_smoke",
                workspace_id="ws_smoke",
            )

            def check(name: str, fn: Callable[[], Any], verify: Callable[[Any], bool] | None = None) -> Any:
                try:
                    out = fn()
                    if verify and not verify(out):
                        report["checks"][name] = {"ok": False, "reason": "verify_failed", "result": out}
                        return out
                    report["checks"][name] = {"ok": True, "result": out}
                    return out
                except Exception as exc:
                    report["checks"][name] = {
                        "ok": False,
                        "error_type": type(exc).__name__,
                        "error": str(exc),
                        "details": getattr(exc, "details", None),
                    }
                    return None

            conv_id = "conv_sdk_smoke_1"
            wm_task = "task_sdk_smoke_1"

            check("memory_write", lambda: svc.memory_write(
                tier="semantic", scope="project", target="daily",
                content="Saturn runtime smoke fact: launch window is 2027-05-01",
                metadata={"topic": "saturn_smoke"},
            ), lambda r: isinstance(r, dict) and r.get("status") == "success")

            search_res = check("memory_search", lambda: svc.memory_search(query="Saturn", top_k=5, tiers=["semantic"]),
                               lambda r: len(r.get("data", {}).get("hits", [])) >= 1)
            hits = (search_res or {}).get("data", {}).get("hits", [])
            path = hits[0]["path"] if hits else "memory/2099-01-01.md"

            check("memory_read", lambda: svc.memory_read(tier="preferences", user_id="alice", key="lang"),
                  lambda r: r.get("status") == "success")

            check("memory_get", lambda: svc.memory_get(path=path, start_line=1, max_lines=20),
                  lambda r: r.get("status") == "success" and "Saturn" in json.dumps(r.get("data"), ensure_ascii=False))

            check("store_stm", lambda: svc.store_stm(conv_id, 1, "Saturn checkpoint summary", user_id="alice"),
                  lambda r: r.get("status") == "success")
            check("retrieve_stm", lambda: svc.retrieve_stm(conv_id, last_k=5, user_id="alice"),
                  lambda r: any("Saturn checkpoint" in json.dumps(x, ensure_ascii=False) for x in (r.get("data") or [])))

            check("store_wm", lambda: svc.store_wm("alice", wm_task, {"step": 1, "status": "running"}, ttl_s=300),
                  lambda r: r.get("status") == "success")
            check("retrieve_wm", lambda: svc.retrieve_wm("alice", wm_task),
                  lambda r: isinstance(r.get("data"), dict) and r["data"].get("step") == 1)

            check("store_ltm_preference", lambda: svc.store_ltm_preference("alice", "lang", "zh-CN"),
                  lambda r: r.get("status") == "success")
            check("retrieve_ltm_preference", lambda: svc.retrieve_ltm_preference("alice", "lang"),
                  lambda r: r.get("data") == "zh-CN")
            check("list_ltm_preferences", lambda: svc.list_ltm_preferences("alice", limit=20),
                  lambda r: isinstance(r.get("data"), dict) and r["data"].get("lang") == "zh-CN")

            check("memory_index_rebuild", lambda: svc.memory_index_rebuild(),
                  lambda r: r.get("status") == "success")
            check("stats", lambda: svc.stats(),
                  lambda r: isinstance(r.get("data"), dict))
            check("build_context", lambda: svc.build_context(
                query="Saturn", user_id="alice", conversation_id=conv_id, top_k=5,
            ), lambda r: isinstance(r, list) and r and r[0].get("role") == "system" and len(r[0].get("content", "")) > 0)

            # Contract probes (non-fatal for smoke exit code; recorded for integrator):

            # Mismatch A: Python distill worker uses `MemoryClient(base_url).with_actor(actor_user_id=job.user_id, actor_role='user')`
            # with a service key. Python memory service accepts explicit `actor_user_id` with service key; Rust `amf-api`
            # rejects client-supplied actor_user_id != "service" with 403 even when principal has service key.
            try:
                svc_actor = MemoryClient(
                    server.base_url,
                    api_key=SERVICE_KEY,
                    tenant_id="tenant_smoke",
                    workspace_id="ws_smoke",
                    actor_user_id="bob_sdk_probe",
                    actor_role="user",
                )
                svc_actor.memory_write(
                    tier="stm", scope="conversation", conversation_id="conv_actor_probe",
                    content="actor probe", metadata={"user_id": "bob_sdk_probe"},
                )
            except MemoryServiceError as exc:
                mismatches.append({
                    "id": "service_key_actor_override_403",
                    "severity": "high_for_python_worker_client",
                    "python_sdk_call": "MemoryClient(url, api_key=..., actor_user_id=<user>, actor_role='user').memory_write(...) (used by scripts/memory_distill_worker.py)",
                    "rust_server_status": exc.status_code,
                    "rust_server_detail": (exc.details or {}).get("response") if isinstance(exc.details, dict) else str(exc),
                    "python_behavior": "agent_memory_service/app.py passes actor_user_id/actor_role from body to orchestrator; `_is_privileged` allows private-tier owner assignment.",
                    "rust_behavior": "crates/amf-api/src/lib.rs `sanitize_client_actor_fields` rejects actor_user_id != principal.sub (which is literal 'service' for service-key auth) with HTTP 403.",
                    "workaround_verified": "Send user ownership via `user_id` and `metadata.user_id` with service key and omit `actor_user_id`/`actor_role` (Rust derives role='service', which is privileged in the store).",
                })

            # Mismatch B: Service-key `retrieve_stm(conv_id)` with user_id=None returns [] even though STM exists for alice.
            stm_none_user = svc.retrieve_stm(conv_id)
            if not stm_none_user.get("data"):
                mismatches.append({
                    "id": "service_key_stm_read_without_user_id_empty",
                    "severity": "medium",
                    "python_sdk_call": "svc_memory_client_with_service_key.retrieve_stm(conversation_id)",
                    "python_sdk_wire_payload": {"tier": "stm", "conversation_id": conv_id, "user_id": None, "limit": 15},
                    "rust_response_data": stm_none_user.get("data"),
                    "expected_python_behavior": "Python orchestrator sets user_id=None with no actor (service token -> role default 'user' actor_user_id='' in local orchestrator); in service-key direct payload caller passes user_id explicitly. With user_id populated (retrieve_stm(..., user_id='alice')) Rust returns the item.",
                    "actual_behavior": "With service key, amf-api `scope_service_body` sets actor_user_id='service' and read_handler leaves user_id null when omitted, so `resolve_private_owner` binds to principal actor `'service'` and misses entries owned by other users.",
                })

            # Mismatch C: Python JWT client using per-call `workspace_id=` kwarg without setting `self.workspace_id` fails 400 Missing header.
            jwt_no_ws = MemoryClient(
                server.base_url,
                access_token=make_jwt("alice", "tenant_smoke", None),
            )
            try:
                jwt_no_ws.memory_write(
                    tier="semantic", scope="project", content="jwt kwarg workspace probe",
                    tenant_id="tenant_smoke", workspace_id="ws_smoke",
                )
            except MemoryServiceError as exc:
                mismbug_fixed = (exc.status_code == 400)
                if mismbug_fixed:
                    mismatches.append({
                        "id": "jwt_per_call_workspace_id_ignores_header",
                        "severity": "medium",
                        "python_sdk_call": "MemoryClient(url, access_token=jwt_without_ws).memory_write(..., workspace_id='ws_x')",
                        "rust_server_status": exc.status_code,
                        "rust_server_detail": (exc.details or {}).get("response") if isinstance(exc.details, dict) else str(exc),
                        "python_sdk_cause": "`MemoryClient._request` only sets `x-workspace-id` from `self.workspace_id` and ignores `payload['workspace_id']` for the header; Rust `amf-api` requires `x-workspace-id` header when JWT has no `workspace_id` claim.",
                        "note": "When server auth or `MemoryClient(..., workspace_id=...)` / `.with_scope(...)` sets `self.workspace_id`, Rust sends `x-workspace-id` and writes succeed.",
                    })

            # Mismatch D: JWT `with_actor(actor_user_id='bob')` or privileged roles override ownership on reads.
            # Note: Python `with_actor` populates `actor_user_id` in body, which `amf-api` rejects for non-self identities.
            jwt_alice = MemoryClient(
                server.base_url, access_token=make_jwt("alice", "tenant_smoke", "ws_smoke"),
                workspace_id="ws_smoke",
            )
            try:
                other = jwt_alice.with_actor(actor_user_id="bob_other", actor_role="user")
                other.memory_read(tier="preferences", user_id="bob_other")
            except MemoryServiceError as exc:
                mismatches.append({
                    "id": "jwt_with_actor_impersonation_forbidden",
                    "severity": "informational_security_policy",
                    "python_sdk_call": "jwt_client_with_actor_other_user",
                    "rust_server_status": exc.status_code,
                    "rust_detail": (exc.details or {}).get("response") if isinstance(exc.details, dict) else str(exc),
                    "explanation": "Rust deliberately forbids `actor_user_id != JWT sub` and privileged `role='service'` for JWT callers. Python service permits body-level actor overrides. Users must pass a JWT for the target user rather than `with_actor` overrides.",
                })

        finally:
            server_proc_cleanup = server
            server_proc_cleanup.close()

    # Store failure details after removing tempdir path dependence if needed.
    report["mismatch_count"] = len(mismatches)
    out_path = Path(args.report)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

    failed = {k: v for k, v in report["checks"].items() if not v.get("ok")}
    print(f"Python MemoryClient required checks: {len(report['checks']) - len(failed)}/{len(report['checks'])} passed")
    for name, data in report["checks"].items():
        status = "PASS" if data.get("ok") else "FAIL"
        print(f"  [{status}] {name}")
    print(f"Recorded contract mismatches/probes: {len(mismatches)} (report: {out_path})")
    for m in mismatches:
        print(f"  - {m['id']}: {m.get('rust_server_detail') or m.get('rust_server_status') or m.get('explanation') or ''}")

    return 0 if not failed else 1


if __name__ == "__main__":
    raise SystemExit(main())

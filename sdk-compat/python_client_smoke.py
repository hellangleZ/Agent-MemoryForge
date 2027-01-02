#!/usr/bin/env python3
"""Black-box smoke test: Python `agent_memory_lib.MemoryClient` <-> Rust `amf serve` (simple profile).

Spawns a temporary Rust `amf` server (isolated cwd with `.runtime`, `AGENT_MEMORY_FILE_ROOT`, and
`PORTAL_AUTH_DB` all under a TemporaryDirectory) and exercises Python's original `MemoryClient`
using the SAME valid calling conventions required by the Python memory service:

- `with_scope(tenant_id=..., workspace_id=...)` + `with_actor(actor_user_id=..., actor_role="user")`
  (or `actor_role="admin"` for explicit internal privileged checks).
- Service key WITHOUT actor is least-privilege (`role="user"`, no `actor_user_id`): private-tier
  writes for another user are denied (403) and private search hits are not returned.
- JWT callers pass `access_token` plus scoped `tenant_id`/`workspace_id` (so `x-workspace-id` is sent);
  `PORTAL_CONFIG_PATH` seeds workspace membership for `alice` and `bob`.

Every failed check is recorded in `report["mismatches"]`.
Exit code is `1` when `mismatches` is non-empty (`--allow-mismatches` restores diagnostic exit 0).

Stdout receives the full JSON report (`checks`, `mismatches`, `mismatch_count`, `ok`); progress lines
go to stderr. `--report` also writes the report to disk.

Usage:
    python3 sdk-compat/python_client_smoke.py [--release] [--bin /path/to/amf] [--report out.json]
"""
from __future__ import annotations

import argparse
import base64
import hashlib
import hmac
import json
import os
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


def _status_of(fn: Callable[[], Any]) -> int:
    """Return the HTTP status code produced by a MemoryClient call (200 on success)
    or the error status code (e.g. 422 / MemoryServiceError.status_code) on rejection."""
    try:
        fn()
        return 200
    except Exception as exc:
        code = getattr(exc, "status_code", None)
        if code is None:
            code = getattr(getattr(exc, "response", None), "status_code", None)
        return int(code or 0)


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
            "workspace_members": {
                "tenant_smoke": {
                    "ws_smoke": [
                        {"user_id": "alice", "role": "owner"},
                        {"user_id": "bob", "role": "member"},
                    ]
                }
            },
        }
        self.portal_cfg_path = runtime / "portal_config.json"
        self.portal_cfg_path.write_text(json.dumps(portal_cfg), encoding="utf-8")

        env = dict(os.environ)
        for k in ("DOTENV_PATH", "AMF_GATEWAY_UPSTREAM", "RUST_LOG"):
            env.pop(k, None)
        env.update(
            {
                "AMF_HOST": "127.0.0.1",
                "AMF_PORT": str(port),
                "AMF_PROFILE": "simple",
                "AMF_AUTH_MODE": "unified",
                "AGENT_MEMORY_FILE_ROOT": str(file_root),
                "PORTAL_CONFIG_PATH": str(self.portal_cfg_path),
                "PORTAL_AUTH_DB": str(runtime / "portal_auth.db"),
                "PORTAL_AUTH_DB_PATH": str(runtime / "portal_auth.db"),
                "PORTAL_USAGE_DB": str(runtime / "usage.db"),
                "USAGE_DB": str(runtime / "usage.db"),
                "AUTH_JWT_SECRET": JWT_SECRET,
                "AUTH_JWT_ALG": "HS256",
                "AUTH_JWT_AUDIENCE": "portal",
                "MEMORY_SERVICE_API_KEY": SERVICE_KEY,
                "AGENT_MEMORY_SERVICE_API_KEY": SERVICE_KEY,
                "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0",
                "AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1",
                "AGENT_MEMORY_VECTOR_ENABLED": "0",
                "CONTEXT_PLANNER_ENABLED": "0",
                "MEMORY_DISTILL_ENABLED": "0",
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
                raise RuntimeError(
                    f"amf serve exited rc={self.proc.returncode}: "
                    f"{self.log_path.read_text(encoding='utf-8')[-2000:]}"
                )
            try:
                r = requests.get(f"{self.base_url}/health", timeout=1.0)
                if r.status_code == 200:
                    return
            except Exception:
                pass
            time.sleep(0.1)
        raise TimeoutError(
            f"amf serve did not become healthy; logs: "
            f"{self.log_path.read_text(encoding='utf-8')[-2000:]}"
        )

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
    parser = argparse.ArgumentParser(description="Python MemoryClient smoke gate against Rust amf")
    parser.add_argument("--release", action="store_true", help="Use release target directory")
    parser.add_argument(
        "--build",
        action="store_true",
        help="Force `cargo build --bin amf` before running (default: build only if binary missing)",
    )
    parser.add_argument("--no-build", action="store_true", help="Never run cargo build")
    parser.add_argument(
        "--bin",
        default=os.environ.get("AMF_BIN"),
        help="Path to amf binary (default: $AMF_BIN or target/<profile>/amf)",
    )
    parser.add_argument("--report", default="/tmp/amf_python_client_smoke_report.json")
    parser.add_argument(
        "--allow-mismatches",
        action="store_true",
        help="Diagnostic mode: exit 0 on contract mismatches",
    )
    args = parser.parse_args()

    target_dir = "release" if args.release else "debug"
    amf_bin = Path(args.bin).expanduser().resolve() if args.bin else ROOT / "target" / target_dir / "amf"
    need_build = not args.no_build and (args.build or not amf_bin.is_file())
    if need_build:
        cmd = ["cargo", "build", "-p", "amf-server", "--bin", "amf"]
        if args.release:
            cmd.append("--release")
        print(f"Running: {' '.join(cmd)}", file=sys.stderr)
        subprocess.run(cmd, cwd=str(ROOT), check=True, timeout=900)
    if not amf_bin.is_file():
        print(f"error: amf binary not found at {amf_bin} (build it first or drop --no-build)", file=sys.stderr)
        return 1

    report: Dict[str, Any] = {"checks": {}, "mismatches": [], "mismatch_count": 0, "ok": False}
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

            def check(
                name: str,
                fn: Callable[[], Any],
                verify: Callable[[Any], bool],
            ) -> Any:
                try:
                    out = fn()
                    ok = bool(verify(out))
                    entry: Dict[str, Any] = {"ok": ok}
                    if not ok:
                        entry["reason"] = "verify_failed"
                        entry["result"] = out
                    report["checks"][name] = entry
                    if ok:
                        return out
                except Exception as exc:
                    out = None
                    report["checks"][name] = {
                        "ok": False,
                        "error_type": type(exc).__name__,
                        "status_code": getattr(exc, "status_code", None),
                        "error": str(exc),
                        "details": getattr(exc, "details", None),
                    }
                mismatches.append({"id": name, "failure": dict(report["checks"][name])})
                return None

            # 1. Public unauthenticated health check (Python memory service /health is public).
            check(
                "health_check_no_auth",
                lambda: MemoryClient(server.base_url).health_check(),
                lambda r: r is True,
            )

            # 2. Valid Python-original service-key clients: scope + explicit actor.
            svc_base = MemoryClient(server.base_url, api_key=SERVICE_KEY).with_scope(
                tenant_id="tenant_smoke", workspace_id="ws_smoke"
            )
            alice = svc_base.with_actor(actor_user_id="alice", actor_role="user")
            admin = svc_base.with_actor(actor_user_id="service-admin", actor_role="admin")

            conv_id = "conv_sdk_smoke_1"
            wm_task = "task_sdk_smoke_1"

            check(
                "memory_write",
                lambda: alice.memory_write(
                    tier="semantic",
                    scope="project",
                    target="daily",
                    content="Saturn runtime smoke fact: launch window is 2027-05-01",
                    metadata={"topic": "saturn_smoke"},
                ),
                lambda r: isinstance(r, dict) and r.get("status") == "success",
            )

            search_res = check(
                "memory_search",
                lambda: alice.memory_search(query="Saturn", top_k=5, tiers=["semantic"]),
                lambda r: len(r.get("data", {}).get("hits", [])) >= 1,
            )
            hits = (search_res or {}).get("data", {}).get("hits", [])
            path = hits[0]["path"] if hits else "memory/2099-01-01.md"

            check(
                "memory_get",
                lambda: alice.memory_get(path=path, start_line=1, max_lines=20),
                lambda r: r.get("status") == "success"
                and "Saturn" in json.dumps(r.get("data"), ensure_ascii=False),
            )

            check(
                "store_stm",
                lambda: alice.store_stm(conv_id, 1, "Saturn checkpoint summary", user_id="alice"),
                lambda r: r.get("status") == "success",
            )
            check(
                "retrieve_stm",
                lambda: alice.retrieve_stm(conv_id, last_k=5, user_id="alice"),
                lambda r: any(
                    "Saturn checkpoint" in json.dumps(x, ensure_ascii=False)
                    for x in (r.get("data") or [])
                )
                and all(
                    isinstance(x, dict)
                    and {
                        "summary", "content", "covers_from_turn", "covers_to_turn",
                        "round_id", "conversation_id", "key_points", "occurred_at",
                        "occurred_from", "occurred_to", "recorded_at", "created_at",
                        "expires_at", "relationship", "entry_id",
                    }
                    <= set(x.keys())
                    for x in (r.get("data") or [])
                ),
            )
            def _raw_stm_exclude_recent():
                # Python MemoryClient.memory_read has no exclude_recent_turns kwarg; exercise the
                # server-side 3-tier parameter directly via HTTP with Alice's service-key actor headers.
                url = f"{server.base_url.rstrip('/')}/v1/memory/read"
                payload = {
                    "tenant_id": "tenant_smoke",
                    "workspace_id": "ws_smoke",
                    "tier": "stm",
                    "conversation_id": conv_id,
                    "user_id": "alice",
                    "actor_user_id": "alice",
                    "actor_role": "user",
                    "exclude_recent_turns": 1,
                }
                resp = requests.post(
                    url,
                    json=payload,
                    headers={"x-agent-memory-service-key": SERVICE_KEY, "x-workspace-id": "ws_smoke"},
                    timeout=10,
                )
                if resp.status_code != 200:
                    raise MemoryServiceError(f"HTTP {resp.status_code}: {resp.text[:200]}")
                return resp.json()

            check(
                "stm_exclude_recent_turns_read",
                _raw_stm_exclude_recent,
                lambda r: r.get("status") == "success" and isinstance(r.get("data"), list),
            )

            # The removed `wm` tier: SDK helpers now fail with HTTP 422 (no wm memory tier).
            check(
                "store_wm_rejected_422",
                lambda: _status_of(
                    lambda: alice.store_wm("alice", wm_task, {"step": 1, "status": "running"}, ttl_s=300)
                ),
                lambda code: code == 422,
            )
            check(
                "retrieve_wm_rejected_422",
                lambda: _status_of(lambda: alice.retrieve_wm("alice", wm_task)),
                lambda code: code == 422,
            )

            # 3-tier canonical semantic `data` input via generic memory_write.
            def _write_canonical_semantic() -> Any:
                return alice.memory_write(
                    tier="semantic",
                    scope="project",
                    target="daily",
                    content="Canonical JSON semantic fact: release train every Thursday",
                    metadata={"source": "sdk_smoke", "tags": ["release"], "importance": 0.85},
                )

            check(
                "canonical_semantic_write",
                _write_canonical_semantic,
                lambda r: isinstance(r, dict) and r.get("status") == "success",
            )
            canonical_hits = (
                (check(
                    "canonical_semantic_search",
                    lambda: alice.memory_search(query="release train every Thursday", top_k=5, tiers=["semantic"]),
                    lambda r: len(r.get("data", {}).get("hits", [])) >= 1,
                ) or {}).get("data", {}).get("hits", [])
            )
            if canonical_hits:
                hit_data = canonical_hits[0].get("data") or {}
                check(
                    "canonical_semantic_data_keys",
                    lambda: hit_data,
                    lambda d: isinstance(d, dict)
                    and {
                        "text", "category", "tags", "importance", "source", "user_id",
                        "occurred_at", "valid_from", "valid_until", "recorded_at",
                        "created_at", "expires_at", "supersedes", "relationship", "entry_id",
                    }
                    <= set(d.keys()),
                )
            check(
                "removed_graph_tier_rejected_422",
                lambda: _status_of(
                    lambda: alice.memory_write(
                        tier="graph",
                        scope="project",
                        content="service_graph_node uses db",
                        metadata={"subject": "service_graph_node", "relation": "uses", "obj": "db"},
                    )
                ),
                lambda code: code == 422,
            )
            check(
                "removed_graph_search_rejected_422",
                lambda: _status_of(lambda: alice.memory_search(query="service_graph_node", top_k=5, tiers=["graph"])),
                lambda code: code == 422,
            )

            check(
                "store_ltm_preference",
                lambda: alice.store_ltm_preference("alice", "lang", "zh-CN"),
                lambda r: r.get("status") == "success",
            )
            check(
                "retrieve_ltm_preference",
                lambda: alice.retrieve_ltm_preference("alice", "lang"),
                lambda r: r.get("data") == "zh-CN",
            )
            check(
                "memory_read",
                lambda: alice.memory_read(tier="preferences", user_id="alice", key="lang"),
                lambda r: r.get("status") == "success" and r.get("data") == "zh-CN",
            )
            check(
                "list_ltm_preferences",
                lambda: alice.list_ltm_preferences("alice", limit=20),
                lambda r: isinstance(r.get("data"), dict) and r["data"].get("lang") == "zh-CN",
            )

            # 3. Bare service key (no actor) is least-privilege: cannot write private for a user
            # and search does not return private STM hits.
            def _anon_write_status() -> int:
                try:
                    svc_base.store_ltm_preference("alice", "anon_forbidden", "nope")
                    return 200
                except MemoryServiceError as exc:
                    return int(exc.status_code or 0)

            check(
                "bare_service_key_private_write_denied",
                _anon_write_status,
                lambda code: code == 403,
            )
            check(
                "bare_service_key_private_search_filtered",
                lambda: svc_base.memory_search(query="Saturn checkpoint", top_k=10, tiers=["stm"]),
                lambda r: r.get("status") == "success" and not (r.get("data", {}).get("hits") or []),
            )

            # 4. Service key WITH explicit actor_user_id + actor_role="user" (Python worker convention).
            bob_svc = svc_base.with_actor(actor_user_id="bob", actor_role="user")
            check(
                "service_key_actor_override_write",
                lambda: bob_svc.store_stm("conv_bob_1", 1, "Bob private checkpoint", user_id="bob"),
                lambda r: r.get("status") == "success",
            )
            check(
                "service_key_actor_override_read_own",
                lambda: bob_svc.retrieve_stm("conv_bob_1", last_k=5, user_id="bob"),
                lambda r: any("Bob private" in json.dumps(x, ensure_ascii=False) for x in (r.get("data") or [])),
            )

            # 5. Admin service-key caller can read private entries across users.
            check(
                "admin_role_can_read_user_pref",
                lambda: admin.retrieve_ltm_preference("alice", "lang"),
                lambda r: r.get("data") == "zh-CN",
            )

            # 6. Remaining MemoryClient methods on valid scoped clients.
            check(
                "memory_index_rebuild",
                lambda: admin.memory_index_rebuild(),
                lambda r: r.get("status") == "success",
            )
            check(
                "stats",
                lambda: admin.stats(),
                lambda r: isinstance(r.get("data"), dict)
                and {"preferences", "semantic", "stm", "ltm", "entries", "file_first"}
                <= set(r["data"].keys())
                and "wm" not in r["data"]
                and "knowledge_graph" not in r["data"],
            )
            check(
                "build_context",
                lambda: alice.build_context(
                    query="Saturn", user_id="alice", conversation_id=conv_id, top_k=5
                ),
                lambda r: isinstance(r, list)
                and r
                and r[0].get("role") == "system"
                and len(r[0].get("content", "")) > 0,
            )

            # 7. JWT callers: scoped workspace_id sets `x-workspace-id` header; `ws_smoke` membership
            # is configured in `PORTAL_CONFIG_PATH` above.
            jwt_alice = MemoryClient(
                server.base_url,
                access_token=make_jwt("alice", "tenant_smoke", "ws_smoke"),
                tenant_id="tenant_smoke",
                workspace_id="ws_smoke",
            )
            check(
                "jwt_scoped_semantic_write",
                lambda: jwt_alice.memory_write(
                    tier="semantic",
                    scope="project",
                    target="daily",
                    content="jwt_alice_scoped_semantic_token moon base",
                ),
                lambda r: r.get("status") == "success",
            )
            check(
                "jwt_scoped_pref_roundtrip",
                lambda: (
                    jwt_alice.store_ltm_preference("alice", "jwt_theme", "dark"),
                    jwt_alice.retrieve_ltm_preference("alice", "jwt_theme"),
                ),
                lambda pair: pair[0].get("status") == "success" and pair[1].get("data") == "dark",
            )

            def _jwt_cross_user_status() -> int:
                try:
                    jwt_alice.memory_read(tier="preferences", user_id="bob", key="lang")
                    return 200
                except MemoryServiceError as exc:
                    return int(exc.status_code or 0)

            check(
                "jwt_cross_user_private_read_forbidden",
                _jwt_cross_user_status,
                lambda code: code == 403,
            )
        finally:
            server.close()

    report["mismatch_count"] = len(mismatches)
    report["ok"] = not mismatches
    out_path = Path(args.report)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

    for name, data in report["checks"].items():
        status = "PASS" if data.get("ok") else "FAIL"
        print(f"[{status}] {name}", file=sys.stderr)
    print(
        f"Python MemoryClient smoke: {sum(1 for v in report['checks'].values() if v.get('ok'))}/{len(report['checks'])} "
        f"passed; mismatches={len(mismatches)} (report: {out_path})",
        file=sys.stderr,
    )
    print(json.dumps(report, ensure_ascii=False, indent=2))

    if mismatches and not args.allow_mismatches:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

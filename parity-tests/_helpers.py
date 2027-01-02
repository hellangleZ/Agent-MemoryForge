"""Hermetic helpers for black-box HTTP parity tests.

Uses Python 3 stdlib only (http.client, socketserver, subprocess, sqlite3) plus
pytest for fixtures/marks. Never imports the Python application under test.
"""

from __future__ import annotations

import atexit
import base64
import functools
import fnmatch
import hashlib
import hmac
import http.client
import http.server
import json
import os
import re
import secrets
import shutil
import signal
import socket
import socketserver
import struct
import subprocess
import tempfile
import threading
import time
import urllib.parse
import uuid
from pathlib import Path
from typing import Any, Callable, Dict, Iterable, List, Optional, Sequence, Tuple

REPO_ROOT = Path(__file__).resolve().parents[1]
REF_COMMIT = "9496a6886f540cdf664d5613d3d67e9a45519343"


@functools.cache
def python_reference_root() -> Path:
    """Export the last Python server for cross-language tests only, without network access."""
    if override := os.environ.get("AMF_PYTHON_SRC_ROOT"):
        root = Path(override).resolve()
        if not (root / "agent_memory_service/app.py").is_file():
            raise ValueError(f"Missing Python reference service in {root}")
        return root

    revision = "c4c2f3015e5a1372c2d9eb0b3aa77c0f6369ea7e"
    tmp = tempfile.TemporaryDirectory(prefix="amf-python-reference-")
    atexit.register(tmp.cleanup)
    root = Path(tmp.name)
    with tempfile.TemporaryFile() as archive:
        subprocess.run(
            ["git", "archive", revision, "agent_memory_service", "agent_runtime",
             "agent_memory_framework", "agent_memory_lib", "config", "utils",
             "conversation_value_filter.py", "scripts"],
            cwd=REPO_ROOT, stdout=archive, check=True,
        )
        archive.seek(0)
        subprocess.run(["tar", "-xf", "-", "-C", str(root)], stdin=archive, check=True)
    return root


DEFAULT_JWT_SECRET = "test-jwt-secret-parity-0123456789abcdef"
DEFAULT_REFRESH_SECRET = "test-refresh-hash-secret-parity-abcdef"
DEFAULT_SECRETS_KEY = "test-portal-secrets-key-distinct-xyz"
DEFAULT_SERVICE_KEY = "test-internal-memory-service-key"
DEFAULT_ADMIN_USER = "admin"
DEFAULT_ADMIN_PASSWORD = "AdminPass123!"
DEFAULT_ADMIN_TENANT = "admin"


# ---------------------------------------------------------------------------
# Binary discovery & optional build
# ---------------------------------------------------------------------------


def _cargo_binary() -> Optional[str]:
    found = shutil.which("cargo")
    if found:
        return found
    fallback = Path.home() / ".cargo" / "bin" / "cargo"
    return str(fallback) if fallback.is_file() else None


def find_binary(name: str) -> Optional[Path]:
    env_key = f"AMF_{name.upper().replace('-', '_')}_BIN"
    explicit = os.environ.get(env_key)
    if not explicit and name == "amf-distill-worker":
        explicit = os.environ.get("AMF_DISTILL_WORKER_BIN")
    if not explicit and os.environ.get("AMF_BIN"):
        explicit = os.environ.get("AMF_BIN") if name == "amf" else None
    if explicit:
        p = Path(explicit).expanduser().resolve()
        if p.is_file() and os.access(p, os.X_OK):
            return p
    for candidate in (
        REPO_ROOT / "target" / "release" / name,
        REPO_ROOT / "target" / "debug" / name,
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    which = shutil.which(name)
    return Path(which) if which else None


def ensure_amf_binary() -> Path:
    existing = find_binary("amf")
    if existing is not None:
        return existing
    if os.environ.get("AMF_PARITY_SKIP_BUILD", "").strip() in {"1", "true", "yes"}:
        raise AssertionError(
            "target/release/amf is not built and AMF_PARITY_SKIP_BUILD=1; "
            "run `cargo build --release --locked -p amf-server` first."
        )
    cargo = _cargo_binary()
    if cargo is None:
        raise AssertionError("cargo is not installed; cannot build target/release/amf")
    subprocess.run(
        [cargo, "build", "--release", "--locked", "-p", "amf-server", "--bin", "amf"],
        cwd=str(REPO_ROOT),
        check=True,
        timeout=600,
    )
    built = find_binary("amf")
    if built is None:
        raise AssertionError("cargo build succeeded but target/release/amf is missing")
    return built


def has_distill_worker() -> bool:
    return find_binary("amf-distill-worker") is not None


# ---------------------------------------------------------------------------
# Ephemeral ports & HTTP client (stdlib http.client)
# ---------------------------------------------------------------------------


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class HTTPResponse:
    def __init__(self, status: int, headers: Iterable[Tuple[str, str]], body: bytes) -> None:
        self.status = status
        self.headers_list = list(headers)
        self.headers: Dict[str, str] = {}
        for k, v in self.headers_list:
            self.headers[k.lower()] = v
        self.body = body

    def get_all(self, name: str) -> List[str]:
        return [v for k, v in self.headers_list if k.lower() == name.lower()]

    @property
    def text(self) -> str:
        return self.body.decode("utf-8", errors="replace")

    def json(self) -> Any:
        return json.loads(self.body.decode("utf-8"))

    def __repr__(self) -> str:
        return f"<HTTPResponse {self.status} {self.text[:200]!r}>"


def parse_set_cookie(header_value: str) -> Tuple[str, str, Dict[str, Any]]:
    parts = header_value.split(";")
    first = parts[0].strip()
    name, _, value = first.partition("=")
    attrs: Dict[str, Any] = {}
    for p in parts[1:]:
        p = p.strip()
        if not p:
            continue
        k, sep, v = p.partition("=")
        attrs[k.strip().lower()] = v.strip() if sep else True
    return name.strip(), value, attrs


class HttpClient:
    """Cookie-aware HTTP client over stdlib http.client."""

    def __init__(self, base_url: str, default_headers: Optional[Dict[str, str]] = None) -> None:
        self.base_url = base_url.rstrip("/")
        parsed = urllib.parse.urlsplit(self.base_url)
        self.host = parsed.hostname or "127.0.0.1"
        self.port = parsed.port or 80
        self.default_headers = dict(default_headers or {})
        self.cookies: Dict[str, str] = {}

    def request(
        self,
        method: str,
        path: str,
        *,
        json_body: Any = None,
        data: Any = None,
        headers: Optional[Dict[str, str]] = None,
        timeout: float = 15.0,
        use_cookies: bool = True,
    ) -> HTTPResponse:
        hdrs = dict(self.default_headers)
        if headers:
            for k, v in headers.items():
                for existing in list(hdrs):
                    if existing.lower() == k.lower():
                        hdrs.pop(existing, None)
                if v is not None:
                    hdrs[k] = v

        body_bytes: Optional[bytes] = None
        has_ct = any(k.lower() == "content-type" for k in hdrs)
        if json_body is not None:
            body_bytes = json.dumps(json_body, ensure_ascii=False).encode("utf-8")
            if not has_ct:
                hdrs["Content-Type"] = "application/json"
        elif isinstance(data, bytes):
            body_bytes = data
        elif isinstance(data, str):
            body_bytes = data.encode("utf-8")
        elif isinstance(data, dict):
            body_bytes = urllib.parse.urlencode(data).encode("utf-8")
            if not has_ct:
                hdrs["Content-Type"] = "application/x-www-form-urlencoded"

        if use_cookies and self.cookies and not any(k.lower() == "cookie" for k in hdrs):
            hdrs["Cookie"] = "; ".join(f"{k}={v}" for k, v in self.cookies.items())
        if body_bytes is not None and not any(k.lower() == "content-length" for k in hdrs):
            hdrs["Content-Length"] = str(len(body_bytes))

        conn = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
        try:
            conn.request(method.upper(), path, body=body_bytes, headers=hdrs)
            resp = conn.getresponse()
            raw_body = resp.read()
            hlist = resp.getheaders()
            for hk, hv in hlist:
                if hk.lower() == "set-cookie" and use_cookies:
                    cname, cval, attrs = parse_set_cookie(hv)
                    max_age = attrs.get("max-age")
                    expired = False
                    if max_age is not None:
                        try:
                            expired = int(max_age) <= 0
                        except ValueError:
                            pass
                    if expired or cval == "":
                        self.cookies.pop(cname, None)
                    else:
                        self.cookies[cname] = cval
            return HTTPResponse(resp.status, hlist, raw_body)
        finally:
            conn.close()

    def get(self, path: str, **kw: Any) -> HTTPResponse:
        return self.request("GET", path, **kw)

    def post(self, path: str, **kw: Any) -> HTTPResponse:
        return self.request("POST", path, **kw)

    def put(self, path: str, **kw: Any) -> HTTPResponse:
        return self.request("PUT", path, **kw)

    def patch(self, path: str, **kw: Any) -> HTTPResponse:
        return self.request("PATCH", path, **kw)

    def delete(self, path: str, **kw: Any) -> HTTPResponse:
        return self.request("DELETE", path, **kw)

    def options(self, path: str, **kw: Any) -> HTTPResponse:
        return self.request("OPTIONS", path, **kw)

    def stream_sse(
        self,
        method: str,
        path: str,
        *,
        json_body: Any = None,
        headers: Optional[Dict[str, str]] = None,
        timeout: float = 30.0,
        max_events: int = 500,
        max_seconds: Optional[float] = 15.0,
    ) -> Tuple[int, Dict[str, str], List[Dict[str, Any]], str]:
        """Open an SSE request and read events until the stream ends or a cap is hit."""
        hdrs = dict(self.default_headers)
        if headers:
            for k, v in headers.items():
                for existing in list(hdrs):
                    if existing.lower() == k.lower():
                        hdrs.pop(existing, None)
                if v is not None:
                    hdrs[k] = v
        hdrs.setdefault("Accept", "text/event-stream")
        body = None
        if json_body is not None:
            body = json.dumps(json_body, ensure_ascii=False).encode("utf-8")
            hdrs.setdefault("Content-Type", "application/json")
        if self.cookies and not any(k.lower() == "cookie" for k in hdrs):
            hdrs["Cookie"] = "; ".join(f"{k}={v}" for k, v in self.cookies.items())

        conn = http.client.HTTPConnection(self.host, self.port, timeout=timeout)
        try:
            conn.request(method.upper(), path, body=body, headers=hdrs)
            resp = conn.getresponse()
            status = resp.status
            hdict = {k.lower(): v for k, v in resp.getheaders()}
            ctype = hdict.get("content-type", "")
            if "text/event-stream" not in ctype.lower():
                raw = resp.read()
                return status, hdict, [], raw.decode("utf-8", errors="replace")

            events: List[Dict[str, Any]] = []
            raw_lines: List[str] = []
            cur_event: Optional[str] = None
            cur_data: List[str] = []
            deadline = (time.monotonic() + max_seconds) if max_seconds is not None else None
            done_seen = False

            def _flush() -> bool:
                nonlocal cur_event, cur_data, done_seen
                if cur_event is not None or cur_data:
                    data_str = "\n".join(cur_data)
                    try:
                        parsed: Any = json.loads(data_str) if data_str else {}
                    except Exception:
                        parsed = {"raw": data_str}
                    ev_name = cur_event or "message"
                    events.append({"event": ev_name, "data": parsed, "raw_data": data_str})
                    if ev_name == "done":
                        done_seen = True
                cur_event = None
                cur_data = []
                return done_seen

            buf = b""
            try:
                while len(events) < max_events:
                    if deadline is not None and time.monotonic() > deadline:
                        break
                    chunk = resp.read1(4096)
                    if not chunk:
                        break
                    buf += chunk
                    while b"\n" in buf:
                        line_b, buf = buf.split(b"\n", 1)
                        line = line_b.rstrip(b"\r").decode("utf-8", errors="replace")
                        raw_lines.append(line)
                        if line == "":
                            _flush()
                            if done_seen:
                                break
                        elif line.startswith(":"):
                            continue
                        elif line.startswith("event:"):
                            cur_event = line[6:].strip()
                        elif line.startswith("data:"):
                            cur_data.append(line[5:].lstrip())
                    if done_seen:
                        break
            except (socket.timeout, TimeoutError):
                pass
            finally:
                if cur_event is not None or cur_data:
                    _flush()
            return status, hdict, events, "\n".join(raw_lines)
        finally:
            try:
                conn.close()
            except Exception:
                pass


# ---------------------------------------------------------------------------
# JWT helpers (HS256 stdlib)
# ---------------------------------------------------------------------------


def b64url_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).decode("ascii").rstrip("=")


def make_jwt(
    claims: Dict[str, Any],
    *,
    secret: str = DEFAULT_JWT_SECRET,
    alg: str = "HS256",
) -> str:
    if alg != "HS256":
        raise ValueError("test helper supports HS256 only")
    now = int(time.time())
    payload: Dict[str, Any] = {
        "iat": now,
        "exp": now + 3600,
        "aud": "portal",
        "jti": uuid.uuid4().hex,
    }
    payload.update(claims)
    header = {"alg": "HS256", "typ": "JWT"}
    signing = (
        b64url_encode(json.dumps(header, separators=(",", ":")).encode("utf-8"))
        + "."
        + b64url_encode(json.dumps(payload, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
    ).encode("ascii")
    sig = hmac.new(secret.encode("utf-8"), signing, hashlib.sha256).digest()
    return signing.decode("ascii") + "." + b64url_encode(sig)


def decode_jwt_claims(token: str) -> Dict[str, Any]:
    parts = token.split(".")
    if len(parts) != 3:
        raise AssertionError(f"not a JWT: {token!r}")
    s = parts[1] + "=" * (-len(parts[1]) % 4)
    return json.loads(base64.urlsafe_b64decode(s.encode("ascii")).decode("utf-8"))


# ---------------------------------------------------------------------------
# Rust server subprocess wrapper
# ---------------------------------------------------------------------------


ENV_DENY_PREFIXES = (
    "OPENAI_",
    "AZURE_OPENAI_",
    "AZURE_EMBEDDING_",
    "EMBEDDING_",
    "MEMORY_DISTILL_",
    "CONTEXT_PLANNER_",
    "JINA_",
    "MUSE_",
    "DECISION_",
    "RERANK_",
    "AGENT_MEMORY_BYRAG",
)
ENV_DENY_EXACT = {
    "LLM_PROVIDER",
    "MCP_ENABLED",
    "MCP_STDIO_COMMAND",
    "MCP_STDIO_ARGS",
    "MCP_NAMESPACE",
    "AGENT_MEMORY_MCP_SERVERS",
    "AGENT_MEMORY_MCP_STDIO",
    "AGENT_MEMORY_MCP_CONFIG",
    "DOTENV_PATH",
    "MEMORY_SERVICE_API_KEY",
    "AGENT_MEMORY_SERVICE_API_KEY",
    "AUTH_JWT_SECRET",
    "AUTH_JWT_ALG",
    "AUTH_JWT_AUDIENCE",
    "AUTH_REFRESH_TOKEN_HASH_SECRET",
    "PORTAL_SECRETS_KEY",
    "AGENT_GATEWAY_API_KEY",
    "PORTAL_SIGNUP_ENABLED",
    "APP_ENV",
    "ENVIRONMENT",
    "AMF_PROFILE",
    "AMF_BACKEND",
    "AMF_AUTH_MODE",
    "AMF_CONFIG",
    "AMF_GATEWAY_UPSTREAM",
    "AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV",
    "AGENT_MEMORY_BACKEND",
    "NEO4J_HTTP_BASE_URL",
    "LLM_API_STYLE",
    "OPENAI_API_STYLE",
}


def clean_base_env() -> Dict[str, str]:
    out: Dict[str, str] = {}
    for k, v in os.environ.items():
        if k in ENV_DENY_EXACT or any(k.startswith(p) for p in ENV_DENY_PREFIXES):
            continue
        if k.startswith("PORTAL_") or k.startswith("LOGIN_RATE_LIMIT") or k.startswith("AUTH_"):
            continue
        if k in {"REDIS_HOST", "REDIS_PORT", "REDIS_DB", "AMF_BOOTSTRAP_ADMIN_USERNAME", "AMF_BOOTSTRAP_ADMIN_PASSWORD", "AMF_BOOTSTRAP_ADMIN_TENANT"}:
            continue
        out[k] = v
    out["PATH"] = os.environ.get("PATH", "/usr/bin:/bin") + ":" + str(Path.home() / ".cargo" / "bin")
    out["PYTHONDONTWRITEBYTECODE"] = "1"
    out["NO_COLOR"] = "1"
    return out


def _pick_healthy_probe(
    client: HttpClient,
    service_key: Optional[str],
    bearer: Optional[str],
) -> Tuple[Optional[int], str, str]:
    hdrs: Dict[str, str] = {}
    if service_key:
        hdrs["x-agent-memory-service-key"] = service_key
    if bearer:
        hdrs["Authorization"] = f"Bearer {bearer}"
    last = "connection refused"
    for path in ("/health", "/healthz", "/v1/memory/status", "/portal/v1/me"):
        try:
            r = client.get(path, headers=hdrs, timeout=1.5, use_cookies=False)
            return r.status, path, r.text[:300]
        except Exception as exc:
            last = f"{type(exc).__name__}: {exc}"
    return None, "", f"unreachable ({last})"


class AmfServer:
    """Manages one `amf serve` child process in its own temp working directory."""

    def __init__(
        self,
        *,
        binary: Optional[Path] = None,
        auth_mode: str = "unified",
        service_key: Optional[str] = DEFAULT_SERVICE_KEY,
        jwt_secret: str = DEFAULT_JWT_SECRET,
        signup_enabled: bool = True,
        bootstrap_admin: bool = True,
        admin_username: str = DEFAULT_ADMIN_USER,
        admin_password: str = DEFAULT_ADMIN_PASSWORD,
        admin_tenant: str = DEFAULT_ADMIN_TENANT,
        production: bool = False,
        env: Optional[Dict[str, Any]] = None,
        args: Optional[Sequence[str]] = None,
        profile: str = "simple",
        name: str = "amf",
        expect_boot: bool = True,
        startup_timeout: float = 30.0,
        probe_bearer: Optional[str] = None,
        reset_runtime: bool = False,
        portal_config: Optional[Dict[str, Any]] = None,
    ) -> None:
        self.binary = Path(binary) if binary is not None else ensure_amf_binary()
        self.tmpdir = Path(tempfile.mkdtemp(prefix="amf-parity-"))
        self.workdir = self.tmpdir / "cwd"
        self.workdir.mkdir(parents=True, exist_ok=True)
        self.file_root = self.tmpdir / "workspaces"
        self.file_root.mkdir(parents=True, exist_ok=True)
        self.runtime_dir = self.workdir / ".runtime"
        if reset_runtime and self.runtime_dir.exists():
            shutil.rmtree(self.runtime_dir)
        if portal_config is not None:
            self.runtime_dir.mkdir(parents=True, exist_ok=True)
            (self.runtime_dir / "portal_config.json").write_text(
                json.dumps(portal_config, ensure_ascii=False), encoding="utf-8"
            )
        self.name = name
        self.port = free_port()
        self.base_url = f"http://127.0.0.1:{self.port}"
        self.auth_mode = auth_mode
        self.service_key = service_key
        self.jwt_secret = jwt_secret
        self.probe_bearer = probe_bearer or make_jwt(
            {"sub": "probe", "tenant_id": admin_tenant, "role": "admin"},
            secret=jwt_secret,
        )
        self._procs: List[subprocess.Popen] = []
        self._log_files: List[Any] = []
        self.proc: Optional[subprocess.Popen] = None
        self.log_path = self.tmpdir / "server.log"
        self.admin_username = admin_username
        self.admin_password = admin_password
        self.admin_tenant = admin_tenant

        base_env = clean_base_env()
        base_env.update(
            {
                "AMF_HOST": "127.0.0.1",
                "AMF_PORT": str(self.port),
                "AGENT_MEMORY_FILE_ROOT": str(self.file_root),
                "PORTAL_CONFIG_PATH": str(self.runtime_dir / "portal_config.json"),
                "PORTAL_AUTH_DB": str(self.runtime_dir / "portal_auth.db"),
                "PORTAL_AUTH_DB_PATH": str(self.runtime_dir / "portal_auth.db"),
                "USAGE_DB": str(self.runtime_dir / "usage.db"),
                "PORTAL_USAGE_DB": str(self.runtime_dir / "usage.db"),
                "AUTH_JWT_SECRET": jwt_secret,
                "AUTH_JWT_ALG": "HS256",
                "AUTH_JWT_AUDIENCE": "portal",
                "AUTH_REFRESH_TOKEN_HASH_SECRET": DEFAULT_REFRESH_SECRET,
                "PORTAL_SECRETS_KEY": DEFAULT_SECRETS_KEY,
                "PORTAL_SIGNUP_ENABLED": "1" if signup_enabled else "0",
                "LOGIN_RATE_LIMIT_DISABLED": "1",
                "AGENT_MEMORY_VECTOR_ENABLED": "0",
                "CONTEXT_PLANNER_ENABLED": "0",
                "MCP_TOOLS_ENABLED": "0",
                "AGENT_STEP_MODE_ENABLED": "0",
                "MEMORY_DISTILL_ENABLED": "0",
                "AMF_AUTH_MODE": auth_mode,
                "AMF_PROFILE": profile,
                "APP_ENV": "production" if production else "development",
                "ENVIRONMENT": "production" if production else "development",
            }
        )
        if service_key:
            base_env["MEMORY_SERVICE_API_KEY"] = service_key
            base_env["AGENT_MEMORY_SERVICE_API_KEY"] = service_key
        else:
            base_env["AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV"] = (
                "0" if production else "1"
            )
        if bootstrap_admin:
            base_env.update(
                {
                    "AMF_BOOTSTRAP_ADMIN_USERNAME": admin_username,
                    "AMF_BOOTSTRAP_ADMIN_PASSWORD": admin_password,
                    "AMF_BOOTSTRAP_ADMIN_TENANT": admin_tenant,
                }
            )
        if env:
            for k, v in env.items():
                if v is None:
                    base_env.pop(k, None)
                else:
                    base_env[k] = str(v)
        self.env = base_env
        self.extra_args = list(args or [])
        self.expect_boot = expect_boot
        self.startup_timeout = startup_timeout
        if expect_boot:
            try:
                self.start()
            except BaseException:
                self.close()
                raise

    def _cmd(self) -> List[str]:
        cmd = [
            str(self.binary),
            "serve",
            "--host",
            "127.0.0.1",
            "--port",
            str(self.port),
        ]
        if self.auth_mode:
            cmd += ["--auth-mode", self.auth_mode]
        cmd.extend(self.extra_args)
        return cmd

    def start(self) -> "AmfServer":
        logf = open(self.log_path, "ab", buffering=0)
        self._log_files.append(logf)
        self.proc = subprocess.Popen(
            self._cmd(),
            cwd=str(self.workdir),
            env=dict(self.env),
            stdout=logf,
            stderr=logf,
            start_new_session=True,
        )
        self._procs.append(self.proc)
        client = HttpClient(self.base_url)
        deadline = time.monotonic() + self.startup_timeout
        last_info = ""
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(
                    f"{self.name} exited early with code {self.proc.returncode}:\n{self.logs()}"
                )
            status, path, snippet = _pick_healthy_probe(
                client, self.service_key, self.probe_bearer
            )
            last_info = f"{path} -> {status} {snippet}"
            if status is not None:
                return self
            time.sleep(0.08)
        raise RuntimeError(
            f"{self.name} did not listen on {self.base_url} within {self.startup_timeout}s; "
            f"last={last_info}\n{self.logs()}"
        )

    def stop(self, timeout: float = 5.0) -> None:
        for p in self._procs:
            if p.poll() is None:
                try:
                    os.killpg(os.getpgid(p.pid), signal.SIGTERM)
                except (ProcessLookupError, PermissionError):
                    try:
                        p.terminate()
                    except Exception:
                        pass
        deadline = time.monotonic() + timeout
        for p in self._procs:
            remaining = max(0.05, deadline - time.monotonic())
            try:
                p.wait(timeout=remaining)
            except subprocess.TimeoutExpired:
                try:
                    os.killpg(os.getpgid(p.pid), signal.SIGKILL)
                except Exception:
                    try:
                        p.kill()
                    except Exception:
                        pass
                try:
                    p.wait(timeout=3)
                except Exception:
                    pass
        for f in self._log_files:
            try:
                f.close()
            except Exception:
                pass
        self._log_files.clear()
        self._procs.clear()

    def close(self) -> None:
        try:
            self.stop()
        finally:
            shutil.rmtree(self.tmpdir, ignore_errors=True)

    def restart(self) -> "AmfServer":
        self.stop()
        return self.start()

    def logs(self) -> str:
        try:
            return self.log_path.read_text(encoding="utf-8", errors="replace")[-12000:]
        except Exception as exc:
            return f"<no logs: {exc}>"

    def client(
        self,
        *,
        token: Optional[str] = None,
        service_key: Optional[str] = None,
        workspace_id: Optional[str] = None,
        headers: Optional[Dict[str, str]] = None,
    ) -> HttpClient:
        hdrs: Dict[str, str] = dict(headers or {})
        if token:
            hdrs["Authorization"] = f"Bearer {token}"
        if service_key:
            hdrs["x-agent-memory-service-key"] = service_key
        if workspace_id:
            hdrs["x-workspace-id"] = workspace_id
        return HttpClient(self.base_url, default_headers=hdrs)

    def token(
        self,
        sub: str,
        tenant_id: str,
        *,
        role: Optional[str] = None,
        workspace_id: Optional[str] = None,
        exp_offset: int = 3600,
        extra: Optional[Dict[str, Any]] = None,
    ) -> str:
        claims: Dict[str, Any] = {
            "sub": sub,
            "tenant_id": tenant_id,
            "exp": int(time.time()) + exp_offset,
        }
        if role is not None:
            claims["role"] = role
        if workspace_id is not None:
            claims["workspace_id"] = workspace_id
        if extra:
            claims.update(extra)
        return make_jwt(claims, secret=self.jwt_secret)

    def login(
        self,
        username: str,
        password: str,
        *,
        workspace_id: Optional[str] = None,
        expect: int = 200,
        timeout: float = 15.0,
    ) -> Dict[str, Any]:
        c = self.client()
        r = c.post(
            "/portal/v1/login",
            json_body={"username": username, "password": password},
            timeout=timeout,
        )
        assert r.status == expect, f"login {username}: expected {expect}, got {r.status}: {r.text}"
        data = r.json() if r.body else {}
        if expect == 200 and isinstance(data, dict) and data.get("access_token"):
            data["_cookies"] = dict(c.cookies)
            data["_set_cookies"] = r.get_all("set-cookie")
            if workspace_id:
                data["_client"] = self.client(
                    token=data["access_token"], workspace_id=workspace_id
                )
        return data

    def admin_token(self) -> str:
        r = self.client().post(
            "/portal/v1/login",
            json_body={"username": DEFAULT_ADMIN_USER, "password": DEFAULT_ADMIN_PASSWORD},
        )
        if r.status == 200 and isinstance(r.json(), dict) and r.json().get("access_token"):
            return r.json()["access_token"]
        # Fall back to signed JWT when portal login route is not mounted (memory-only build).
        if r.status in {401, 404, 405}:
            return self.token(self.admin_username, self.admin_tenant, role="admin")
        raise AssertionError(f"admin login failed: {r.status} {r.text}")


# ---------------------------------------------------------------------------
# Response shape helpers
# ---------------------------------------------------------------------------


def assert_detail_error(resp: HTTPResponse, statuses: Any) -> Any:
    expected = {statuses} if isinstance(statuses, int) else set(statuses)
    assert resp.status in expected, (
        f"expected status in {sorted(expected)}, got {resp.status}: {resp.text[:500]}"
    )
    body = resp.json()
    assert isinstance(body, dict), f"expected JSON object error, got {type(body)}: {body!r}"
    assert "detail" in body, f"expected FastAPI-compatible 'detail' key, got {body!r}"
    return body["detail"]


def unwrap_data(body: Any) -> Any:
    if isinstance(body, dict) and body.get("status") == "success" and "data" in body:
        return body["data"]
    return body


def listify_items(data: Any, keys: Sequence[str] = ("hits", "items", "entries", "results")) -> List[Any]:
    data = unwrap_data(data)
    if isinstance(data, list):
        return data
    if isinstance(data, dict):
        for k in keys:
            if isinstance(data.get(k), list):
                return data[k]
    return []


# ---------------------------------------------------------------------------
# Mock OpenAI-compatible LLM server
# ---------------------------------------------------------------------------


class MockLLMServer:
    """Hermetic OpenAI-compatible HTTP server supporting Chat Completions and Responses API,
    including streaming SSE and tool-call turns, with optional scriptable responder."""

    def __init__(self, responder: Optional[Callable[[Dict[str, Any], str], Any]] = None) -> None:
        self.responder = responder
        self.requests: List[Dict[str, Any]] = []
        self._lock = threading.Lock()
        self._server: Optional[http.server.ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None
        self.base_url = ""
        self.port = 0
        self.default_answer = "MOCK_FINAL_ANSWER"
        self.distill_response: Optional[str] = None
        self.fail_with_status: Optional[int] = None
        self.tool_plan: Optional[Dict[str, Any]] = None

    def start(self) -> "MockLLMServer":
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, fmt: str, *args: Any) -> None:
                pass

            def do_GET(self) -> None:  # noqa: N802
                if self.path.endswith("/models"):
                    self._send_json(200, {"object": "list", "data": [{"id": "mock-model", "object": "model"}]})
                else:
                    self._send_json(200, {"status": "ok"})

            def do_POST(self) -> None:  # noqa: N802
                length = int(self.headers.get("Content-Length") or "0")
                raw = self.rfile.read(length) if length else b"{}"
                try:
                    payload = json.loads(raw.decode("utf-8"))
                except Exception:
                    self._send_json(400, {"error": {"message": "invalid json"}})
                    return
                path = urllib.parse.urlsplit(self.path).path
                with outer._lock:
                    outer.requests.append({"path": path, "body": payload, "headers": dict(self.headers)})

                if outer.fail_with_status is not None:
                    self._send_json(
                        outer.fail_with_status,
                        {"error": {"message": "injected mock LLM failure", "type": "server_error"}},
                    )
                    return

                if path.endswith("/embeddings"):
                    inp = payload.get("input") or [""]
                    if isinstance(inp, str):
                        inp = [inp]
                    data = [{"object": "embedding", "index": i, "embedding": [0.01] * 32} for i, _ in enumerate(inp)]
                    self._send_json(200, {"object": "list", "data": data, "model": payload.get("model")})
                    return

                custom = outer.responder(payload, path) if outer.responder is not None else None
                if custom is not None:
                    if isinstance(custom, tuple) and len(custom) == 2 and isinstance(custom[0], int):
                        status, body_obj = custom
                        if payload.get("stream"):
                            self._send_sse(status, body_obj if isinstance(body_obj, list) else [body_obj])
                        else:
                            self._send_json(status, body_obj)
                        return
                    if isinstance(custom, dict) and ("choices" in custom or "output_text" in custom or "output" in custom):
                        if payload.get("stream"):
                            self._send_sse(200, outer._sse_frames_from_completion(custom, path))
                        else:
                            self._send_json(200, custom)
                        return
                    text = str(custom)
                else:
                    tools_wanted = outer._tool_calls_for(payload)
                    if tools_wanted is not None:
                        if payload.get("stream"):
                            self._send_sse(200, outer._tool_sse_frames(tools_wanted))
                        else:
                            self._send_json(200, outer._tool_completion(tools_wanted))
                        return
                    text = outer._default_text_for(payload, path)

                if payload.get("stream"):
                    self._send_sse(200, outer._text_sse_frames(text, path))
                else:
                    self._send_json(200, outer._completion_obj(text, path))

            def _send_json(self, status: int, obj: Any) -> None:
                raw = json.dumps(obj, ensure_ascii=False).encode("utf-8")
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def _send_sse(self, status: int, frames: Iterable[bytes]) -> None:
                self.send_response(status)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Cache-Control", "no-cache")
                self.send_header("Connection", "close")
                self.end_headers()
                try:
                    for fr in frames:
                        self.wfile.write(fr)
                        self.wfile.flush()
                except (BrokenPipeError, ConnectionResetError):
                    pass

        class ThreadedHTTPServer(http.server.ThreadingHTTPServer):
            daemon_threads = True
            allow_reuse_address = True

        self.port = free_port()
        self._server = ThreadedHTTPServer(("127.0.0.1", self.port), Handler)
        self.base_url = f"http://127.0.0.1:{self.port}/v1"
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None

    def clear(self) -> None:
        with self._lock:
            self.requests.clear()

    @property
    def chat_requests(self) -> List[Dict[str, Any]]:
        with self._lock:
            return [r for r in self.requests if "chat/completions" in r["path"] or "responses" in r["path"]]

    def _messages_of(self, payload: Dict[str, Any]) -> List[Dict[str, Any]]:
        inp = payload.get("messages")
        if inp is None:
            inp = payload.get("input")
        if isinstance(inp, str):
            return [{"role": "user", "content": inp}]
        return list(inp) if isinstance(inp, list) else []

    def _flatten_text(self, content: Any) -> str:
        if isinstance(content, str):
            return content
        if isinstance(content, list):
            out = []
            for item in content:
                if isinstance(item, dict):
                    out.append(str(item.get("text") or item.get("content") or ""))
                else:
                    out.append(str(item))
            return "\n".join(out)
        return str(content or "")

    def _is_distill_call(self, payload: Dict[str, Any]) -> bool:
        for m in self._messages_of(payload)[:2]:
            if m.get("role") == "system" and "structured memories" in self._flatten_text(m.get("content")):
                return True
        return False

    def _default_text_for(self, payload: Dict[str, Any], path: str) -> str:
        if self.distill_response is not None and self._is_distill_call(payload):
            return self.distill_response
        return self.default_answer

    def _tool_calls_for(self, payload: Dict[str, Any]) -> Optional[List[Dict[str, Any]]]:
        plan = self.tool_plan
        if not isinstance(plan, dict):
            return None
        tools = payload.get("tools")
        if not isinstance(tools, list) or not tools:
            return None
        tool_names = set()
        for t in tools:
            if isinstance(t, dict):
                fn = t.get("function") if isinstance(t.get("function"), dict) else t
                name = fn.get("name") if isinstance(fn, dict) else None
                if name:
                    tool_names.add(str(name))
        target_name = str(plan.get("tool_name") or "")
        if target_name not in tool_names:
            return None
        msgs = self._messages_of(payload)
        already_called = any(
            m.get("role") == "tool"
            or any(tc.get("function", {}).get("name") == target_name for tc in (m.get("tool_calls") or []) if isinstance(tc, dict))
            for m in msgs
            if isinstance(m, dict)
        )
        if already_called:
            return None
        return [{"id": str(plan.get("id") or "call_tool_1"), "name": target_name, "arguments": plan.get("arguments") or {}}]

    def _completion_obj(self, text: str, path: str) -> Dict[str, Any]:
        if path.endswith("/responses"):
            return {
                "id": "resp_mock_1",
                "object": "response",
                "created_at": int(time.time()),
                "model": "mock-model",
                "output_text": text,
                "output": [
                    {
                        "type": "message",
                        "id": "msg_mock_1",
                        "role": "assistant",
                        "status": "completed",
                        "content": [{"type": "output_text", "text": text, "annotations": []}],
                    }
                ],
                "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15},
            }
        return {
            "id": "chatcmpl-mock-1",
            "object": "chat.completion",
            "created": int(time.time()),
            "model": "mock-model",
            "choices": [
                {"index": 0, "message": {"role": "assistant", "content": text, "refusal": None}, "finish_reason": "stop"}
            ],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
        }

    def _tool_completion(self, tool_calls: List[Dict[str, Any]]) -> Dict[str, Any]:
        return {
            "id": "chatcmpl-mock-tools",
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
                                "id": tc["id"],
                                "type": "function",
                                "function": {"name": tc["name"], "arguments": json.dumps(tc["arguments"])},
                            }
                            for tc in tool_calls
                        ],
                    },
                    "finish_reason": "tool_calls",
                }
            ],
        }

    @staticmethod
    def _sse_data(obj: Any) -> bytes:
        return f"data: {json.dumps(obj, ensure_ascii=False)}\n\n".encode("utf-8")

    def _text_sse_frames(self, text: str, path: str) -> List[bytes]:
        frames: List[bytes] = []
        if path.endswith("/responses"):
            pieces = [text[i : i + 12] for i in range(0, len(text), 12)] or [""]
            for piece in pieces:
                frames.append(self._sse_data({"type": "response.output_text.delta", "delta": piece, "item_id": "msg_mock_1"}))
            frames.append(b"data: [DONE]\n\n")
            return frames
        pieces = [text[i : i + 12] for i in range(0, len(text), 12)] or [""]
        for idx, piece in enumerate(pieces):
            delta: Dict[str, Any] = {"content": piece}
            if idx == 0:
                delta["role"] = "assistant"
            frames.append(
                self._sse_data(
                    {
                        "id": "chatcmpl-mock-1",
                        "object": "chat.completion.chunk",
                        "created": int(time.time()),
                        "model": "mock-model",
                        "choices": [{"index": 0, "delta": delta, "finish_reason": None}],
                    }
                )
            )
        frames.append(
            self._sse_data(
                {
                    "id": "chatcmpl-mock-1",
                    "object": "chat.completion.chunk",
                    "created": int(time.time()),
                    "model": "mock-model",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                }
            )
        )
        frames.append(b"data: [DONE]\n\n")
        return frames

    def _tool_sse_frames(self, tool_calls: List[Dict[str, Any]]) -> List[bytes]:
        frames: List[bytes] = []
        tcs = [
            {"index": i, "id": tc["id"], "type": "function", "function": {"name": tc["name"], "arguments": ""}}
            for i, tc in enumerate(tool_calls)
        ]
        frames.append(
            self._sse_data(
                {
                    "id": "chatcmpl-tools",
                    "object": "chat.completion.chunk",
                    "created": int(time.time()),
                    "model": "mock-model",
                    "choices": [{"index": 0, "delta": {"role": "assistant", "tool_calls": tcs}, "finish_reason": None}],
                }
            )
        )
        for i, tc in enumerate(tool_calls):
            args = json.dumps(tc["arguments"])
            frames.append(
                self._sse_data(
                    {
                        "id": "chatcmpl-tools",
                        "object": "chat.completion.chunk",
                        "created": int(time.time()),
                        "model": "mock-model",
                        "choices": [
                            {"index": 0, "delta": {"tool_calls": [{"index": i, "function": {"arguments": args}}]}, "finish_reason": None}
                        ],
                    }
                )
            )
        frames.append(
            self._sse_data(
                {
                    "id": "chatcmpl-tools",
                    "object": "chat.completion.chunk",
                    "created": int(time.time()),
                    "model": "mock-model",
                    "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                }
            )
        )
        frames.append(b"data: [DONE]\n\n")
        return frames

    def _sse_frames_from_completion(self, comp: Dict[str, Any], path: str) -> List[bytes]:
        try:
            if path.endswith("/responses") or "output_text" in comp:
                return self._text_sse_frames(str(comp.get("output_text") or ""), path)
            msg = comp["choices"][0]["message"]
            if msg.get("tool_calls"):
                tcs = [
                    {
                        "id": tc["id"],
                        "name": tc["function"]["name"],
                        "arguments": json.loads(tc["function"].get("arguments") or "{}"),
                    }
                    for tc in msg["tool_calls"]
                ]
                return self._tool_sse_frames(tcs)
            return self._text_sse_frames(str(msg.get("content") or ""), path)
        except Exception:
            return self._text_sse_frames(self.default_answer, path)

    def env_for_chat(self) -> Dict[str, str]:
        return {
            "LLM_PROVIDER": "openai-like",
            "OPENAI_BASE_URL": self.base_url,
            "OPENAI_API_KEY": "mock-api-key",
            "OPENAI_MODEL": "mock-model",
            "OPENAI_API_STYLE": "chat",
            "LLM_API_STYLE": "chat",
        }

    def env_for_distill(self) -> Dict[str, str]:
        out = self.env_for_chat()
        out.update(
            {
                "MEMORY_DISTILL_ENABLED": "1",
                "MEMORY_DISTILL_PROVIDER": "openai-like",
                "MEMORY_DISTILL_OPENAI_BASE_URL": self.base_url,
                "MEMORY_DISTILL_OPENAI_API_KEY": "mock-api-key",
                "MEMORY_DISTILL_MODEL": "mock-model",
                "MEMORY_DISTILL_OPENAI_API_STYLE": "chat",
                "MEMORY_DISTILL_LLM_MAX_ATTEMPTS": "1",
                "MEMORY_DISTILL_MAX_ATTEMPTS": "2",
                "MEMORY_DISTILL_RETRY_BASE_SLEEP_S": "0.05",
                "MEMORY_DISTILL_TIMEOUT_S": "5",
            }
        )
        return out


# ---------------------------------------------------------------------------
# Fake RESP Redis server (stdlib socketserver)
# ---------------------------------------------------------------------------


class _RedisError(Exception):
    pass


class _WrongType(_RedisError):
    def __init__(self) -> None:
        super().__init__("WRONGTYPE Operation against a key holding the wrong kind of value")


def _b(v: Any) -> bytes:
    if isinstance(v, bytes):
        return v
    if isinstance(v, str):
        return v.encode("utf-8")
    return str(v).encode("utf-8")


def _resp_encode(value: Any) -> bytes:
    if isinstance(value, _RedisError):
        msg = str(value).replace("\r", " ").replace("\n", " ")
        return f"-{msg}\r\n".encode("utf-8")
    if value is None:
        return b"$-1\r\n"
    if value is True:
        return b"+OK\r\n"
    if value is False:
        return b":0\r\n"
    if isinstance(value, int):
        return f":{value}\r\n".encode("ascii")
    if isinstance(value, (bytes, str)):
        raw = value if isinstance(value, bytes) else value.encode("utf-8")
        return b"$" + str(len(raw)).encode("ascii") + b"\r\n" + raw + b"\r\n"
    if isinstance(value, (list, tuple, set)):
        items = list(value)
        out = [f"*{len(items)}\r\n".encode("ascii")]
        for item in items:
            out.append(_resp_encode(item))
        return b"".join(out)
    if isinstance(value, dict):
        out = [f"*{2 * len(value)}\r\n".encode("ascii")]
        for k, v in value.items():
            out.append(_resp_encode(k))
            out.append(_resp_encode(v))
        return b"".join(out)
    return _resp_encode(str(value))


def _resp_encode_map(d: Dict[Any, Any]) -> bytes:
    out = [f"%{len(d)}\r\n".encode("ascii")]
    for k, v in d.items():
        out.append(_resp_encode(k))
        out.append(_resp_encode(v))
    return b"".join(out)


class FakeRedisState:
    def __init__(self) -> None:
        self.lock = threading.RLock()
        self.cond = threading.Condition(self.lock)
        self.kv: Dict[bytes, bytes] = {}
        self.lists: Dict[bytes, List[bytes]] = {}
        self.sets: Dict[bytes, set] = {}
        self.hashes: Dict[bytes, Dict[bytes, bytes]] = {}
        self.zsets: Dict[bytes, Dict[bytes, float]] = {}
        self.expiry: Dict[bytes, float] = {}
        self.commands: List[List[bytes]] = []
        self.scripts: Dict[str, str] = {}

    def _purge(self, key: bytes) -> None:
        exp = self.expiry.get(key)
        if exp is not None and time.time() >= exp:
            self.kv.pop(key, None)
            self.lists.pop(key, None)
            self.sets.pop(key, None)
            self.hashes.pop(key, None)
            self.zsets.pop(key, None)
            self.expiry.pop(key, None)

    def _exists(self, key: bytes) -> bool:
        self._purge(key)
        return (
            key in self.kv
            or key in self.lists
            or key in self.sets
            or key in self.hashes
            or key in self.zsets
        )

    def _kind(self, key: bytes) -> Optional[str]:
        self._purge(key)
        if key in self.kv:
            return "string"
        if key in self.lists:
            return "list"
        if key in self.sets:
            return "set"
        if key in self.hashes:
            return "hash"
        if key in self.zsets:
            return "zset"
        return None

    def _get_list(self, key: bytes, create: bool = False) -> Optional[List[bytes]]:
        k = self._kind(key)
        if k is None and create:
            self.lists[key] = []
            return self.lists[key]
        if k != "list" and k is not None:
            raise _WrongType()
        return self.lists.get(key)

    def _get_hash(self, key: bytes, create: bool = False) -> Optional[Dict[bytes, bytes]]:
        k = self._kind(key)
        if k is None and create:
            self.hashes[key] = {}
            return self.hashes[key]
        if k != "hash" and k is not None:
            raise _WrongType()
        return self.hashes.get(key)

    def _get_set(self, key: bytes, create: bool = False) -> Optional[set]:
        k = self._kind(key)
        if k is None and create:
            self.sets[key] = set()
            return self.sets[key]
        if k != "set" and k is not None:
            raise _WrongType()
        return self.sets.get(key)

    def _get_zset(self, key: bytes, create: bool = False) -> Optional[Dict[bytes, float]]:
        k = self._kind(key)
        if k is None and create:
            self.zsets[key] = {}
            return self.zsets[key]
        if k != "zset" and k is not None:
            raise _WrongType()
        return self.zsets.get(key)

    def _delete_key(self, key: bytes) -> int:
        existed = self._exists(key)
        self.kv.pop(key, None)
        self.lists.pop(key, None)
        self.sets.pop(key, None)
        self.hashes.pop(key, None)
        self.zsets.pop(key, None)
        self.expiry.pop(key, None)
        return 1 if existed else 0

    @staticmethod
    def _slice(lst: Sequence[Any], start: int, end: int) -> List[Any]:
        n = len(lst)
        if start < 0:
            start = max(0, n + start)
        if end < 0:
            end = n + end
        if end < start:
            return []
        return list(lst[start : end + 1])

    def execute(self, args: List[bytes], proto: int = 2) -> Any:
        if not args:
            return b""
        cmd = args[0].decode("utf-8", errors="replace").upper()
        a = args[1:]

        try:
            with self.cond:
                self.commands.append(list(args))
                result = self._dispatch_locked(cmd, a, proto)
                self.cond.notify_all()
                return result
        except _RedisError as exc:
            return exc
        except Exception as exc:
            return _RedisError(f"ERR {type(exc).__name__}: {exc}")

    def _dispatch_locked(self, cmd: str, a: List[bytes], proto: int) -> Any:
        if cmd == "PING":
            return a[0] if a else b"PONG"
        if cmd == "ECHO":
            return a[0]
        if cmd in {"AUTH", "SELECT", "READONLY", "READWRITE", "UNWATCH", "DISCARD"}:
            return b"OK"
        if cmd == "WATCH":
            return b"OK"
        if cmd == "QUIT":
            return b"OK"
        if cmd == "HELLO":
            # redis-rs / redis-py RESP3 handshake; respond RESP2-compatible map with proto=2
            for x in a:
                if x.isdigit():
                    proto = int(x)
            m = {b"server": b"redis", b"version": b"7.2.0", b"proto": proto, b"id": 1, b"mode": b"standalone", b"role": b"master"}
            return m if proto >= 3 else [item for kv in m.items() for item in kv]
        if cmd == "COMMAND":
            return []
        if cmd == "CLIENT":
            sub = a[0].decode().upper() if a else ""
            if sub == "GETNAME":
                return None
            if sub == "ID":
                return 1
            return b"OK"
        if cmd == "INFO":
            return b"# Server\r\nredis_version:7.2.0\r\n"
        if cmd == "DBSIZE":
            return sum(1 for k in list(self.kv.keys() | self.lists.keys() | self.sets.keys() | self.hashes.keys() | self.zsets.keys()) if self._exists(k))
        if cmd in {"FLUSHDB", "FLUSHALL"}:
            self.kv.clear()
            self.lists.clear()
            self.sets.clear()
            self.hashes.clear()
            self.zsets.clear()
            self.expiry.clear()
            return b"OK"
        if cmd == "SCRIPT":
            sub = a[0].decode().upper() if a else ""
            if sub == "LOAD":
                text = a[1].decode("utf-8", errors="replace") if len(a) > 1 else ""
                sha = hashlib.sha1(_b(text)).hexdigest()
                self.scripts[sha] = text
                return sha.encode("ascii")
            return b"OK"
        if cmd in {"EVAL", "EVALSHA"}:
            script = ""
            if cmd == "EVAL":
                script = a[0].decode("utf-8", errors="replace")
                sha = hashlib.sha1(_b(script)).hexdigest()
                self.scripts[sha] = script
            else:
                sha = a[0].decode("ascii", errors="replace").lower()
                script = self.scripts.get(sha)
                if script is None:
                    return _RedisError("NOSCRIPT No matching script. Please use EVAL.")
            numkeys = int(a[1]) if len(a) > 1 else 0
            keys = [bytes(x) for x in a[2 : 2 + numkeys]]
            argv = [bytes(x) for x in a[2 + numkeys :]]
            return self._eval_lua(script, keys, argv)

        # Key / TTL
        if cmd == "DEL" or cmd == "UNLINK":
            return sum(self._delete_key(k) for k in a)
        if cmd == "EXISTS":
            return sum(1 for k in a if self._exists(k))
        if cmd == "TYPE":
            return (self._kind(a[0]) or "none").encode("ascii")
        if cmd == "EXPIRE":
            key, secs = a[0], int(a[1])
            if not self._exists(key):
                return 0
            if secs <= 0:
                self._delete_key(key)
            else:
                self.expiry[key] = time.time() + secs
            return 1
        if cmd == "PEXPIRE":
            key, ms = a[0], int(a[1])
            if not self._exists(key):
                return 0
            self.expiry[key] = time.time() + ms / 1000.0
            return 1
        if cmd == "TTL":
            key = a[0]
            if not self._exists(key):
                return -2
            if key not in self.expiry:
                return -1
            return max(0, int(round(self.expiry[key] - time.time())))
        if cmd == "PTTL":
            key = a[0]
            if not self._exists(key):
                return -2
            if key not in self.expiry:
                return -1
            return max(0, int(round((self.expiry[key] - time.time()) * 1000)))
        if cmd == "PERSIST":
            self.expiry.pop(a[0], None)
            return 1
        if cmd == "KEYS":
            pat = a[0].decode("utf-8", errors="replace")
            return [
                k
                for k in list(self.kv.keys() | self.lists.keys() | self.sets.keys() | self.hashes.keys() | self.zsets.keys())
                if self._exists(k) and fnmatch.fnmatchcase(k.decode("utf-8", errors="replace"), pat)
            ]

        # Strings
        if cmd == "SET":
            key, val = a[0], a[1]
            nx = any(x.upper() == b"NX" for x in a[2:])
            xx = any(x.upper() == b"XX" for x in a[2:])
            ex_s: Optional[int] = None
            i = 2
            while i < len(a):
                opt = a[i].upper()
                if opt == b"EX" and i + 1 < len(a):
                    ex_s = int(a[i + 1])
                    i += 2
                    continue
                if opt == b"PX" and i + 1 < len(a):
                    ex_s = max(1, int(a[i + 1]) // 1000)
                    i += 2
                    continue
                i += 1
            self._purge(key)
            exists = self._exists(key)
            if nx and exists:
                return None
            if xx and not exists:
                return None
            self._delete_key(key)
            self.kv[key] = val
            if ex_s is not None:
                self.expiry[key] = time.time() + ex_s
            return b"OK"
        if cmd == "SETEX":
            self.kv[a[0]] = a[2]
            self.expiry[a[0]] = time.time() + int(a[1])
            return b"OK"
        if cmd == "PSETEX":
            self.kv[a[0]] = a[2]
            self.expiry[a[0]] = time.time() + int(a[1]) / 1000.0
            return b"OK"
        if cmd == "GET":
            self._purge(a[0])
            if a[0] in self.lists or a[0] in self.sets or a[0] in self.hashes:
                raise _WrongType()
            return self.kv.get(a[0])
        if cmd == "GETDEL":
            val = self.kv.get(a[0])
            self._delete_key(a[0])
            return val
        if cmd in {"INCR", "DECR", "INCRBY", "DECRBY"}:
            k = a[0]
            self._purge(k)
            cur = int(self.kv.get(k, b"0"))
            delta = 1 if cmd == "INCR" else (-1 if cmd == "DECR" else int(a[1]))
            if cmd in {"DECRBY"}:
                delta = -int(a[1])
            self.kv[k] = str(cur + delta).encode("ascii")
            return cur + delta
        if cmd == "APPEND":
            k = a[0]
            self._purge(k)
            self.kv[k] = self.kv.get(k, b"") + a[1]
            return len(self.kv[k])

        # Lists
        if cmd in {"LPUSH", "RPUSH", "LPUSHX", "RPUSHX"}:
            if cmd.endswith("X") and not self._exists(a[0]):
                return 0
            lst = self._get_list(a[0], create=True)
            assert lst is not None
            for v in a[1:]:
                if cmd.startswith("LPUSH"):
                    lst.insert(0, v)
                else:
                    lst.append(v)
            return len(lst)
        if cmd in {"LPOP", "RPOP"}:
            lst = self._get_list(a[0])
            if not lst:
                return None
            return lst.pop(0 if cmd == "LPOP" else -1)
        if cmd == "LLEN":
            lst = self._get_list(a[0])
            return len(lst) if lst else 0
        if cmd == "LRANGE":
            lst = self._get_list(a[0]) or []
            return self._slice(lst, int(a[1]), int(a[2]))
        if cmd == "LREM":
            lst = self._get_list(a[0]) or []
            count, target = int(a[1]), a[2]
            removed = 0
            new_list: List[bytes] = []
            if count < 0:
                seq = list(reversed(lst))
                out_rev: List[bytes] = []
                for item in seq:
                    if item == target and removed < abs(count):
                        removed += 1
                    else:
                        out_rev.append(item)
                new_list = list(reversed(out_rev))
            else:
                for item in lst:
                    if item == target and (count == 0 or removed < count):
                        removed += 1
                    else:
                        new_list.append(item)
            if a[0] in self.lists:
                if new_list:
                    self.lists[a[0]] = new_list
                else:
                    self._delete_key(a[0])
            return removed
        if cmd == "LTRIM":
            lst = self._get_list(a[0])
            if lst is not None:
                self.lists[a[0]] = self._slice(lst, int(a[1]), int(a[2]))
            return b"OK"
        if cmd in {"LINDEX", "LSET"}:
            lst = self._get_list(a[0]) or []
            idx = int(a[1])
            if idx < 0:
                idx += len(lst)
            if cmd == "LINDEX":
                return lst[idx] if 0 <= idx < len(lst) else None
            if 0 <= idx < len(lst):
                lst[idx] = a[2]
            return b"OK"
        if cmd in {"RPOPLPUSH", "BRPOPLPUSH"}:
            src, dst = a[0], a[1]
            timeout_s = float(a[2]) if len(a) > 2 else 0.0
            deadline = None if timeout_s == 0 else time.monotonic() + timeout_s
            while True:
                lst = self._get_list(src)
                if lst:
                    val = lst.pop()
                    if not lst:
                        self._delete_key(src)
                    dlst = self._get_list(dst, create=True)
                    assert dlst is not None
                    dlst.insert(0, val)
                    return val
                if deadline is not None and time.monotonic() >= deadline:
                    return None
                wait_s = 0.05 if deadline is None else min(0.05, max(0.001, deadline - time.monotonic()))
                self.cond.wait(timeout=wait_s)
        if cmd in {"BLPOP", "BRPOP"}:
            timeout_s = float(a[-1]) if a[-1] else 0.0
            keys = a[:-1]
            deadline = None if timeout_s == 0 else time.monotonic() + timeout_s
            while True:
                for k in keys:
                    lst = self._get_list(k)
                    if lst:
                        val = lst.pop(0 if cmd == "BLPOP" else -1)
                        if not lst:
                            self._delete_key(k)
                        return [k, val]
                if deadline is not None and time.monotonic() >= deadline:
                    return None
                wait_s = 0.05 if deadline is None else min(0.05, max(0.001, deadline - time.monotonic()))
                self.cond.wait(timeout=wait_s)

        # Sets
        if cmd == "SADD":
            s = self._get_set(a[0], create=True)
            assert s is not None
            before = len(s)
            for v in a[1:]:
                s.add(v)
            return len(s) - before
        if cmd == "SREM":
            s = self._get_set(a[0])
            if not s:
                return 0
            removed = 0
            for v in a[1:]:
                if v in s:
                    s.discard(v)
                    removed += 1
            if not s:
                self._delete_key(a[0])
            return removed
        if cmd == "SMEMBERS":
            s = self._get_set(a[0])
            return sorted(s) if s else []
        if cmd == "SISMEMBER":
            s = self._get_set(a[0])
            return 1 if s and a[1] in s else 0
        if cmd == "SCARD":
            s = self._get_set(a[0])
            return len(s) if s else 0
        if cmd == "SINTER":
            sets = [self._get_set(k) or set() for k in a]
            res = set.intersection(*sets) if sets else set()
            return sorted(res)

        # Hashes
        if cmd in {"HSET", "HMSET"}:
            h = self._get_hash(a[0], create=True)
            assert h is not None
            added = 0
            for i in range(1, len(a) - 1, 2):
                field, val = a[i], a[i + 1]
                if field not in h:
                    added += 1
                h[field] = val
            return b"OK" if cmd == "HMSET" else added
        if cmd == "HSETNX":
            h = self._get_hash(a[0], create=True)
            assert h is not None
            if a[1] in h:
                return 0
            h[a[1]] = a[2]
            return 1
        if cmd == "HGET":
            h = self._get_hash(a[0])
            return h.get(a[1]) if h else None
        if cmd == "HMGET":
            h = self._get_hash(a[0]) or {}
            return [h.get(f) for f in a[1:]]
        if cmd == "HGETALL":
            h = self._get_hash(a[0]) or {}
            return [x for kv in h.items() for x in kv]
        if cmd == "HDEL":
            h = self._get_hash(a[0]) or {}
            removed = 0
            for f in a[1:]:
                if f in h:
                    del h[f]
                    removed += 1
            if not h and a[0] in self.hashes:
                self._delete_key(a[0])
            return removed
        if cmd == "HEXISTS":
            h = self._get_hash(a[0]) or {}
            return 1 if a[1] in h else 0
        if cmd == "HLEN":
            h = self._get_hash(a[0]) or {}
            return len(h)

        # Sorted sets (for rate limiters / sorted indexes)
        if cmd == "ZADD":
            z = self._get_zset(a[0], create=True)
            assert z is not None
            added = 0
            i = 1
            while i + 1 < len(a):
                score = float(a[i])
                member = a[i + 1]
                if member not in z:
                    added += 1
                z[member] = score
                i += 2
            return added
        if cmd in {"ZRANGE", "ZREVRANGE"}:
            z = self._get_zset(a[0]) or {}
            items = sorted(z.items(), key=lambda kv: (kv[1], kv[0]))
            if cmd == "ZREVRANGE":
                items.reverse()
            start, end = int(a[1]), int(a[2])
            sliced = self._slice([kv[0] for kv in items], start, end)
            withscores = any(x.upper() == b"WITHSCORES" for x in a[3:])
            if withscores:
                out: List[Any] = []
                for m in sliced:
                    out.extend([m, str(z[m]).encode("ascii")])
                return out
            return sliced
        if cmd in {"ZREMRANGEBYSCORE"}:
            z = self._get_zset(a[0]) or {}
            mn, mx = a[1].decode(), a[2].decode()
            lo = float("-inf") if mn in {"-inf", "-infinity"} else float(mn)
            hi = float("inf") if mx in {"+inf", "inf", "infinity"} else float(mx)
            to_del = [m for m, s in z.items() if lo <= s <= hi]
            for m in to_del:
                del z[m]
            return len(to_del)
        if cmd == "ZCARD":
            z = self._get_zset(a[0]) or {}
            return len(z)
        if cmd == "ZREM":
            z = self._get_zset(a[0]) or {}
            removed = 0
            for m in a[1:]:
                if m in z:
                    del z[m]
                    removed += 1
            return removed

        if cmd in {"EXEC", "MULTI"}:
            return b"OK"
        return _RedisError(f"ERR unsupported command '{cmd.lower()}'")

    # -- minimal Lua interpreter for common Redis Lua scripts ----------------

    def _lua_tonum(self, v: Any) -> float:
        if v is None:
            return 0.0
        if isinstance(v, (int, float)):
            return float(v)
        try:
            return float(v.decode("utf-8") if isinstance(v, bytes) else str(v))
        except Exception:
            return 0.0

    def _eval_lua(self, script: str, keys: List[bytes], argv: List[bytes]) -> Any:
        """Evaluate the Lua script patterns used by distill queues and Redis Lua scripts.

        Implements a tiny statement-level interpreter supporting local assignments,
        redis.call/pcall, tonumber/tostring, if/elseif/else/end, arithmetic, and return.
        Falls back to sequential redis.call extraction for unmatched syntax.
        """
        # Fast-path exact known patterns first to guarantee 100% fidelity.
        s = script
        if "SADD" in s and "EXPIRE" in s and "RPUSH" in s and "KEYS[2]" in s:
            # Enqueue-once script
            qkey, dkey = keys[0], keys[1]
            job_id, payload, ttl = argv[0], argv[1], int(self._lua_tonum(argv[2]))
            s_set = self._get_set(dkey, create=True)
            assert s_set is not None
            added = 0 if job_id in s_set else 1
            if added:
                s_set.add(job_id)
                qlist = self._get_list(qkey, create=True)
                assert qlist is not None
                qlist.append(payload)
            self.expiry[dkey] = time.time() + max(1, ttl)
            return added

        if "LREM" in s and "RPUSH" in s:
            src, dst = keys[0], keys[1]
            old_raw, new_raw = argv[0], argv[1]
            lease_key = keys[2] if len(keys) >= 3 else None
            wid = argv[2] if len(argv) >= 3 else b""
            removed = int(self._dispatch_locked("LREM", [src, b"1", old_raw], 2) or 0)
            if removed:
                self._dispatch_locked("RPUSH", [dst, new_raw], 2)
                if lease_key:
                    cur = self.kv.get(lease_key)
                    if cur == wid:
                        self._delete_key(lease_key)
            return removed

        if "LREM" in s and "GET" in s:
            pkey = keys[0]
            lkey = keys[1] if len(keys) > 1 else None
            raw = argv[0]
            wid = argv[1] if len(argv) > 1 else b""
            removed = int(self._dispatch_locked("LREM", [pkey, b"1", raw], 2) or 0)
            if lkey and self.kv.get(lkey) == wid:
                self._delete_key(lkey)
            return removed

        # Generic token evaluator for simple Redis Lua scripts (rate limiters etc.)
        try:
            return self._lua_eval_tokens(s, keys, argv)
        except Exception:
            # Last-resort: run redis.call statements in order
            last: Any = True
            pattern = re.compile(r"redis\.(?:p?call)\s*\((.*?)\)", re.S)
            for m in pattern.finditer(script):
                inner = m.group(1)
                parts = self._split_lua_args(inner)
                resolved = [self._resolve_lua_expr(p.strip(), keys, argv, {}) for p in parts]
                resolved_b = [_b(x) if x is not None else b"" for x in resolved]
                last = self._dispatch_locked(resolved_b[0].decode().upper(), resolved_b[1:], 2)
            return last

    @staticmethod
    def _split_lua_args(text: str) -> List[str]:
        out: List[str] = []
        depth = 0
        in_str: Optional[str] = None
        cur = []
        for ch in text:
            if in_str:
                cur.append(ch)
                if ch == in_str:
                    in_str = None
                continue
            if ch in {"'", '"'}:
                in_str = ch
                cur.append(ch)
                continue
            if ch in "({":
                depth += 1
            elif ch in ")}":
                depth -= 1
            if ch == "," and depth == 0:
                out.append("".join(cur))
                cur = []
            else:
                cur.append(ch)
        if "".join(cur).strip():
            out.append("".join(cur))
        return out

    def _resolve_lua_expr(self, expr: str, keys: List[bytes], argv: List[bytes], env: Dict[str, Any]) -> Any:
        expr = expr.strip().rstrip(";")
        if expr in env:
            return env[expr]
        if expr.startswith("tonumber(") and expr.endswith(")"):
            inner = self._resolve_lua_expr(expr[9:-1], keys, argv, env)
            n = self._lua_tonum(inner)
            return int(n) if n.is_integer() else n
        if expr.startswith("tostring(") and expr.endswith(")"):
            inner = self._resolve_lua_expr(expr[9:-1], keys, argv, env)
            return str(inner).encode("utf-8")
        if expr.startswith("redis.call(") or expr.startswith("redis.pcall("):
            open_idx = expr.index("(")
            inner = expr[open_idx + 1 : expr.rindex(")")]
            parts = self._split_lua_args(inner)
            args_b = []
            for p in parts:
                v = self._resolve_lua_expr(p, keys, argv, env)
                args_b.append(_b(v) if not isinstance(v, (int, float)) else str(int(v) if float(v).is_integer() else v).encode())
            if not args_b:
                return None
            res = self._dispatch_locked(args_b[0].decode().upper(), args_b[1:], 2)
            return res
        m = re.fullmatch(r"KEYS\[(\d+)\]", expr)
        if m:
            idx = int(m.group(1)) - 1
            return keys[idx] if 0 <= idx < len(keys) else b""
        m = re.fullmatch(r"ARGV\[(\d+)\]", expr)
        if m:
            idx = int(m.group(1)) - 1
            return argv[idx] if 0 <= idx < len(argv) else b""
        if (expr.startswith("'") and expr.endswith("'")) or (expr.startswith('"') and expr.endswith('"')):
            return expr[1:-1].encode("utf-8")
        try:
            return int(expr)
        except ValueError:
            pass
        try:
            return float(expr)
        except ValueError:
            pass
        if " + " in expr:
            return self._lua_tonum(self._resolve_lua_expr(expr.split(" + ")[0], keys, argv, env)) + self._lua_tonum(self._resolve_lua_expr(expr.split(" + ")[1], keys, argv, env))
        return expr.encode("utf-8")

    def _lua_eval_tokens(self, script: str, keys: List[bytes], argv: List[bytes]) -> Any:
        # Strip line comments
        cleaned = re.sub(r"--[^\n]*", "", script)
        env: Dict[str, Any] = {}
        # Find return expression last
        lines = [ln.strip() for ln in re.split(r"[\n;]| then | end\b", cleaned) if ln.strip()]
        ret: Any = True
        for ln in lines:
            ln = ln.strip()
            if ln.startswith("local "):
                ln = ln[6:].strip()
            if ln.startswith("return "):
                ret = self._resolve_lua_expr(ln[7:], keys, argv, env)
                continue
            m = re.match(r"([A-Za-z_][A-Za-z0-9_]*)\s*=\s*(.+)$", ln)
            if m and not ln.startswith("if "):
                env[m.group(1)] = self._resolve_lua_expr(m.group(2), keys, argv, env)
                continue
            if ln.startswith("redis."):
                ret = self._resolve_lua_expr(ln, keys, argv, env)
        return ret


class FakeRedisServer:
    """Threaded RESP2 server listening on 127.0.0.1:<ephemeral port>."""

    def __init__(self) -> None:
        self.state = FakeRedisState()
        self.port = free_port()
        self._server: Optional[socketserver.ThreadingTCPServer] = None
        self._thread: Optional[threading.Thread] = None

    def start(self) -> "FakeRedisServer":
        state = self.state

        class Handler(socketserver.BaseRequestHandler):
            def handle(self) -> None:
                buf = b""
                sock = self.request
                sock.settimeout(None)
                try:
                    while True:
                        while b"\r\n" not in buf:
                            chunk = sock.recv(65536)
                            if not chunk:
                                return
                            buf += chunk
                        line, rest = buf.split(b"\r\n", 1)
                        if not line:
                            buf = rest
                            continue
                        if line.startswith(b"*"):
                            try:
                                count = int(line[1:])
                            except ValueError:
                                sock.sendall(_resp_encode(_RedisError("ERR protocol error")))
                                return
                            needed = rest
                            buf = needed
                            args: List[bytes] = []
                            ok = True
                            for _ in range(count):
                                while b"\r\n" not in buf:
                                    chunk = sock.recv(65536)
                                    if not chunk:
                                        return
                                    buf += chunk
                                l2, buf2 = buf.split(b"\r\n", 1)
                                if not l2.startswith(b"$"):
                                    ok = False
                                    break
                                blen = int(l2[1:])
                                while len(buf2) < blen + 2:
                                    chunk = sock.recv(65536)
                                    if not chunk:
                                        return
                                    buf2 += chunk
                                args.append(buf2[:blen])
                                buf = buf2[blen + 2 :]
                            if not ok:
                                sock.sendall(_resp_encode(_RedisError("ERR protocol error")))
                                return
                            res = state.execute(args)
                            sock.sendall(_resp_encode(res))
                        else:
                            # Inline command
                            parts = line.decode("utf-8", errors="replace").split()
                            res = state.execute([p.encode() for p in parts])
                            sock.sendall(_resp_encode(res))
                            buf = rest
                except (ConnectionResetError, BrokenPipeError, OSError, socket.timeout):
                    return

        class ThreadedServer(socketserver.ThreadingMixIn, socketserver.TCPServer):
            daemon_threads = True
            allow_reuse_address = True
            request_queue_size = 128

            def handle_error(self, request, client_address) -> None:
                pass

        self._server = ThreadedServer(("127.0.0.1", self.port), Handler)
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def stop(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
            self._server = None

    def env(self) -> Dict[str, str]:
        return {"REDIS_HOST": "127.0.0.1", "REDIS_PORT": str(self.port), "REDIS_DB": "0"}

    def resp_command(self, *args: Any) -> Any:
        payload = f"*{len(args)}\r\n".encode("ascii")
        for a in args:
            raw = _b(a)
            payload += b"$" + str(len(raw)).encode("ascii") + b"\r\n" + raw + b"\r\n"
        with socket.create_connection(("127.0.0.1", self.port), timeout=5.0) as s:
            s.sendall(payload)
            f = s.makefile("rb")
            return self._read_reply(f)

    def _read_reply(self, f: Any) -> Any:
        line = f.readline()
        if not line:
            raise ConnectionError("empty RESP reply")
        prefix = line[:1]
        rest = line[1:].strip()
        if prefix == b"+":
            return rest.decode()
        if prefix == b"-":
            raise RuntimeError(rest.decode())
        if prefix == b":":
            return int(rest)
        if prefix == b"$":
            n = int(rest)
            if n < 0:
                return None
            data = f.read(n + 2)[:n]
            return data
        if prefix == b"*":
            n = int(rest)
            if n < 0:
                return None
            return [self._read_reply(f) for _ in range(n)]
        raise RuntimeError(f"unexpected RESP line {line!r}")

    def queue_items(self, queue_key: str) -> List[Dict[str, Any]]:
        with self.state.lock:
            raw_list = list(self.state.lists.get(queue_key.encode("utf-8"), []))
        out = []
        for raw in raw_list:
            out.append(json.loads(raw.decode("utf-8")))
        return out

    def queue_lengths(self, queue_key: str) -> Dict[str, int]:
        with self.state.lock:
            keys = [k.decode("utf-8", errors="replace") for k in list(self.state.lists.keys())]
            return {
                k: len(self.state.lists.get(k.encode("utf-8"), []))
                for k in keys
                if k == queue_key or k.startswith(queue_key + ":")
            }

    def get_json_key(self, key: str) -> Any:
        with self.state.lock:
            self.state._purge(key.encode("utf-8"))
            raw = self.state.kv.get(key.encode("utf-8"))
        if raw is None:
            return None
        return json.loads(raw.decode("utf-8"))


# ---------------------------------------------------------------------------
# Distill job helpers (translated contract, pure stdlib)
# ---------------------------------------------------------------------------


def distill_content_fingerprint(
    *,
    messages: List[Dict[str, Any]],
    last_user: str,
    assistant_answer: str,
    chunk_rounds: Optional[int] = None,
) -> str:
    payload: Dict[str, Any] = {
        "messages": messages or [],
        "last_user": last_user or "",
        "assistant_answer": assistant_answer or "",
    }
    if chunk_rounds is not None:
        payload["chunk_rounds"] = int(chunk_rounds)
    raw = json.dumps(payload, ensure_ascii=False, sort_keys=True, separators=(",", ":"), default=str)
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()[:32]


def make_distill_job(
    *,
    tenant_id: str,
    workspace_id: str,
    user_id: str,
    conversation_id: str,
    round_id: int,
    messages: List[Dict[str, Any]],
    last_user: str,
    assistant_answer: str,
    prior_stm_summaries: Optional[List[Dict[str, Any]]] = None,
    chunk_rounds: Optional[int] = None,
    trace_id: Optional[str] = None,
) -> Dict[str, Any]:
    ch = distill_content_fingerprint(
        messages=messages,
        last_user=last_user,
        assistant_answer=assistant_answer,
        chunk_rounds=chunk_rounds,
    )
    raw = "|".join([tenant_id, workspace_id, conversation_id, str(round_id), ch]).encode("utf-8")
    job_id = hashlib.sha256(raw).hexdigest()[:32]
    return {
        "job_id": job_id,
        "attempt": 0,
        "tenant_id": tenant_id,
        "workspace_id": workspace_id,
        "user_id": user_id,
        "conversation_id": conversation_id,
        "round_id": round_id,
        "messages": messages,
        "last_user": last_user,
        "assistant_answer": assistant_answer,
        "created_at_s": time.time(),
        "prior_stm_summaries": list(prior_stm_summaries or []),
        "chunk_rounds": chunk_rounds,
        "trace_id": trace_id,
        "content_hash": ch,
    }


def push_distill_job(redis_server: FakeRedisServer, queue_key: str, job: Dict[str, Any]) -> None:
    payload = json.dumps(job, ensure_ascii=False).encode("utf-8")
    redis_server.resp_command("RPUSH", queue_key, payload)


def run_distill_worker(
    *,
    binary: Optional[Path] = None,
    once: bool = True,
    memory_service_url: str,
    env: Dict[str, Any],
    cwd: Path,
    timeout: float = 30.0,
    extra_args: Optional[Sequence[str]] = None,
) -> subprocess.CompletedProcess:
    bin_path = binary or find_binary("amf-distill-worker")
    if bin_path is None:
        raise AssertionError("amf-distill-worker binary is not built")
    merged = clean_base_env()
    merged.update({k: str(v) for k, v in env.items() if v is not None})
    cmd = [str(bin_path)]
    if once:
        cmd.append("--once")
    cmd += ["--memory-service-url", memory_service_url]
    if extra_args:
        cmd.extend(extra_args)
    return subprocess.run(
        cmd,
        cwd=str(cwd),
        env=merged,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


# ---------------------------------------------------------------------------
# Legacy SQLite seeding helper (for pre-seeding legacy records / auth store tests)
# ---------------------------------------------------------------------------


def hash_password_pbkdf2(password: str, iterations: int = 150_000) -> str:
    salt = secrets.token_bytes(16)
    digest = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, iterations)
    return f"pbkdf2_sha256${iterations}${b64url_encode(salt)}${b64url_encode(digest)}"

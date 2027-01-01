"""pytest configuration local to parity-tests/ (does not modify repo pytest.ini)."""

from __future__ import annotations

import os
import sys
from pathlib import Path
from typing import Any, Callable, Dict, Iterator, List

import pytest

_HERE = Path(__file__).resolve().parent
if str(_HERE) not in sys.path:
    sys.path.insert(0, str(_HERE))

import _helpers  # noqa: E402
from _helpers import AmfServer, FakeRedisServer, MockLLMServer  # noqa: E402

_COV_FLAGS = ("--cov", "--cov-report", "--cov-config", "--no-cov")


def _strip_cov_args(argv: List[str]) -> List[str]:
    out: List[str] = []
    i = 0
    while i < len(argv):
        a = argv[i]
        if a == "--no-cov":
            i += 1
            continue
        if any(a == f for f in ("--cov", "--cov-report", "--cov-config")):
            i += 2
            continue
        if any(a.startswith(f + "=") for f in ("--cov", "--cov-report", "--cov-config")):
            i += 1
            continue
        out.append(a)
        i += 1
    return out


def pytest_load_initial_conftests(early_config: Any, parser: Any, args: List[str]) -> None:
    # Root pytest.ini injects --cov=. --cov-report=html:htmlcov. Black-box subprocess
    # parity runs must not write htmlcov/.coverage into the repository root or
    # trace unrelated code, so drop those inherited ini flags early.
    try:
        ini_addopts = early_config.getini("addopts")
        if ini_addopts:
            cleaned = _strip_cov_args(list(ini_addopts))
            early_config._inicache["addopts"] = cleaned  # type: ignore[attr-defined]
    except Exception:
        pass
    args[:] = _strip_cov_args(args)


def pytest_configure(config: Any) -> None:
    try:
        config.option.cov_source = []
        config.option.cov_report = {}
        config.option.cov_config = None
        config.option.no_cov = True
    except Exception:
        pass
    try:
        config.pluginmanager.unregister(name="_cov")
    except Exception:
        pass
    for marker in (
        "parity: black-box HTTP parity test translated from original Python suite",
        "hermetic: runs without external network services",
        "live: requires A102_LIVE=1 / AMF_LIVE=1 and live provider env vars",
        "unit: unit-level parity",
        "integration: integration-level parity",
        "slow: slow test",
        "security: security / RBAC / isolation parity",
    ):
        config.addinivalue_line("markers", marker)


@pytest.fixture(autouse=True)
def _hermetic_process_env(monkeypatch: Any) -> Iterator[None]:
    monkeypatch.setenv("PYTHONDONTWRITEBYTECODE", "1")
    monkeypatch.delenv("DOTENV_PATH", raising=False)
    yield


@pytest.fixture(scope="session", autouse=True)
def _repo_runtime_guard() -> Iterator[None]:
    runtime = _helpers.REPO_ROOT / ".runtime"
    existed = runtime.exists()
    yield
    if not existed and runtime.exists():
        raise AssertionError(
            f"Tests created {runtime} in repository root; servers must run with cwd in temp dirs."
        )


@pytest.fixture(scope="session")
def amf_binary() -> Path:
    return _helpers.ensure_amf_binary()


@pytest.fixture
def fake_redis() -> Iterator[FakeRedisServer]:
    srv = FakeRedisServer().start()
    try:
        yield srv
    finally:
        srv.stop()


@pytest.fixture
def mock_llm() -> Iterator[MockLLMServer]:
    srv = MockLLMServer().start()
    try:
        yield srv
    finally:
        srv.stop()


@pytest.fixture
def server_factory(
    amf_binary: Path,
    fake_redis: FakeRedisServer,
    mock_llm: MockLLMServer,
) -> Iterator[Callable[..., AmfServer]]:
    spawned: List[AmfServer] = []

    def _make(**kwargs: Any) -> AmfServer:
        env = dict(kwargs.pop("env", {}) or {})
        merged_env: Dict[str, Any] = {}
        merged_env.update(fake_redis.env())
        if kwargs.get("enable_mock_llm", True):
            merged_env.update(mock_llm.env_for_chat())
        kwargs.pop("enable_mock_llm", None)
        merged_env.update(env)
        srv = AmfServer(binary=amf_binary, env=merged_env, **kwargs)
        spawned.append(srv)
        return srv

    try:
        yield _make
    finally:
        for srv in reversed(spawned):
            srv.close()


@pytest.fixture
def server(server_factory: Callable[..., AmfServer]) -> AmfServer:
    return server_factory()


@pytest.fixture
def admin_session(server: AmfServer) -> Dict[str, Any]:
    tok = server.login(_helpers.DEFAULT_ADMIN_USER, _helpers.DEFAULT_ADMIN_PASSWORD)
    token = tok["access_token"]
    return {
        "token": token,
        "refresh_token": tok["refresh_token"],
        "tenant_id": _helpers.DEFAULT_ADMIN_TENANT,
        "username": _helpers.DEFAULT_ADMIN_USER,
        "client": server.client(token=token, workspace_id="ws_default"),
    }


@pytest.fixture
def extra_cleanup() -> Iterator[List[Any]]:
    items: List[Any] = []
    try:
        yield items
    finally:
        for obj in reversed(items):
            try:
                obj.close()
            except Exception:
                pass

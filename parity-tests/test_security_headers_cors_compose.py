"""Black-box HTTP parity: security headers, CORS, prod auth, rate limit, compose security.

Translated from (at 9496a68):
  tests/unit/test_compose_security.py
  tests/unit/test_compose_async_distill.py (compose service wiring)
  tests/unit/test_gateway_deps_app.py (auth header vs cookie, admin dependency)
  tests/unit/test_gateway_health_and_jobs.py
  tests/unit/test_audit_remediation_regressions.py (P1-7 login rate limiter, secure cookies)
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
from pathlib import Path

import pytest

from _helpers import REPO_ROOT, assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _assert_security_headers(resp, prod: bool) -> None:
    h = resp.headers
    assert h.get("x-content-type-options", "").lower() == "nosniff", f"missing nosniff header in {dict(h)}"
    assert h.get("x-frame-options", "").upper() == "DENY", f"missing X-Frame-Options DENY in {dict(h)}"
    assert h.get("referrer-policy", "").lower() == "no-referrer", f"missing Referrer-Policy in {dict(h)}"
    pp = h.get("permissions-policy", "")
    assert "camera=()" in pp and "microphone=()" in pp and "geolocation=()" in pp, f"unexpected Permissions-Policy: {pp!r}"
    hsts = h.get("strict-transport-security")
    if prod:
        assert hsts is not None and "max-age=" in hsts, f"HSTS required in production, got {hsts!r}"


def test_security_headers_in_dev_and_prod(server_factory) -> None:
    dev_srv = server_factory(production=False)
    for path in ("/health", "/healthz", "/portal/v1/me"):
        r = dev_srv.client().get(path)
        _assert_security_headers(r, prod=False)

    prod_srv = server_factory(production=True)
    for path in ("/health", "/healthz", "/portal/v1/me"):
        r = prod_srv.client().get(path)
        _assert_security_headers(r, prod=True)


def test_secure_cookies_in_production(server_factory) -> None:
    prod_srv = server_factory(production=True, env={"AUTH_COOKIE_SECURE": "1"})
    r = prod_srv.client().post(
        "/portal/v1/login",
        json_body={"username": "admin", "password": "AdminPass123!"},
    )
    assert r.status == 200, r.text
    joined = "\n".join(r.get_all("set-cookie")).lower()
    assert "secure" in joined
    assert "httponly" in joined


def test_cors_policy_from_env(server_factory) -> None:
    srv = server_factory(
        env={"PORTAL_CORS_ORIGINS": "https://portal.example.com, https://admin.example.com"}
    )
    allowed = srv.client().get("/health", headers={"Origin": "https://portal.example.com"})
    assert allowed.headers.get("access-control-allow-origin") in {
        "https://portal.example.com",
        "*",
    }, f"allowed origin not reflected: {allowed.headers}"

    acao = allowed.headers.get("access-control-allow-origin")
    acac = allowed.headers.get("access-control-allow-credentials", "").lower()
    assert not (acao == "*" and acac == "true"), f"insecure wildcard+credentials CORS: {allowed.headers}"

    evil = srv.client().get("/health", headers={"Origin": "https://evil.example.net"})
    assert evil.headers.get("access-control-allow-origin") != "https://evil.example.net"

    pre_ok = srv.client().options(
        "/portal/v1/login",
        headers={
            "Origin": "https://portal.example.com",
            "Access-Control-Request-Method": "POST",
            "Access-Control-Request-Headers": "authorization,content-type",
        },
    )
    assert pre_ok.status in {200, 204}, pre_ok.text
    assert pre_ok.headers.get("access-control-allow-origin") in {
        "https://portal.example.com",
        "*",
    }
    methods = pre_ok.headers.get("access-control-allow-methods", "")
    if methods:
        assert "POST" in methods.upper()

    pre_evil = srv.client().options(
        "/portal/v1/login",
        headers={"Origin": "https://evil.example.net", "Access-Control-Request-Method": "POST"},
    )
    assert pre_evil.status in {200, 204, 400, 403}
    assert pre_evil.headers.get("access-control-allow-origin") != "https://evil.example.net"

    srv_alias = server_factory(
        env={"CORS_ALLOW_ORIGINS": "https://alias.example.com", "PORTAL_CORS_ORIGINS": ""}
    )
    r_alias = srv_alias.client().get("/health", headers={"Origin": "https://alias.example.com"})
    assert r_alias.headers.get("access-control-allow-origin") in {
        "https://alias.example.com",
        "*",
    }


def test_auth_required_in_prod_mode_and_no_privileged_service_actor(server_factory) -> None:
    prod_srv = server_factory(production=True)
    assert prod_srv.client().post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"}).status == 401
    assert_detail_error(prod_srv.client().get("/v1/memory/status"), 401)
    assert prod_srv.client().get("/v1/memory/status", headers={"x-agent-memory-service-key": "wrong-key"}).status == 401

    from _helpers import AmfServer

    srv_bad = AmfServer(
        production=True,
        env={"AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR": "1"},
        expect_boot=False,
    )
    try:
        with pytest.raises(RuntimeError):
            srv_bad.start()
    finally:
        srv_bad.close()

    srv_dev_secret = AmfServer(
        production=True,
        jwt_secret="dev-secret",
        auth_mode="unified",
        expect_boot=False,
    )
    try:
        with pytest.raises(RuntimeError):
            srv_dev_secret.start()
    finally:
        srv_dev_secret.close()


def test_login_rate_limit_ignores_spoofed_xff_by_default(server_factory) -> None:
    srv = server_factory(
        env={
            "LOGIN_RATE_LIMIT_DISABLED": "0",
            "LOGIN_RATE_LIMIT_MAX": "5",
            "LOGIN_RATE_LIMIT_WINDOW_S": "60",
        }
    )
    codes = []
    for i in range(20):
        r = srv.client().post(
            "/portal/v1/login",
            json_body={"username": "admin", "password": "definitely-wrong-password"},
            headers={"X-Forwarded-For": f"203.0.113.{i}"},
        )
        codes.append(r.status)
    # Original test_audit_remediation_regressions.py:673-684 (`test_p1_7_spoofed_xff_ignored_by_default`)
    # and rate_limit.py:128-141 (`if len(dq) >= self._max: return 429` before appending):
    # with LOGIN_RATE_LIMIT_MAX=5 and 20 attempts from one real IP, exactly 5 pass (non-429 -> 401/400)
    # and exactly 15 are throttled with 429. Spoofed XFF must not widen the quota.
    assert codes.count(429) == 15, f"expected exactly 15 rate-limited responses (429), got {codes}"
    assert codes.count(429) + codes.count(401) + codes.count(400) + codes.count(422) == 20, codes
    assert codes.count(200) == 0, f"all login passwords were wrong; none may return 200: {codes}"
    assert srv.client().get("/health").status in {200, 401}


def test_readyz_public_python_schema_and_consistency(server) -> None:
    """Original core_routes.py:493-507 (`readyz`):
    - Public (never 401), returns 200 {"ok": True, "dependencies": {...}} iff all dependencies ok,
      otherwise 503 {"detail": {"ok": False, "dependencies": {...}}} where dependencies includes redis.
    Never unconditionally assert 200: local dev environments commonly have no Redis/Neo4j up.
    """
    r = server.client().get("/readyz")
    assert r.status != 401, f"/readyz must be public: {r.status} {r.text}"
    assert r.status in {200, 503}, f"unexpected /readyz status {r.status}: {r.text}"
    body = r.json()
    assert isinstance(body, dict)
    if r.status == 200:
        assert body.get("ok") is True, body
        deps = body.get("dependencies")
        assert isinstance(deps, dict) and deps, body
        for name, info in deps.items():
            assert isinstance(info, dict) and info.get("ok") is True, (name, deps)
        assert deps.get("redis", {}).get("ok") is True
    else:
        detail = body.get("detail")
        assert isinstance(detail, dict), f"503 body must be {{'detail': ...}}: {body}"
        assert detail.get("ok") is False, body
        deps = detail.get("dependencies")
        assert isinstance(deps, dict) and deps, body
        assert any(v.get("ok") is False for v in deps.values() if isinstance(v, dict)), deps


def test_auth_bearer_header_takes_precedence_over_cookie(server) -> None:
    server.client().post(
        "/portal/v1/signup", json_body={"username": "hdruser", "password": "password123"}
    )
    hdr_tokens = server.login("hdruser", "password123")
    admin_tokens = server.login("admin", "AdminPass123!")

    c = server.client()
    c.cookies["portal_access_token"] = admin_tokens["access_token"]
    me = c.get("/portal/v1/me", headers={"Authorization": f"Bearer {hdr_tokens['access_token']}"})
    assert me.status == 200, me.text
    assert me.json()["id"] == "hdruser"

    bad_hdr = c.get("/portal/v1/me", headers={"Authorization": "Bearer invalid.token.here"})
    assert_detail_error(bad_hdr, 401)


# ---------------------------------------------------------------------------
# Compose configuration security (repo file contracts from 9496a68)
# ---------------------------------------------------------------------------


def test_compose_memory_service_key_and_no_host_port_publishing() -> None:
    compose_path = REPO_ROOT / "docker-compose.yml"
    if not compose_path.exists():
        pytest.skip("docker-compose.yml not present in repository")
    compose = compose_path.read_text(encoding="utf-8")

    assert "  memory:" in compose and "  gateway:" in compose and "  distill_worker:" in compose
    memory_block = compose.split("  memory:", 1)[1].split("  gateway:", 1)[0]
    assert "AGENT_MEMORY_SERVICE_API_KEY=${AGENT_MEMORY_SERVICE_API_KEY:?set AGENT_MEMORY_SERVICE_API_KEY}" in memory_block
    assert "ports:" not in memory_block, "memory service must not publish host ports in compose"
    assert "expose:" in memory_block

    gateway_block = compose.split("  gateway:", 1)[1].split("  distill_worker:", 1)[0]
    worker_block = compose.split("  distill_worker:", 1)[1].split("  portal:", 1)[0]
    required = "AGENT_MEMORY_SERVICE_API_KEY=${AGENT_MEMORY_SERVICE_API_KEY:?set AGENT_MEMORY_SERVICE_API_KEY}"
    assert required in gateway_block
    assert required in worker_block

    for bad in ("agent_memory_dev_password", "dev-secret", "dev-gateway-key"):
        assert bad not in compose, f"hardcoded default secret {bad} found in docker-compose.yml"
    for required_env in (
        "POSTGRES_PASSWORD=${POSTGRES_PASSWORD:?set POSTGRES_PASSWORD}",
        "NEO4J_PASSWORD=${NEO4J_PASSWORD:?set NEO4J_PASSWORD}",
        "AUTH_JWT_SECRET=${AUTH_JWT_SECRET:?set AUTH_JWT_SECRET}",
        "AUTH_REFRESH_TOKEN_HASH_SECRET=${AUTH_REFRESH_TOKEN_HASH_SECRET:?set AUTH_REFRESH_TOKEN_HASH_SECRET}",
        "PORTAL_SECRETS_KEY=${PORTAL_SECRETS_KEY:?set PORTAL_SECRETS_KEY}",
    ):
        assert required_env in compose, f"missing required compose env {required_env}"


def test_compose_prod_secrets_key_and_cookie_https_alignment() -> None:
    prod_path = REPO_ROOT / "docker-compose.prod.yml"
    if not prod_path.exists():
        pytest.skip("docker-compose.prod.yml not present")
    prod = prod_path.read_text(encoding="utf-8")
    gateway_block = prod.split("  gateway:", 1)[1].split("  distill_worker:", 1)[0]
    assert "PORTAL_SECRETS_KEY=${PORTAL_SECRETS_KEY:?set PORTAL_SECRETS_KEY in .env}" in gateway_block

    caddy = REPO_ROOT / "deploy" / "Caddyfile"
    if caddy.exists():
        text = caddy.read_text(encoding="utf-8")
        non_comment = "\n".join(
            ln for ln in text.splitlines() if ln.strip() and not ln.strip().startswith("#")
        )
        assert ":80 {" not in non_comment
        assert "{$CADDY_SITE_ADDRESS:localhost} {" in non_comment
        assert "reverse_proxy gateway:8080" in non_comment
        assert "AUTH_COOKIE_SECURE=${AUTH_COOKIE_SECURE:-1}" in prod
        assert "CADDY_SITE_ADDRESS=${CADDY_SITE_ADDRESS:-localhost}" in prod


def test_compose_async_distill_worker_wiring() -> None:
    compose_path = REPO_ROOT / "docker-compose.yml"
    if not compose_path.exists():
        pytest.skip("docker-compose.yml not present")
    compose = compose_path.read_text(encoding="utf-8")
    gw_block = compose.split("  gateway:", 1)[1].split("  distill_worker:", 1)[0]
    assert (
        "MEMORY_DISTILL_ENABLED=${MEMORY_DISTILL_ENABLED:-1}" in gw_block
        or "MEMORY_DISTILL_ENABLED: ${MEMORY_DISTILL_ENABLED:-1}" in gw_block
    )
    assert (
        "MEMORY_DISTILL_EVERY_N_ROUNDS=${MEMORY_DISTILL_EVERY_N_ROUNDS:-1}" in gw_block
        or "MEMORY_DISTILL_EVERY_N_ROUNDS: ${MEMORY_DISTILL_EVERY_N_ROUNDS:-1}" in gw_block
    )
    assert "PREFERENCE_EXTRACT_LLM_WHEN_NO_RULE" not in gw_block

    worker_block = compose.split("  distill_worker:", 1)[1]
    assert (
        "MEMORY_DISTILL_ENABLED=${MEMORY_DISTILL_ENABLED:-1}" in worker_block
        or "MEMORY_DISTILL_ENABLED: ${MEMORY_DISTILL_ENABLED:-1}" in worker_block
    )
    assert "MEMORY_DISTILL_STORE_PREFERENCES" in worker_block
    assert "depends_on:" in worker_block


def _resolve_compose_vars(value, env):
    """Minimal Compose `${VAR:-default}` / `${VAR-default}` / `$${VAR}` interpolation for fallback."""
    import re

    if isinstance(value, dict):
        return {k: _resolve_compose_vars(v, env) for k, v in value.items()}
    if isinstance(value, list):
        return [_resolve_compose_vars(v, env) for v in value]
    if not isinstance(value, str):
        return value
    placeholder = "\x00LIT_DOLLAR\x00"
    s = value.replace("$${", placeholder)
    pattern = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)(:?[-?])?([^}]*)\}")
    while True:
        m = pattern.search(s)
        if not m:
            break
        name, op, arg = m.group(1), m.group(2) or "", m.group(3)
        present = name in env and (env[name] != "" if op.startswith(":") else True)
        if op in ("-", ":-"):
            rep = env[name] if present else arg
        elif op in ("?", ":?"):
            if not present:
                raise AssertionError(f"required env {name} missing in compose interpolation")
            rep = env[name]
        else:
            rep = env.get(name, "")
        s = s[: m.start()] + rep + s[m.end() :]
    return s.replace(placeholder, "${")


def _merged_yaml_services(raw: dict, env: dict) -> dict:
    anchor = raw.get("x-amf-common-env") or {}
    services = {}
    for name, spec in (raw.get("services") or {}).items():
        env_map = {}
        env_map.update(anchor)
        env_map.update(spec.get("environment") or {})
        spec_copy = dict(spec)
        spec_copy["environment"] = _resolve_compose_vars(env_map, env)
        if "healthcheck" in spec:
            spec_copy["healthcheck"] = _resolve_compose_vars(spec["healthcheck"], env)
        services[name] = spec_copy
    return services


def _load_rust_compose_services(compose_filename: str, extra_env: dict | None = None) -> dict:
    path = REPO_ROOT / compose_filename
    clean_env = {
        k: v
        for k, v in os.environ.items()
        if k not in ("MEMORY_SERVICE_API_KEY", "AGENT_MEMORY_SERVICE_API_KEY")
    }
    clean_env.update(extra_env or {})

    if shutil.which("docker"):
        proc = subprocess.run(
            ["docker", "compose", "-f", str(path), "config", "--format", "json"],
            cwd=str(REPO_ROOT),
            env=clean_env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        if proc.returncode == 0:
            parsed = json.loads(proc.stdout)
            return parsed["services"]

    import yaml  # PyYAML

    raw = yaml.safe_load(path.read_text(encoding="utf-8"))
    return _merged_yaml_services(raw, clean_env)


def test_rust_dev_compose_service_keys_and_upstream_env_coherent() -> None:
    """H10/H6 regression gate on docker-compose.rust.yml and docker-compose.rust.prod.yml:
    - With host keys unset, gateway, memory, and distill_worker all receive the SAME non-empty
      default key (`dev-local-memory-key`) for BOTH `MEMORY_SERVICE_API_KEY` and
      `AGENT_MEMORY_SERVICE_API_KEY` (no empty `""` shadowing).
    - With host `AGENT_MEMORY_SERVICE_API_KEY=custom123` and `MEMORY_SERVICE_API_KEY` unset,
      all three services get `custom123` for both variables.
    - Dev `gateway` never sets empty `AMF_GATEWAY_UPSTREAM` / `MEMORY_SERVICE_URL` (so no `Some("")`
      upstream proxy breakage), and `memory` never proxies upstream to itself.
    - Production compose memory service uses service-key auth without empty upstream vars.
    """
    for extra in ({}, {"AGENT_MEMORY_SERVICE_API_KEY": "custom123"}):
        expected = "dev-local-memory-key" if not extra else "custom123"
        services = _load_rust_compose_services("docker-compose.rust.yml", extra)
        for svc in ("gateway", "memory", "distill_worker"):
            env = services[svc]["environment"]
            assert env.get("MEMORY_SERVICE_API_KEY") == expected, (svc, env.get("MEMORY_SERVICE_API_KEY"))
            assert env.get("AGENT_MEMORY_SERVICE_API_KEY") == expected, (
                svc,
                env.get("AGENT_MEMORY_SERVICE_API_KEY"),
            )
        gw_env = services["gateway"]["environment"]
        assert not gw_env.get("AMF_GATEWAY_UPSTREAM"), gw_env.get("AMF_GATEWAY_UPSTREAM")
        assert not gw_env.get("MEMORY_SERVICE_URL"), gw_env.get("MEMORY_SERVICE_URL")
        mem_env = services["memory"]["environment"]
        assert not mem_env.get("AMF_GATEWAY_UPSTREAM")
        assert not mem_env.get("MEMORY_SERVICE_URL")
        assert "ports" not in services["memory"] or not services["memory"]["ports"]

    prod_services = _load_rust_compose_services(
        "docker-compose.rust.prod.yml",
        {
            "AGENT_MEMORY_SERVICE_API_KEY": "prod-mem-key-1234567890",
            "AGENT_GATEWAY_API_KEY": "prod-gw-key-1234567890",
            "AUTH_JWT_SECRET": "prod-jwt-secret-0123456789abcdef-0123456789abcdef",
            "AUTH_REFRESH_TOKEN_HASH_SECRET": "prod-refresh-hash-secret-0123456789abcdef",
            "PORTAL_SECRETS_KEY": "prod-portal-secrets-key-0123456789abcdef",
            "POSTGRES_PASSWORD": "prod-pg-pass-1234567890",
            "NEO4J_PASSWORD": "prod-neo4j-pass-1234567890",
        },
    )
    pm = prod_services["memory"]["environment"]
    assert not pm.get("AMF_GATEWAY_UPSTREAM")
    assert not pm.get("MEMORY_SERVICE_URL")
    assert pm.get("AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV") == "0"

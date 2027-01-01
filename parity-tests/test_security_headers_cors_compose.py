"""Black-box HTTP parity: security headers, CORS, prod auth, rate limit, compose security.

Translated from (at 9496a68):
  tests/unit/test_compose_security.py
  tests/unit/test_compose_async_distill.py (compose service wiring)
  tests/unit/test_gateway_deps_app.py (auth header vs cookie, admin dependency)
  tests/unit/test_gateway_health_and_jobs.py
  tests/unit/test_audit_remediation_regressions.py (P1-7 login rate limiter, secure cookies)
"""

from __future__ import annotations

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
    assert 429 in codes, f"expected rate limiting (429) after repeated failed logins, got {codes}"
    assert codes.count(429) >= 10, f"expected spoofed XFF to be ignored by default, got {codes}"
    assert srv.client().get("/health").status in {200, 401}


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

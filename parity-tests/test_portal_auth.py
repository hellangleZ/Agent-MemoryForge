"""Black-box HTTP parity: portal auth, refresh rotation, cookies, roles, SQLite store.

Translated from (at 9496a68):
  tests/unit/test_portal_auth.py
  tests/unit/test_portal_auth_store_sqlite.py
  tests/unit/test_audit_remediation_regressions.py (P1-6 atomic refresh rotation)
  tests/unit/test_portal_usage_quota.py (explicit user role vs admin tenant)
"""

from __future__ import annotations

import concurrent.futures
import sqlite3
import time
from pathlib import Path

import pytest

from _helpers import (
    DEFAULT_ADMIN_PASSWORD,
    DEFAULT_ADMIN_USER,
    HttpClient,
    assert_detail_error,
    decode_jwt_claims,
    hash_password_pbkdf2,
    make_jwt,
)

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _signup(server, username: str, password: str, expect: int = 200):
    r = server.client().post(
        "/portal/v1/signup",
        json_body={"username": username, "password": password},
    )
    assert r.status == expect, f"signup {username}: expected {expect}, got {r.status}: {r.text}"
    if expect == 200:
        body = r.json()
        assert isinstance(body, dict) and body.get("status") == "success"
    return r


def test_signup_login_me_and_refresh_rotation(server) -> None:
    _signup(server, "alice", "pw12345678")
    # Duplicate signup -> 400 user already exists
    detail = assert_detail_error(
        server.client().post(
            "/portal/v1/signup",
            json_body={"username": "alice", "password": "pw12345678"},
        ),
        400,
    )
    assert "already exists" in str(detail)

    tokens = server.login("alice", "pw12345678")
    assert tokens["access_token"]
    assert tokens["refresh_token"]
    assert tokens["expires_in"] > 0

    claims = decode_jwt_claims(tokens["access_token"])
    assert claims["sub"] == "alice"
    assert claims["tenant_id"] == "t_alice"

    me = server.client(token=tokens["access_token"]).get("/portal/v1/me")
    assert me.status == 200, me.text
    me_body = me.json()
    assert me_body["id"] == "alice"
    assert me_body["role"] == "user"
    assert me_body["email"] == "alice@local"
    assert me_body.get("created_at")

    # First rotation
    r1 = server.client().post(
        "/portal/v1/token/refresh",
        json_body={"refresh_token": tokens["refresh_token"]},
    )
    assert r1.status == 200, r1.text
    rt2 = r1.json()["refresh_token"]
    assert rt2 and rt2 != tokens["refresh_token"]
    assert r1.json()["access_token"]

    # Second rotation of new token succeeds and keeps rotating
    r2 = server.client().post(
        "/portal/v1/token/refresh",
        json_body={"refresh_token": rt2},
    )
    assert r2.status == 200, r2.text
    rt3 = r2.json()["refresh_token"]
    assert rt3 and rt3 != rt2

    # Reusing the original refresh token revokes the whole family.
    assert_detail_error(
        server.client().post(
            "/portal/v1/token/refresh",
            json_body={"refresh_token": tokens["refresh_token"]},
        ),
        401,
    )
    # Even the latest token in that family is now revoked.
    assert_detail_error(
        server.client().post(
            "/portal/v1/token/refresh",
            json_body={"refresh_token": rt3},
        ),
        401,
    )


def test_concurrent_refresh_rotation_is_atomic(server) -> None:
    _signup(server, "racer", "password123")
    tokens = server.login("racer", "password123")
    rt = tokens["refresh_token"]

    def _rotate_once(_: int) -> int:
        c = server.client()
        r = c.post("/portal/v1/token/refresh", json_body={"refresh_token": rt})
        return r.status

    with concurrent.futures.ThreadPoolExecutor(max_workers=8) as ex:
        statuses = list(ex.map(_rotate_once, range(8)))

    assert statuses.count(200) == 1, f"expected exactly 1 winner, got {statuses}"
    assert all(s in {200, 401, 409, 429} for s in statuses), statuses
    # Python's atomic SQLite store returns ValueError -> HTTP 401 for all losers.
    assert statuses.count(401) == 7, f"expected 7 rejected refreshes, got {statuses}"


def test_logout_revokes_refresh_family(server) -> None:
    _signup(server, "bob", "password123")
    tokens = server.login("bob", "password123")
    r = server.client().post(
        "/portal/v1/logout",
        json_body={"refresh_token": tokens["refresh_token"]},
    )
    assert r.status == 200, r.text
    assert r.json().get("status") == "success"
    assert_detail_error(
        server.client().post(
            "/portal/v1/token/refresh",
            json_body={"refresh_token": tokens["refresh_token"]},
        ),
        401,
    )


def test_logout_allows_empty_body_for_cookie_only_flow(server) -> None:
    c = server.client()
    for body in (None, {}, {"refresh_token": None}):
        r = c.post("/portal/v1/logout", json_body=body)
        assert r.status == 200, r.text
        assert r.json().get("status") == "success"


def test_refresh_token_expires_server_side(server) -> None:
    _signup(server, "erin", "password123")
    tokens = server.login("erin", "password123")
    db_path = Path(server.env["PORTAL_AUTH_DB"])
    assert db_path.exists(), f"expected SQLite auth store at {db_path}"
    with sqlite3.connect(str(db_path), timeout=10) as conn:
        cur = conn.execute("UPDATE portal_refresh_tokens SET expires_at=0 WHERE revoked=0")
        assert cur.rowcount >= 1
        conn.commit()

    assert_detail_error(
        server.client().post(
            "/portal/v1/token/refresh",
            json_body={"refresh_token": tokens["refresh_token"]},
        ),
        401,
    )


def test_bearer_token_accepts_cookie_and_sets_cookie_attributes(server) -> None:
    _signup(server, "cookie_user", "password123")
    c = server.client()
    login = c.post(
        "/portal/v1/login",
        json_body={"username": "cookie_user", "password": "password123"},
    )
    assert login.status == 200
    set_cookies = login.get_all("set-cookie")
    joined = "\n".join(set_cookies).lower()
    assert "portal_access_token=" in joined
    assert "portal_refresh_token=" in joined
    assert "httponly" in joined
    assert "samesite=lax" in joined
    assert "portal_access_token" in c.cookies and "portal_refresh_token" in c.cookies

    # Cookie-only access to /me (no Authorization header).
    me = c.get("/portal/v1/me")
    assert me.status == 200, me.text
    assert me.json()["id"] == "cookie_user"

    # Cookie-only refresh (no JSON body required).
    old_rt = c.cookies["portal_refresh_token"]
    refreshed = c.post("/portal/v1/token/refresh")
    assert refreshed.status == 200, refreshed.text
    assert refreshed.json()["refresh_token"] != old_rt

    # Cookie-only logout clears cookies and revokes refresh family.
    rt_now = c.cookies.get("portal_refresh_token", refreshed.json()["refresh_token"])
    out = c.post("/portal/v1/logout")
    assert out.status == 200
    assert "portal_access_token" not in c.cookies
    assert_detail_error(
        server.client().post(
            "/portal/v1/token/refresh", json_body={"refresh_token": rt_now}
        ),
        401,
    )
    assert_detail_error(c.get("/portal/v1/me", use_cookies=False), 401)


def test_password_change_updates_credentials_and_revokes_refresh_tokens(server) -> None:
    _signup(server, "carol", "initialpw123")
    tokens = server.login("carol", "initialpw123")

    # Wrong current password -> 401
    assert_detail_error(
        server.client(token=tokens["access_token"]).post(
            "/portal/v1/password/change",
            json_body={"current_password": "wrong-password", "new_password": "brandnewpw123"},
        ),
        401,
    )
    # Too-short new password (<8) -> 422
    assert_detail_error(
        server.client(token=tokens["access_token"]).post(
            "/portal/v1/password/change",
            json_body={"current_password": "initialpw123", "new_password": "short"},
        ),
        422,
    )

    ok = server.client(token=tokens["access_token"]).post(
        "/portal/v1/password/change",
        json_body={"current_password": "initialpw123", "new_password": "brandnewpw123"},
    )
    assert ok.status == 200, ok.text
    assert ok.json().get("status") == "success"

    # Old password no longer authenticates; new password does.
    server.login("carol", "initialpw123", expect=401)
    new_tokens = server.login("carol", "brandnewpw123", expect=200)
    assert new_tokens["access_token"]

    # Pre-change refresh token was revoked.
    assert_detail_error(
        server.client().post(
            "/portal/v1/token/refresh",
            json_body={"refresh_token": tokens["refresh_token"]},
        ),
        401,
    )


def test_auth_rejects_missing_malformed_expired_and_wrong_audience_tokens(server) -> None:
    c = server.client()
    assert_detail_error(c.get("/portal/v1/me"), 401)
    assert_detail_error(c.get("/portal/v1/me", headers={"Authorization": "bad"}), 401)
    assert_detail_error(c.get("/portal/v1/me", headers={"Authorization": "Bearer not.a.jwt"}), 401)

    expired = server.token("alice", "t_alice", exp_offset=-120)
    assert_detail_error(server.client(token=expired).get("/portal/v1/me"), 401)

    wrong_secret = make_jwt({"sub": "alice", "tenant_id": "t_alice"}, secret="wrong-secret")
    assert_detail_error(server.client(token=wrong_secret).get("/portal/v1/me"), 401)

    wrong_aud = make_jwt({"sub": "alice", "tenant_id": "t_alice", "aud": "other-api"}, secret=server.jwt_secret)
    assert_detail_error(server.client(token=wrong_aud).get("/portal/v1/me"), 401)


def test_signup_disabled_returns_403(server_factory) -> None:
    srv = server_factory(signup_enabled=False)
    assert_detail_error(
        srv.client().post(
            "/portal/v1/signup", json_body={"username": "nope", "password": "password123"}
        ),
        403,
    )


def test_admin_vs_user_roles(server) -> None:
    _signup(server, "plainuser", "password123")
    user_tok = server.login("plainuser", "password123")["access_token"]
    admin_tok = server.admin_token()

    # Admin can list users; normal user gets 403 admin required.
    assert_detail_error(server.client(token=user_tok).get("/portal/v1/admin/users"), 403)
    r = server.client(token=admin_tok).get("/portal/v1/admin/users")
    assert r.status == 200, r.text
    body = r.json()
    assert isinstance(body.get("users"), list) and isinstance(body.get("total"), int)
    assert body["total"] == len(body["users"])
    admin_entry = next((u for u in body["users"] if u["id"] == DEFAULT_ADMIN_USER), None)
    assert admin_entry is not None and admin_entry["role"] == "admin"

    # Explicit user role in an admin-named tenant is still non-admin when stored as user.
    srv2_client = server.client(token=admin_tok)
    created = srv2_client.post(
        "/portal/v1/admin/users",
        json_body={
            "username": "nonadmin_in_admin_tenant",
            "password": "password123",
            "role": "user",
            "tenant_id": "admin_custom",
        },
    )
    # Python _assert_tenant_scope only allows creating users in own tenant unless platform admin.
    # Our bootstrap admin has tenant_id "admin" (platform admin), so it is allowed.
    assert created.status == 200, created.text
    tok = server.login("nonadmin_in_admin_tenant", "password123")["access_token"]
    me = server.client(token=tok).get("/portal/v1/me").json()
    assert me["role"] == "user", f"explicit user role must win over admin-named tenant: {me}"
    assert_detail_error(server.client(token=tok).get("/portal/v1/admin/users"), 403)


def test_sqlite_auth_store_persists_user_role_and_tokens_across_restart(server_factory) -> None:
    srv = server_factory()
    _signup(srv, "persisted", "firstpass123")

    # Create a second admin via admin API and verify role=admin persists.
    admin_tok = srv.admin_token()
    r = srv.client(token=admin_tok).post(
        "/portal/v1/admin/users",
        json_body={"username": "second_admin", "password": "adminpass99", "role": "admin"},
    )
    assert r.status == 200, r.text
    assert r.json()["data"]["role"] == "admin"

    before_tokens = srv.login("persisted", "firstpass123")
    db_path = Path(srv.env["PORTAL_AUTH_DB"])
    assert db_path.exists()

    # Restart server in-place (same DB paths and port) — auth survives.
    srv.restart()

    after_login = srv.login("persisted", "firstpass123")
    assert after_login["access_token"]
    me = srv.client(token=after_login["access_token"]).get("/portal/v1/me")
    assert me.status == 200 and me.json()["id"] == "persisted"

    # Refresh token issued before restart remains valid after restart.
    rr = srv.client().post(
        "/portal/v1/token/refresh",
        json_body={"refresh_token": before_tokens["refresh_token"]},
    )
    assert rr.status == 200, rr.text

    # Admin role persisted across restart.
    adm_login = srv.login("second_admin", "adminpass99")
    me_adm = srv.client(token=adm_login["access_token"]).get("/portal/v1/me").json()
    assert me_adm["role"] == "admin"


def test_sqlite_auth_store_migrates_legacy_role_column(amf_binary) -> None:
    from _helpers import AmfServer

    srv = AmfServer(
        binary=amf_binary,
        bootstrap_admin=True,
        expect_boot=False,
    )
    try:
        db = Path(srv.env["PORTAL_AUTH_DB"])
        db.parent.mkdir(parents=True, exist_ok=True)
        with sqlite3.connect(str(db)) as conn:
            conn.execute(
                """
                CREATE TABLE portal_users (
                  username TEXT PRIMARY KEY,
                  password_hash TEXT NOT NULL,
                  tenant_id TEXT NOT NULL,
                  created_at INTEGER NOT NULL
                );
                """
            )
            conn.execute(
                "INSERT INTO portal_users(username, password_hash, tenant_id, created_at) VALUES (?,?,?,?)",
                ("legacy_root", hash_password_pbkdf2("legacypw123"), "admin_legacy", int(time.time())),
            )
            conn.commit()

        srv.start()
        tokens = srv.login("legacy_root", "legacypw123")
        me = srv.client(token=tokens["access_token"]).get("/portal/v1/me").json()
        assert me["role"] == "admin"

        # Column physically migrated.
        with sqlite3.connect(str(db)) as conn:
            cols = {r[1] for r in conn.execute("PRAGMA table_info(portal_users)").fetchall()}
        assert "role" in cols
    finally:
        srv.close()

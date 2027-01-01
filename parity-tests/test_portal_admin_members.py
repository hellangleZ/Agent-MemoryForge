"""Black-box HTTP parity: portal admin users, workspaces, members, cross-tenant RBAC.

Translated from (at 9496a68):
  tests/unit/test_portal_admin_members.py
  tests/unit/test_portal_routes_extra.py (workspace/member/tool/access cases)
"""

from __future__ import annotations

import pytest

from _helpers import assert_detail_error, unwrap_data

pytestmark = [pytest.mark.parity, pytest.mark.hermetic, pytest.mark.security]


@pytest.fixture
def admin_ctx(server):
    tok = server.login("admin", "AdminPass123!")["access_token"]
    return {
        "token": tok,
        "client": server.client(token=tok, workspace_id="ws_default"),
        "server": server,
    }


def test_admin_users_crud_and_guards(admin_ctx) -> None:
    srv = admin_ctx["server"]
    admin_c = admin_ctx["client"]

    # Non-admin cannot touch /admin/users
    r = admin_c.post(
        "/portal/v1/admin/users",
        json_body={"username": "alice_emp", "password": "password123", "role": "user"},
    )
    assert r.status == 200, r.text
    u = r.json()["data"]
    assert u["id"] == "alice_emp"
    assert u["role"] == "user"
    assert u["tenant_id"] == "admin"

    # User can login and fails _require_admin on admin routes
    user_tok = srv.login("alice_emp", "password123")["access_token"]
    uc = srv.client(token=user_tok, workspace_id="ws_default")
    for method, path in (
        ("GET", "/portal/v1/admin/users"),
        ("POST", "/portal/v1/admin/users"),
        ("GET", "/portal/v1/workspaces"),
        ("GET", "/portal/v1/admin/quotas"),
        ("GET", "/portal/v1/admin/usage"),
    ):
        resp = uc.request(method, path, json_body={} if method == "POST" else None)
        assert_detail_error(resp, 403)

    # List users contains alice_emp
    lst = admin_c.get("/portal/v1/admin/users")
    assert lst.status == 200
    body = lst.json()
    assert body["total"] >= 2
    ids = [x["id"] for x in body["users"]]
    assert "alice_emp" in ids and "admin" in ids

    # Duplicate username -> 400
    assert_detail_error(
        admin_c.post(
            "/portal/v1/admin/users",
            json_body={"username": "alice_emp", "password": "password123", "role": "user"},
        ),
        400,
    )
    # Original portal_routes.py:1481-1482 rejects non-admin/user roles with HTTPException(400)
    # (role is `str`, not a Pydantic enum, so schema validation does not trigger 422).
    assert_detail_error(
        admin_c.post(
            "/portal/v1/admin/users",
            json_body={"username": "role_bad", "password": "password123", "role": "owner"},
        ),
        400,
    )
    # Original portal_routes.py:188 AdminUserCreateRequest.password has Field(min_length=8)
    # -> Pydantic 422 before handler runs.
    assert_detail_error(
        admin_c.post(
            "/portal/v1/admin/users",
            json_body={"username": "shortpw", "password": "pw", "role": "user"},
        ),
        422,
    )

    # PATCH role user -> admin in same tenant
    patched = admin_c.patch("/portal/v1/admin/users/alice_emp", json_body={"role": "admin"})
    assert patched.status == 200, patched.text
    assert patched.json()["data"]["role"] == "admin"

    # PATCH invalid role / empty body -> 400
    assert_detail_error(admin_c.patch("/portal/v1/admin/users/alice_emp", json_body={"role": "superuser"}), 400)
    assert_detail_error(admin_c.patch("/portal/v1/admin/users/alice_emp", json_body={}), 400)
    assert_detail_error(admin_c.patch("/portal/v1/admin/users/no_such_user", json_body={"role": "user"}), 404)

    # Admin cannot change own role or delete self or reset own password via admin endpoint
    assert_detail_error(admin_c.patch("/portal/v1/admin/users/admin", json_body={"role": "user"}), 400)
    assert_detail_error(admin_c.delete("/portal/v1/admin/users/admin"), 400)
    assert_detail_error(
        admin_c.post("/portal/v1/admin/users/admin/password", json_body={"new_password": "someotherpass123"}),
        400,
    )

    # Admin reset another user's password revokes refresh tokens and updates login
    emp_tok = srv.login("alice_emp", "password123")
    old_rt = emp_tok["refresh_token"]
    reset = admin_c.post(
        "/portal/v1/admin/users/alice_emp/password",
        json_body={"new_password": "resetpass456"},
    )
    assert reset.status == 200, reset.text
    assert reset.json()["data"]["revoked_refresh_tokens"] >= 1
    assert_detail_error(
        srv.client().post("/portal/v1/token/refresh", json_body={"refresh_token": old_rt}),
        401,
    )
    srv.login("alice_emp", "password123", expect=401)
    srv.login("alice_emp", "resetpass456", expect=200)

    # Create a second user with quota + membership and delete them: quotas and memberships cleaned up
    admin_c.post(
        "/portal/v1/admin/users",
        json_body={"username": "todelete", "password": "password123", "role": "user"},
    )
    q = admin_c.post(
        "/portal/v1/admin/quotas",
        json_body={"workspace_id": "ws_default", "user_id": "todelete", "monthly_token_quota": 100, "enabled": True},
    )
    assert q.status == 200, q.text
    m = admin_c.post("/portal/v1/workspaces/ws_default/members", json_body={"user_id": "todelete", "role": "member"})
    assert m.status == 200, m.text

    deleted = admin_c.delete("/portal/v1/admin/users/todelete")
    assert deleted.status == 200, deleted.text
    srv.login("todelete", "password123", expect=401)
    quotas = admin_c.get("/portal/v1/admin/quotas?user_id=todelete")
    assert quotas.status == 200
    assert quotas.json()["data"]["total"] == 0
    members_after = admin_c.get("/portal/v1/workspaces/ws_default/members").json()
    assert all(m["user_id"] != "todelete" for m in members_after.get("members", []))
    assert_detail_error(admin_c.delete("/portal/v1/admin/users/todelete"), 404)


def test_workspaces_and_members_crud_and_rbac(admin_ctx) -> None:
    srv = admin_ctx["server"]
    ac = admin_ctx["client"]

    # Default workspace is protected from deletion
    assert_detail_error(ac.delete("/portal/v1/workspaces/ws_default"), 400)

    # Default workspace always listed for tenant admin
    wl = ac.get("/portal/v1/workspaces")
    assert wl.status == 200, wl.text
    wbody = wl.json()
    assert wbody["total"] == len(wbody["workspaces"])
    assert "ws_default" in {w["id"] for w in wbody["workspaces"]}

    # Workspace detail contract
    wd = ac.get("/portal/v1/workspaces/ws_default")
    assert wd.status == 200, wd.text
    wdb = wd.json()
    assert wdb["id"] == "ws_default"
    assert isinstance(wdb.get("config"), dict)
    assert isinstance(wdb.get("name"), str) and wdb.get("created_at")

    # Members add (insert) -> upsert role -> list -> remove
    add1 = ac.post("/portal/v1/workspaces/ws_team/members", json_body={"user_id": "u1", "role": "member"})
    assert add1.status == 200, add1.text
    assert any(m["user_id"] == "u1" for m in add1.json()["members"])

    # Ensure workspace record created
    ws_ids = {w["id"] for w in ac.get("/portal/v1/workspaces").json()["workspaces"]}
    assert "ws_team" in ws_ids

    # Upsert existing member updates role without duplicating
    add2 = ac.post("/portal/v1/workspaces/ws_team/members", json_body={"user_id": "u1", "role": "owner"})
    assert add2.status == 200
    matches = [m for m in add2.json()["members"] if m["user_id"] == "u1"]
    assert len(matches) == 1
    assert matches[0]["role"] == "owner"

    # Original portal_routes.py:1398-1401 strips user_id and raises HTTPException(400)
    # (WorkspaceMemberRequest.user_id is plain `str`, so "  " passes Pydantic).
    assert_detail_error(
        ac.post("/portal/v1/workspaces/ws_team/members", json_body={"user_id": "  ", "role": "member"}),
        400,
    )

    # Delete member -> success, missing member -> 404
    rm = ac.delete("/portal/v1/workspaces/ws_team/members/u1")
    assert rm.status == 200
    assert all(m["user_id"] != "u1" for m in rm.json()["members"])
    assert_detail_error(ac.delete("/portal/v1/workspaces/ws_team/members/u1"), 404)

    # Member access rules:
    # 1) Add real user bob to ws_team as plain "member".
    ac.post("/portal/v1/admin/users", json_body={"username": "wsbob", "password": "password123", "role": "user"})
    ac.post("/portal/v1/workspaces/ws_team/members", json_body={"user_id": "wsbob", "role": "member"})
    bob_tok = srv.login("wsbob", "password123")["access_token"]
    bob_c = srv.client(token=bob_tok, workspace_id="ws_team")

    # Plain member can read workspace config & members-scoped data, but CANNOT write workspace config/policy/secrets
    assert bob_c.get("/portal/v1/workspace/config").status == 200
    assert_detail_error(
        bob_c.post("/portal/v1/tools/policy", json_body={"allowlist": [], "denylist": [], "overrides": {}}),
        403,
    )
    assert_detail_error(
        bob_c.post("/portal/v1/workspace/config", json_body={"system_prompt": "evil"}),
        403,
    )
    assert_detail_error(
        bob_c.post("/portal/v1/workspace/secrets", json_body={"values": {"API_KEY": "x"}, "clear": []}),
        403,
    )

    # Non-member ws_private: register workspace in portal_config.json with explicit
    # workspace_members so access checks deny non-members with 403 (Python fixture).
    import json as _json

    cfg_path = srv.runtime_dir / "portal_config.json"
    cfg = _json.loads(cfg_path.read_text(encoding="utf-8")) if cfg_path.exists() else {}
    cfg.setdefault("workspaces", {}).setdefault("admin", {})["ws_private"] = {"id": "ws_private", "owner": "admin"}
    cfg.setdefault("workspace_members", {}).setdefault("admin", {})["ws_private"] = [
        {"user_id": "admin", "role": "owner"}
    ]
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    cfg_path.write_text(_json.dumps(cfg, ensure_ascii=False), encoding="utf-8")
    admin_created_ws = ac.post(
        "/portal/v1/workspace/config",
        headers={"x-workspace-id": "ws_private"},
        json_body={"system_prompt": "private prompt"},
    )
    assert admin_created_ws.status == 200, admin_created_ws.text
    priv_bob = bob_c.get("/portal/v1/workspace/config", headers={"x-workspace-id": "ws_private"})
    assert_detail_error(priv_bob, 403)

    # Plain member CAN read and chat in ws_default (P0-3 regression).
    bob_def = srv.client(token=bob_tok, workspace_id="ws_default")
    assert bob_def.get("/portal/v1/workspace/config").status == 200
    # ws_default write endpoints require owner/admin member_role for non-admin users.
    assert_detail_error(
        bob_def.post("/portal/v1/tools/policy", json_body={"allowlist": ["x"], "denylist": [], "overrides": {}}),
        403,
    )
    assert_detail_error(
        bob_def.post("/portal/v1/agents", json_body={"id": "evil_agent", "system_prompt": "x"}),
        403,
    )

    # Delete non-default workspace removes it and cleans workspace-scoped configs.
    ac.post("/portal/v1/workspace/config", headers={"x-workspace-id": "ws_team"}, json_body={"system_prompt": "team prompt"})
    ac.post("/portal/v1/workspace/secrets", headers={"x-workspace-id": "ws_team"}, json_body={"values": {"NEON_API_KEY": "secretval"}, "clear": []})
    ac.post("/portal/v1/tools/policy", headers={"x-workspace-id": "ws_team"}, json_body={"allowlist": ["a"], "denylist": [], "overrides": {}})
    del_ws = ac.delete("/portal/v1/workspaces/ws_team")
    assert del_ws.status == 200, del_ws.text
    ws_ids_after = {w["id"] for w in ac.get("/portal/v1/workspaces").json()["workspaces"]}
    assert "ws_team" not in ws_ids_after

    assert_detail_error(ac.delete("/portal/v1/workspaces/nonexistent_ws_xyz"), 404)

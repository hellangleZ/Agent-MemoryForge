"""Black-box HTTP parity: memory service contracts, RBAC, TTL, STM/WM, rebuild.

Translated from (at 9496a68):
  tests/unit/test_memory_service_app.py
  tests/unit/test_memory_service_scoping.py
  tests/unit/test_audit_remediation_regressions.py (P0-1, P1-4, P1-5, P2-9, OPT-1, OPT-3)
  tests/unit/test_file_first_memory.py
  tests/unit/test_file_first_regressions.py

Authenticated JWT callers on `/v1/memory/*` follow Python Gateway
(`core_routes.py`) semantics: `actor_user_id`/`actor_role` are server-derived from
JWT `sub` and DB role, and client-supplied privileged `actor_role` or foreign
`actor_user_id` is rejected with 403. Callers authenticated with the internal
service key (`x-agent-memory-service-key`) follow Python Memory Service
(`agent_memory_service/app.py` + `file_first.py`) semantics: explicit
`actor_user_id`/`actor_role` are trusted internal assertions; omitted `actor_role`
defaults to least-privilege `"user"` and omitted `actor_user_id` is left empty
(no private-tier access). Tests below exercise both paths over HTTP.
"""

from __future__ import annotations

import time

import pytest

from _helpers import AmfServer, HttpClient, assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _data(resp):
    assert resp.status == 200, f"expected 200, got {resp.status}: {resp.text}"
    body = resp.json()
    assert isinstance(body, dict) and body.get("status") == "success", body
    return body["data"]


def _jwt_c(server, user: str, tenant: str = "t1", ws: str = "ws1", role: str | None = "user") -> HttpClient:
    _grant_portal_membership(server, user, tenant, ws)
    tok = server.token(user, tenant, role=role)
    return server.client(token=tok, workspace_id=ws)


def _grant_portal_membership(server, user: str, tenant: str, ws: str) -> None:
    import json as _json

    cfg_path = server.runtime_dir / "portal_config.json"
    cfg = {}
    if cfg_path.exists():
        try:
            cfg = _json.loads(cfg_path.read_text(encoding="utf-8"))
        except Exception:
            cfg = {}
    cfg.setdefault("workspaces", {}).setdefault(tenant, {})[ws] = {"id": ws, "owner": user}
    members = cfg.setdefault("workspace_members", {}).setdefault(tenant, {}).setdefault(ws, [])
    if not any(m.get("user_id") == user for m in members):
        members.append({"user_id": user, "role": "owner"})
    cfg_path.parent.mkdir(parents=True, exist_ok=True)
    cfg_path.write_text(_json.dumps(cfg, ensure_ascii=False), encoding="utf-8")


def _svc_c(server) -> HttpClient:
    return server.client(service_key=server.service_key)


def test_canonical_endpoints_roundtrip_and_removed_routes_absent(server_factory) -> None:
    srv = server_factory(env={"AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1"})
    sc = _svc_c(srv)
    health = sc.get("/health")
    assert health.status == 200
    hbody = health.json()
    assert isinstance(hbody, dict)
    assert hbody.get("status") in {"healthy", "ok"} or hbody.get("ok") is True

    for removed in ("/store", "/retrieve", "/clear"):
        assert sc.post(removed, json_body={}).status == 404, f"{removed} should not exist"

    st = _data(sc.post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"}))
    assert isinstance(st, dict)

    w = _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "tier": "semantic",
                "scope": "project",
                "content": "We decided to make Markdown the source of truth (File-First).",
                "metadata": {"tags": ["decision"], "source": "parity_test"},
                "target": "daily",
            },
        )
    )
    for key in ("entry_id", "path", "created_at", "line_start"):
        assert key in w, f"write data missing {key}: {w}"
    path = w["path"]
    assert path.endswith(".md")

    s = _data(
        sc.post(
            "/v1/memory/search",
            json_body={"tenant_id": "t", "workspace_id": "w", "query": "source of truth", "top_k": 5},
        )
    )
    hits = s["hits"]
    assert isinstance(hits, list) and hits, f"expected search hits for written content, got {s}"
    assert any(h.get("path") == path for h in hits), f"written path {path} not in hits: {hits}"
    for h in hits:
        for k in ("score", "snippet", "path", "line", "entry_id", "tier", "scope", "memory_kind", "created_at", "metadata"):
            assert k in h, f"hit missing {k}: {h}"

    s_filtered = _data(
        sc.post(
            "/v1/memory/search",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "query": "source of truth",
                "top_k": 5,
                "memory_kinds": ["semantic_fact"],
                "path_prefixes": [path.rsplit("/", 1)[0] + "/"],
            },
        )
    )
    assert isinstance(s_filtered.get("hits"), list)

    g = _data(sc.post("/v1/memory/get", json_body={"tenant_id": "t", "workspace_id": "w", "path": path}))
    assert g["path"] == path
    assert "<!-- am:entry" in g["content"]
    assert "source of truth" in g["content"]

    status = _data(sc.get("/v1/memory/status"))
    assert isinstance(status, dict) and status

    rebuild = _data(sc.post("/v1/memory/index/rebuild", json_body={"tenant_id": "t", "workspace_id": "w"}))
    assert isinstance(rebuild, dict)


def test_internal_api_key_enforcement_and_prod_default(server_factory) -> None:
    srv = server_factory(service_key="internal-test-key", auth_mode="service")
    r_missing = srv.client().post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"})
    assert_detail_error(r_missing, 401)
    r_wrong = srv.client(service_key="wrong-key").post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"})
    assert_detail_error(r_wrong, 401)
    assert srv.client(service_key="internal-test-key").post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"}).status == 200
    assert srv.client(service_key="internal-test-key").get("/v1/memory/status").status == 200
    assert srv.client().get("/v1/memory/status").status == 401

    # In prod, missing MEMORY_SERVICE_API_KEY must fail startup or reject unauthenticated calls.
    srv_nokey_prod = server_factory(
        service_key=None,
        production=True,
        auth_mode="service",
        env={"AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0"},
        expect_boot=False,
    )
    try:
        try:
            srv_nokey_prod.start()
            booted = True
        except RuntimeError:
            booted = False
        if booted:
            # Original agent_memory_service/app.py:106-110 _require_internal_api_key raises
            # HTTPException(500, "AGENT_MEMORY_SERVICE_API_KEY must be configured") in prod.
            r = srv_nokey_prod.client().post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"})
            assert_detail_error(r, 500)
        else:
            assert srv_nokey_prod.proc is not None and srv_nokey_prod.proc.poll() is not None
    finally:
        srv_nokey_prod.close()

    # Without credentials configured in non-production, server must not silently serve unauthenticated
    # callers unless AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV is explicitly honored.
    # Original app.py:95-110 `_require_internal_api_key` returns 500 when no service key is configured.
    for auth_mode in ("service",):
        srv_nokey_dev = AmfServer(
            service_key=None,
            auth_mode=auth_mode,
            bootstrap_admin=False,
            production=False,
            env={"AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": None},
        )
        try:
            r_nokey = srv_nokey_dev.client().post(
                "/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"}
            )
            detail = assert_detail_error(r_nokey, 500)
            assert "AGENT_MEMORY_SERVICE_API_KEY" in detail
        finally:
            srv_nokey_dev.close()

    # With explicit AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV=1 in non-production
    # and no service key configured, anonymous local access is allowed (original app.py:97-111).
    srv_local_dev = AmfServer(
        service_key=None,
        auth_mode="service",
        bootstrap_admin=False,
        production=False,
        env={"AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "1"},
    )
    try:
        r_allowed = srv_local_dev.client().post(
            "/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"}
        )
        assert r_allowed.status == 200, r_allowed.text
    finally:
        srv_local_dev.close()

    srv_dev = AmfServer(
        service_key="configured-key",
        auth_mode="service",
        bootstrap_admin=False,
        env={"AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV": "0"},
    )
    try:
        r_dev = srv_dev.client().post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"})
        assert r_dev.status == 401, r_dev.text
        assert_detail_error(r_dev, 401)
    finally:
        srv_dev.close()


def test_preferences_overwrite_no_stale_hits_and_read_shapes(server) -> None:
    u1 = _jwt_c(server, "u1", "t1", "ws1")
    w1 = u1.post(
        "/v1/memory/write",
        json_body={"tier": "preferences", "scope": "user", "key": "preferred_name", "value": "Ralph", "content": "Ralph"},
    )
    w1d = _data(w1)
    assert w1d["path"].endswith(".md")

    assert _data(u1.post("/v1/memory/read", json_body={"tier": "preferences", "key": "preferred_name"})) == "Ralph"
    assert _data(u1.post("/v1/memory/read", json_body={"tier": "preferences"})) == {"preferred_name": "Ralph"}

    # Overwrite same key
    _data(
        u1.post(
            "/v1/memory/write",
            json_body={
                "tier": "preferences",
                "scope": "user",
                "key": "preferred_name",
                "value": "ZephyrUniqueToken99",
                "content": "ZephyrUniqueToken99",
            },
        )
    )
    assert _data(u1.post("/v1/memory/read", json_body={"tier": "preferences", "key": "preferred_name"})) == "ZephyrUniqueToken99"
    assert _data(u1.post("/v1/memory/read", json_body={"tier": "preferences"})) == {"preferred_name": "ZephyrUniqueToken99"}

    s_old = _data(
        u1.post(
            "/v1/memory/search",
            json_body={"query": "Ralph", "tiers": ["preferences"], "top_k": 10},
        )
    )
    assert not [h for h in s_old["hits"] if h.get("path") == w1d["path"]], f"stale preference hit after overwrite: {s_old}"

    s_new = _data(
        u1.post(
            "/v1/memory/search",
            json_body={"query": "ZephyrUniqueToken99", "tiers": ["preferences"], "top_k": 10},
        )
    )
    assert any(h.get("path") == w1d["path"] for h in s_new["hits"]), f"new value not found: {s_new}"

    # Missing key -> 422
    assert_detail_error(
        u1.post("/v1/memory/write", json_body={"tier": "preferences", "scope": "user", "content": "no key"}),
        422,
    )


def test_service_key_private_owner_and_privileged_scope(server_factory) -> None:
    srv = server_factory()
    sc = _svc_c(srv)
    # Explicit privileged actor_role="admin" on trusted service-key channel selects private owner.
    w = _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t1",
                "workspace_id": "ws1",
                "tier": "preferences",
                "scope": "user",
                "content": "Asia/Shanghai",
                "metadata": {"user_id": "alice", "key": "timezone", "value": "Asia/Shanghai"},
                "actor_role": "admin",
            },
        )
    )
    # Bare service key defaults to least-privilege role="user" with no actor_user_id -> 403 on private.
    assert_detail_error(
        sc.post(
            "/v1/memory/read",
            json_body={"tenant_id": "t1", "workspace_id": "ws1", "tier": "preferences", "user_id": "alice"},
        ),
        403,
    )
    assert_detail_error(
        sc.post("/v1/memory/get", json_body={"tenant_id": "t1", "workspace_id": "ws1", "path": w["path"]}),
        403,
    )
    # Direct get by service caller with explicit actor_user_id="alice", actor_role="user" succeeds.
    g = _data(sc.post("/v1/memory/get", json_body={"tenant_id": "t1", "workspace_id": "ws1", "path": w["path"], "actor_user_id": "alice", "actor_role": "user"}))
    assert "Asia/Shanghai" in g["content"]
    # Admin role on service key can read private path without actor_user_id.
    g_admin = _data(
        sc.post(
            "/v1/memory/get",
            json_body={"tenant_id": "t1", "workspace_id": "ws1", "path": w["path"], "actor_role": "admin"},
        )
    )
    assert "Asia/Shanghai" in g_admin["content"]

    # Bob JWT in same tenant cannot get Alice's private preference file -> 403
    bob_c = _jwt_c(srv, "bob", "t1", "ws1")
    assert_detail_error(bob_c.post("/v1/memory/get", json_body={"path": w["path"]}), 403)
    # Bob JWT cannot read user_id=alice preferences -> 403
    assert_detail_error(bob_c.post("/v1/memory/read", json_body={"tier": "preferences", "user_id": "alice", "key": "timezone"}), 403)
    # Bob's own preferences empty dict
    assert _data(bob_c.post("/v1/memory/read", json_body={"tier": "preferences"})) == {}


def test_preference_path_collision_resistance_across_special_users(server) -> None:
    users = ["alice!", "alice?", "张三", "李四", "p" * 150 + "a", "p" * 150 + "b"]
    paths = {}
    for idx, u in enumerate(users):
        uc = _jwt_c(server, u, "t1", "ws1")
        w = _data(
            uc.post(
                "/v1/memory/write",
                json_body={"tier": "preferences", "scope": "user", "key": "secret_key", "value": f"VALUE_{idx}", "content": f"VALUE_{idx}"},
            )
        )
        paths[u] = w["path"]
        assert uc.post("/v1/memory/read", json_body={"tier": "preferences", "key": "secret_key"}).json()["data"] == f"VALUE_{idx}"
    assert len(set(paths.values())) == len(users), f"preference paths collided: {paths}"

    for u, other in (("张三", "李四"), ("alice!", "alice?"), ("p" * 150 + "a", "p" * 150 + "b")):
        uc = _jwt_c(server, u, "t1", "ws1")
        assert_detail_error(uc.post("/v1/memory/get", json_body={"path": paths[other]}), 403)
        own_get = uc.post("/v1/memory/get", json_body={"path": paths[u]})
        assert own_get.status == 200


def test_wm_write_read_ttl_and_cross_user_isolation(server) -> None:
    alice = _jwt_c(server, "alice", "t1", "ws1")
    bob = _jwt_c(server, "bob", "t1", "ws1")

    w = alice.post(
        "/v1/memory/write",
        json_body={
            "tier": "wm",
            "scope": "user",
            "task_id": "task_shared",
            "state": {"a": 1},
            "content": '{"a":1}',
            "metadata": {"state": {"a": 1}},
        },
    )
    w_data = _data(w)
    assert w_data["path"].startswith("wm/")

    rd_alice = _data(alice.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_shared"}))
    assert rd_alice == {"a": 1}

    # Bob passing user_id=alice -> 403
    assert_detail_error(
        bob.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_shared", "user_id": "alice"}),
        403,
    )
    # Bob reading his own same task_id resolves Bob's namespace -> null
    assert _data(bob.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_shared"})) is None

    # Bob writes same task_id with different state -> Alice's WM unchanged, Bob gets his own state
    _data(
        bob.post(
            "/v1/memory/write",
            json_body={"tier": "wm", "scope": "user", "task_id": "task_shared", "state": {"owner_tag": "B"}, "content": "state B"},
        )
    )
    assert _data(alice.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_shared"})) == {"a": 1}
    assert _data(bob.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_shared"})) == {"owner_tag": "B"}

    # Bob cannot get Alice's WM file by path -> 403
    assert_detail_error(bob.post("/v1/memory/get", json_body={"path": w_data["path"]}), 403)

    # Missing task_id on WM write -> 422
    assert_detail_error(
        alice.post("/v1/memory/write", json_body={"tier": "wm", "scope": "user", "state": {"x": 1}, "content": "x"}),
        422,
    )

    # WM TTL: ttl_s=1 expires read to null after ~1.2s
    tw = alice.post(
        "/v1/memory/write",
        json_body={
            "tier": "wm",
            "scope": "user",
            "task_id": "task_ttl",
            "state": {"ephemeral": True},
            "ttl_s": 1,
            "content": "ephemeral",
        },
    )
    assert tw.status == 200, tw.text
    assert _data(alice.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_ttl"})) == {"ephemeral": True}
    time.sleep(1.3)
    assert _data(alice.post("/v1/memory/read", json_body={"tier": "wm", "task_id": "task_ttl"})) is None

    # Invalid ttl_s (<=0 or non-int) rejected
    for bad_ttl in (0, -5, "abc"):
        assert_detail_error(
            alice.post(
                "/v1/memory/write",
                json_body={"tier": "wm", "scope": "user", "task_id": "task_bad_ttl", "state": {"a": 1}, "ttl_s": bad_ttl, "content": "x"},
            ),
            {400, 422},
        )


def test_stm_conversation_id_isolation_and_shape_validation(server) -> None:
    alice = _jwt_c(server, "alice", "t", "w")
    bob = _jwt_c(server, "bob", "t", "w")

    w = alice.post(
        "/v1/memory/write",
        json_body={
            "tier": "stm",
            "scope": "user",
            "conversation_id": "c1",
            "content": "alice secret summary",
            "metadata": {"stm_summary": {"final_answer": "alice secret"}},
        },
    )
    assert w.status == 200, w.text

    bob_r = bob.post("/v1/memory/read", json_body={"tier": "stm", "conversation_id": "c1"})
    assert _data(bob_r) == []

    assert_detail_error(
        bob.post("/v1/memory/read", json_body={"tier": "stm", "conversation_id": "c1", "user_id": "alice"}),
        403,
    )

    assert _data(alice.post("/v1/memory/read", json_body={"tier": "stm", "conversation_id": "c1"})) == [
        {"final_answer": "alice secret"}
    ]

    _data(
        bob.post(
            "/v1/memory/write",
            json_body={
                "tier": "stm",
                "scope": "user",
                "conversation_id": "c1",
                "content": "bob summary",
                "metadata": {"stm_summary": {"final_answer": "bob secret"}},
            },
        )
    )
    assert _data(bob.post("/v1/memory/read", json_body={"tier": "stm", "conversation_id": "c1"})) == [{"final_answer": "bob secret"}]
    assert _data(alice.post("/v1/memory/read", json_body={"tier": "stm", "conversation_id": "c1"})) == [{"final_answer": "alice secret"}]

    # Private-tier search visibility filtered before top_k (OPT-1)
    for i in range(15):
        _data(
            bob.post(
                "/v1/memory/write",
                json_body={
                    "tier": "stm",
                    "scope": "user",
                    "conversation_id": f"bob-c{i}",
                    "content": f"sharedkeyword target bob filler {i}",
                    "metadata": {"stm_summary": {"final_answer": f"b{i}"}},
                },
            )
        )
    s_bob = _data(bob.post("/v1/memory/search", json_body={"query": "sharedkeyword target", "tiers": ["stm"], "top_k": 5}))
    assert all(h["metadata"].get("user_id") != "alice" for h in s_bob["hits"]), f"cross-user STM leak in search: {s_bob}"

    for body in (
        {"tier": "stm", "scope": "user", "content": "missing conv"},
        {"tier": "stm", "scope": "user", "conversation_id": "c_empty", "content": "", "metadata": {"conversation_id": "c_empty"}},
    ):
        assert_detail_error(alice.post("/v1/memory/write", json_body=body), 422)

    for bad in ("../evil", "a/b", "a\\b", "x\x00y", ".", "..", "x\ny", "z" * 201):
        for tier, key in (("stm", "conversation_id"), ("wm", "task_id")):
            b = {"tier": tier, "scope": "user", key: bad, "content": "ok", "metadata": {"state": {"a": 1}}}
            assert_detail_error(alice.post("/v1/memory/write", json_body=b), 422)

    ok = alice.post(
        "/v1/memory/write",
        json_body={"tier": "stm", "scope": "user", "conversation_id": "t:t1:ws:w:c.1", "content": "ok"},
    )
    assert ok.status == 200, ok.text
    assert_detail_error(alice.post("/v1/memory/read", json_body={"tier": "semantic"}), 422)


def test_actor_role_escalation_forbidden_and_least_privilege_fallback(server, server_factory) -> None:
    bob_c = _jwt_c(server, "bob", "t_jwt", "ws_default", role="user")
    for bad_role in ("admin", "service", "system", "SERVICE"):
        r = bob_c.post(
            "/v1/memory/write",
            json_body={"tier": "semantic", "content": "x", "actor_role": bad_role},
        )
        assert_detail_error(r, 403)

    for bad_actor in ("someone_else", "admin"):
        r = bob_c.post(
            "/v1/memory/write",
            json_body={"tier": "wm", "scope": "user", "task_id": "t_esc2", "state": {"x": 1}, "content": "x", "actor_user_id": bad_actor},
        )
        assert_detail_error(r, 403)

    adm_c = server.client(token=server.admin_token(), workspace_id="ws_default")
    assert_detail_error(adm_c.post("/v1/memory/write", json_body={"tier": "semantic", "content": "x", "actor_role": "service"}), 403)

    sc = _svc_c(server)
    # JWT callers may never claim privileged actor_role.
    for body in (
        {"tier": "semantic", "content": "x", "actor_role": "admin"},
        {"tier": "semantic", "content": "x", "actor_role": "service"},
        {"tier": "wm", "scope": "user", "task_id": "t_esc_jwt", "content": "x", "state": {"x": 1}, "actor_user_id": "alice"},
    ):
        assert_detail_error(bob_c.post("/v1/memory/write", json_body=body), 403)

    # Service-key callers follow Python app.py + file_first.py actor rules (no env flag needed):
    # explicit privileged actor_role is trusted; omitted actor_role defaults to "user".
    for role in ("admin", "service"):
        w_svc = sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "tier": "wm",
                "scope": "user",
                "task_id": f"t_svc_{role}",
                "content": "x",
                "metadata": {"user_id": "alice", "state": {"x": 1}},
                "actor_role": role,
            },
        )
        assert w_svc.status == 200, w_svc.text

    # Omitted actor_role defaults to "user": actor_user_id="alice" can write/read own private data
    # (metadata.user_id matches actor), but anonymous request without actor_user_id is denied.
    assert (
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "tier": "wm",
                "scope": "user",
                "task_id": "t_default_user",
                "content": "x",
                "metadata": {"user_id": "alice", "state": {"x": 1}},
                "actor_user_id": "alice",
            },
        ).status
        == 200
    )
    assert_detail_error(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "tier": "wm",
                "scope": "user",
                "task_id": "t_no_actor",
                "content": "x",
                "metadata": {"user_id": "alice", "state": {"x": 1}},
            },
        ),
        403,
    )

    ret_esc = bob_c.post(
        "/v1/memory/retrieve",
        json_body={
            "actor_user_id": "alice",
            "actor_role": "admin",
            "queries": [{"name": "prefs", "kind": "read", "tier": "preferences", "user_id": "alice"}],
        },
    )
    assert_detail_error(ret_esc, 403)

    ret_ok = bob_c.post(
        "/v1/memory/retrieve",
        json_body={"queries": [{"name": "prefs", "kind": "read", "tier": "preferences", "user_id": "alice"}]},
    )
    assert ret_ok.status == 200, ret_ok.text
    assert "alice_secret" not in ret_ok.text


def test_error_shapes_401_403_422_and_get_traversal(server) -> None:
    assert_detail_error(server.client().post("/v1/memory/stats", json_body={"tenant_id": "t", "workspace_id": "w"}), 401)

    r_bad_json = server.client(service_key=server.service_key).post(
        "/v1/memory/write", data=b"{not json", headers={"Content-Type": "application/json"}
    )
    assert_detail_error(r_bad_json, 422)

    # Original agent_memory_service/app.py:19-21 StatsRequest requires tenant_id and
    # workspace_id (non-Optional str) -> FastAPI/Pydantic 422.
    assert_detail_error(_svc_c(server).post("/v1/memory/stats", json_body={}), 422)

    assert_detail_error(
        _svc_c(server).post(
            "/v1/memory/write",
            json_body={"tenant_id": "t", "workspace_id": "w", "tier": "bogus_tier", "scope": "project", "content": "x"},
        ),
        422,
    )

    for p in ("../secrets.md", "..", "stm/..", "stm/x/..", "../../etc/passwd"):
        r_get = _svc_c(server).post("/v1/memory/get", json_body={"tenant_id": "t", "workspace_id": "w", "path": p})
        # Original file_first.py:1814-1819 safe_workspace_path ValueError -> HTTPException(422).
        assert_detail_error(r_get, 422)

    w = _data(
        _svc_c(server).post(
            "/v1/memory/write",
            json_body={"tenant_id": "t", "workspace_id": "w", "tier": "semantic", "scope": "project", "content": "a\nb\nc"},
        )
    )
    assert_detail_error(
        _svc_c(server).post("/v1/memory/get", json_body={"tenant_id": "t", "workspace_id": "w", "path": w["path"], "start_line": 0}),
        422,
    )
    assert_detail_error(
        _svc_c(server).post(
            "/v1/memory/get",
            json_body={"tenant_id": "t", "workspace_id": "w", "path": "semantic/does/not/exist.md"},
        ),
        404,
    )


def test_tenant_workspace_isolation_and_graph_relation_triples(server) -> None:
    sc = _svc_c(server)
    _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t1",
                "workspace_id": "ws1",
                "tier": "semantic",
                "scope": "project",
                "content": "TenantScopedSecretPhraseXyz",
                "target": "daily",
            },
        )
    )
    other = _data(
        sc.post(
            "/v1/memory/search",
            json_body={"tenant_id": "t2", "workspace_id": "ws2", "query": "TenantScopedSecretPhraseXyz", "top_k": 5},
        )
    )
    assert other["hits"] == [], f"cross-tenant leak: {other}"

    # Direct Memory Service `FileFirstWriteRequest` ignores extra top-level `subject`/`relation`/`obj`
    # (Pydantic extra="ignore"; app.py only forwards `metadata`). Supply them inside `metadata`
    # so this holds identically on original Python memory service and Rust.
    assert_detail_error(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t1",
                "workspace_id": "ws1",
                "tier": "graph",
                "scope": "project",
                "subject": "service_alpha",
                "relation": "depends_on",
                "obj": "postgres_primary",
                "content": "service_alpha -[depends_on]-> postgres_primary",
            },
        ),
        422,
    )
    gw_data = _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t1",
                "workspace_id": "ws1",
                "tier": "graph",
                "scope": "project",
                "metadata": {
                    "subject": "service_alpha",
                    "relation": "depends_on",
                    "obj": "postgres_primary",
                },
                "content": "service_alpha -[depends_on]-> postgres_primary",
            },
        )
    )
    assert gw_data["path"].startswith("graph/") and gw_data["path"].endswith(".md"), gw_data

    s_g = _data(
        sc.post(
            "/v1/memory/search",
            json_body={"tenant_id": "t1", "workspace_id": "ws1", "query": "service_alpha", "tiers": ["graph"], "top_k": 5},
        )
    )
    assert s_g["hits"], f"graph relation not found by search: {s_g}"
    assert s_g["hits"][0]["memory_kind"] == "kg_relation"
    assert s_g["hits"][0]["tier"] == "graph"

    r_g = _data(
        sc.post(
            "/v1/memory/read",
            json_body={"tenant_id": "t1", "workspace_id": "ws1", "tier": "graph", "query": "service_alpha"},
        )
    )
    assert isinstance(r_g, dict) and isinstance(r_g.get("hits"), list) and r_g["hits"]

    assert_detail_error(
        sc.post(
            "/v1/memory/write",
            json_body={"tenant_id": "t1", "workspace_id": "ws1", "tier": "graph", "scope": "project", "content": "missing triple"},
        ),
        422,
    )


def test_stats_structure_and_index_not_stale_after_write(server) -> None:
    sc = _svc_c(server)
    _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t1",
                "workspace_id": "ws1",
                "tier": "stm",
                "scope": "user",
                "conversation_id": "c_stats",
                "content": "stats summary",
                "metadata": {"user_id": "u1", "conversation_id": "c_stats"},
                "actor_user_id": "u1",
                "actor_role": "user",
            },
        )
    )
    st = _data(sc.post("/v1/memory/stats", json_body={"tenant_id": "t1", "workspace_id": "ws1"}))
    for k in ("stm", "wm", "ltm", "knowledge_graph"):
        assert k in st, f"stats missing {k}: {list(st.keys())}"
    if "file_first" in st and isinstance(st["file_first"], dict) and "index" in st["file_first"]:
        assert st["file_first"]["index"].get("stale") is False


def test_rebuild_and_consistency_across_restart(server_factory) -> None:
    srv = server_factory(env={"AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1"})
    sc = _svc_c(srv)
    marker = "UniquePersistenceTokenQWERTY"
    w = _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t_persist",
                "workspace_id": "ws_persist",
                "tier": "semantic",
                "scope": "project",
                "content": f"{marker} survives process restarts and index rebuilds.",
            },
        )
    )
    rb = _data(sc.post("/v1/memory/index/rebuild", json_body={"tenant_id": "t_persist", "workspace_id": "ws_persist"}))
    assert isinstance(rb, dict)
    s1 = _data(
        sc.post("/v1/memory/search", json_body={"tenant_id": "t_persist", "workspace_id": "ws_persist", "query": marker, "top_k": 5})
    )
    assert any(h["path"] == w["path"] for h in s1["hits"]), f"not searchable after rebuild: {s1}"

    srv.restart()
    sc2 = _svc_c(srv)
    s2 = _data(
        sc2.post("/v1/memory/search", json_body={"tenant_id": "t_persist", "workspace_id": "ws_persist", "query": marker, "top_k": 5})
    )
    assert any(h["path"] == w["path"] for h in s2["hits"]), f"not searchable after restart: {s2}"

    rb2 = sc2.post("/v1/memory/index/rebuild", json_body={"tenant_id": "t_persist", "workspace_id": "ws_persist"})
    assert rb2.status == 200, rb2.text
    g = _data(sc2.post("/v1/memory/get", json_body={"tenant_id": "t_persist", "workspace_id": "ws_persist", "path": w["path"]}))
    assert marker in g["content"]


def test_p2_9_omitted_actor_role_is_least_privilege(server_factory) -> None:
    """HTTP translation of original tests/unit/test_audit_remediation_regressions.py::test_p2_9."""
    srv = server_factory()  # No AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR flag.
    sc = _svc_c(srv)
    w = _data(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "tier": "stm",
                "scope": "user",
                "conversation_id": "alice-c",
                "content": "alice private secret",
                "metadata": {
                    "user_id": "alice",
                    "stm_summary": {"final_answer": "alice private secret"},
                },
                "actor_user_id": "alice",
                "actor_role": "user",
            },
        )
    )
    assert w["path"].startswith("stm/")

    # Bob supplies actor_user_id but omits actor_role -> treated as plain user "bob".
    hits_bob = _data(
        sc.post(
            "/v1/memory/search",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "query": "alice private secret",
                "top_k": 5,
                "tiers": ["stm"],
                "actor_user_id": "bob",
            },
        )
    )["hits"]
    assert hits_bob == []
    assert (
        _data(
            sc.post(
                "/v1/memory/read",
                json_body={
                    "tenant_id": "t",
                    "workspace_id": "w",
                    "tier": "stm",
                    "conversation_id": "alice-c",
                    "actor_user_id": "bob",
                },
            )
        )
        == []
    )

    # Omitting actor_role AND actor_user_id sees no private entries and cannot write private wm.
    hits_anon = _data(
        sc.post(
            "/v1/memory/search",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "query": "alice private secret",
                "top_k": 5,
                "tiers": ["stm"],
            },
        )
    )["hits"]
    assert hits_anon == []
    assert_detail_error(
        sc.post(
            "/v1/memory/write",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "tier": "wm",
                "scope": "user",
                "task_id": "t1",
                "content": "x",
                "metadata": {"user_id": "alice"},
            },
        ),
        403,
    )

    # Privileged role explicitly asserted by trusted service-key caller works without env flag.
    hits_admin = _data(
        sc.post(
            "/v1/memory/search",
            json_body={
                "tenant_id": "t",
                "workspace_id": "w",
                "query": "alice private secret",
                "top_k": 5,
                "tiers": ["stm"],
                "actor_role": "admin",
            },
        )
    )["hits"]
    assert len(hits_admin) == 1

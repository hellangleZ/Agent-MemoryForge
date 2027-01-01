"""Black-box HTTP parity: monitoring metrics/audit, CSV exports, quotas and usage.

Translated from (at 9496a68):
  tests/unit/test_portal_usage_quota.py
  tests/unit/test_monitoring_endpoints.py
  tests/unit/test_observability.py
  tests/unit/test_portal_routes_extra.py (monitoring access / admin quota tenant scope)
"""

from __future__ import annotations

import csv
import io
import json
import time

import pytest

from _helpers import assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]


def _parse_csv(text: str):
    return list(csv.reader(io.StringIO(text)))


def test_monitoring_metrics_and_audit_shape_and_scope(server, fake_redis) -> None:
    tok_admin = server.admin_token()
    ac = server.client(token=tok_admin, workspace_id="ws_default")

    q = ac.post(
        "/portal/v1/admin/quotas",
        json_body={
            "workspace_id": "ws_default",
            "user_id": "u_obs",
            "monthly_token_quota": 5000,
            "enabled": True,
        },
    )
    assert q.status == 200, q.text

    ac.post(
        "/portal/v1/admin/users",
        json_body={"username": "u_obs", "password": "password123", "role": "user"},
    )

    metrics = ac.get("/portal/v1/monitoring/metrics")
    assert metrics.status == 200, metrics.text
    mb = metrics.json()
    assert isinstance(mb.get("metrics"), list)
    assert isinstance(mb.get("total"), int)
    assert mb["total"] == len(mb["metrics"])
    for m in mb["metrics"]:
        assert {"timestamp", "value", "unit"} <= set(m.keys())
        assert isinstance(m["value"], (int, float))

    audit = ac.get("/portal/v1/monitoring/audit")
    assert audit.status == 200, audit.text
    ab = audit.json()
    assert isinstance(ab.get("audits"), list)
    assert isinstance(ab.get("total"), int)
    assert ab["total"] >= 1, "admin actions must produce audit entries"
    for entry in ab["audits"]:
        assert {"id", "user_id", "action", "resource", "timestamp"} <= set(entry.keys())

    filtered = ac.get("/portal/v1/monitoring/audit?action=quota.set").json()
    assert all(e["action"] == "quota.set" for e in filtered["audits"])
    page2 = ac.get("/portal/v1/monitoring/audit?page=2&limit=1").json()
    assert len(page2["audits"]) <= 1

    assert_detail_error(
        server.client().get("/portal/v1/monitoring/metrics", headers={"x-workspace-id": "ws_default"}),
        401,
    )
    assert_detail_error(server.client(token=tok_admin).get("/portal/v1/monitoring/audit"), 400)


def test_monitoring_redaction_of_secrets_in_audit(server_factory, fake_redis) -> None:
    srv = server_factory(
        env={
            "AGENT_OBSERVABILITY_REDIS_ENABLED": "1",
            "AGENT_OBSERVABILITY_AUDIT_KEY": "agent_gateway:audit",
            "AGENT_OBSERVABILITY_METRIC_KEY": "agent_gateway:metrics",
        }
    )
    event = {
        "ts_s": time.time(),
        "tenant_id": "admin",
        "workspace_id": "ws_default",
        "actor": "u1",
        "action": "chat.request",
        "resource": "agent:code-assistant",
        "ok": True,
        "detail": {
            "authorization": "Bearer abc.def",
            "api_key": "sk-123",
            "password": "hunter2",
            "nested": {"token": "tok_456", "ok": True},
            "prompt": "key sk-abc1234567890 should be hidden and password=supersecret",
            "keep": "hello",
        },
    }
    metric = {
        "ts_s": time.time(),
        "tenant_id": "admin",
        "workspace_id": "ws_default",
        "name": "chat.requests",
        "value": 1.0,
        "tags": {"agent": "code-assistant"},
    }
    fake_redis.resp_command("RPUSH", "agent_gateway:audit", json.dumps(event))
    fake_redis.resp_command("RPUSH", "agent_gateway:metrics", json.dumps(metric))

    tok = srv.admin_token()
    c = srv.client(token=tok, workspace_id="ws_default")
    c.post(
        "/portal/v1/admin/quotas",
        json_body={"workspace_id": "ws_default", "user_id": "u_redact", "monthly_token_quota": 10, "enabled": True},
    )

    audit = c.get("/portal/v1/monitoring/audit").json()
    raw_text = json.dumps(audit, ensure_ascii=False)
    assert "sk-abc1234567890" not in raw_text
    assert "supersecret" not in raw_text
    assert "hunter2" not in raw_text
    assert "tok_456" not in raw_text
    assert "abc.def" not in raw_text

    matched = [
        e
        for e in audit.get("audits", [])
        if isinstance(e.get("metadata"), dict) and e["metadata"].get("keep") == "hello"
    ]
    if matched:
        md = matched[0]["metadata"]
        assert md["authorization"] == "Bearer [REDACTED]"
        assert md["api_key"] == "[REDACTED]"
        assert md["password"] == "[REDACTED]"
        assert md["nested"]["token"] == "[REDACTED]"
        assert md["nested"]["ok"] is True
        assert "[REDACTED]" in md["prompt"]
        assert md["keep"] == "hello"

    metrics = c.get("/portal/v1/monitoring/metrics").json()
    assert isinstance(metrics.get("metrics"), list)


def test_monitoring_csv_exports_and_workspace_rbac(server) -> None:
    tok_admin = server.admin_token()
    ac = server.client(token=tok_admin, workspace_id="ws_default")

    ac.post(
        "/portal/v1/admin/quotas",
        json_body={"workspace_id": "ws_default", "user_id": "csv_u", "monthly_token_quota": 100, "enabled": True},
    )

    m_exp = ac.get("/portal/v1/monitoring/metrics/export")
    assert m_exp.status == 200, m_exp.text
    assert "text/csv" in m_exp.headers.get("content-type", "")
    assert "attachment" in m_exp.headers.get("content-disposition", "")
    m_rows = _parse_csv(m_exp.text)
    assert m_rows[0] == ["timestamp", "value", "unit"]

    a_exp = ac.get("/portal/v1/monitoring/audit/export")
    assert a_exp.status == 200, a_exp.text
    assert "text/csv" in a_exp.headers.get("content-type", "")
    assert "attachment" in a_exp.headers.get("content-disposition", "")
    a_rows = _parse_csv(a_exp.text)
    assert a_rows[0] == ["timestamp", "user_id", "action", "resource"]
    assert len(a_rows) >= 2

    created_outsider = ac.post(
        "/portal/v1/admin/users",
        json_body={"username": "exp_outsider", "password": "password123", "role": "user"},
    )
    assert created_outsider.status == 200, created_outsider.text
    # Original portal_routes.py:1475 defaults omitted tenant_id to me.tenant_id ("admin"),
    # so exp_outsider is IN tenant "admin", not a cross-tenant outsider.
    assert created_outsider.json()["data"]["tenant_id"] == "admin"
    outsider_tok = server.login("exp_outsider", "password123")["access_token"]
    oc = server.client(token=outsider_tok, workspace_id="ws_private_export")
    # portal_helpers.py:445-459: non-member on a non-default workspace -> 403.
    assert_detail_error(oc.get("/portal/v1/monitoring/metrics/export"), 403)
    assert_detail_error(oc.get("/portal/v1/monitoring/audit/export"), 403)

    # Same-tenant user on ws_default (read allowed by portal_helpers.py:434-441):
    # querying its OWN tenant_id=admin returns 200 per portal_routes.py:1125/1159
    # (_assert_tenant_scope: tenant == me.tenant_id -> ok; portal_helpers.py:356-362).
    same_tenant_c = server.client(token=outsider_tok, workspace_id="ws_default")
    own_export = same_tenant_c.get("/portal/v1/monitoring/audit/export?tenant_id=admin")
    assert own_export.status == 200, own_export.text
    assert _parse_csv(own_export.text)[0] == ["timestamp", "user_id", "action", "resource"]

    # Cross-tenant scope denied: tenant != me.tenant_id for non-platform-admin -> 403
    # (portal_helpers.py:360-362). Also verify a genuine separate-tenant user.
    assert_detail_error(
        same_tenant_c.get("/portal/v1/monitoring/audit/export?tenant_id=other_tenant"),
        403,
    )
    assert_detail_error(
        same_tenant_c.get("/portal/v1/monitoring/metrics/export?tenant_id=other_tenant"),
        403,
    )
    foreign_signup = server.client().post(
        "/portal/v1/signup",
        json_body={"username": "exp_foreign_tenant", "password": "password123"},
    )
    assert foreign_signup.status == 200, foreign_signup.text
    foreign_tok = server.login("exp_foreign_tenant", "password123")["access_token"]
    fc = server.client(token=foreign_tok, workspace_id="ws_default")
    assert_detail_error(fc.get("/portal/v1/monitoring/audit/export?tenant_id=admin"), 403)
    assert_detail_error(fc.get("/portal/v1/monitoring/metrics/export?tenant_id=admin"), 403)


def test_admin_quotas_usage_and_chat_quota_blocking(server, mock_llm) -> None:
    tok_admin = server.admin_token()
    ac = server.client(token=tok_admin, workspace_id="ws_default")

    ac.post(
        "/portal/v1/admin/users",
        json_body={"username": "q_emp", "password": "password123", "role": "user"},
    )
    alice_tok = server.login("q_emp", "password123")["access_token"]
    user_c = server.client(token=alice_tok, workspace_id="ws_default")
    assert_detail_error(
        user_c.post(
            "/portal/v1/admin/quotas",
            json_body={"workspace_id": "ws_default", "user_id": "q_emp", "monthly_token_quota": 10, "enabled": True},
        ),
        403,
    )
    assert_detail_error(user_c.get("/portal/v1/admin/usage"), 403)

    assert_detail_error(
        ac.post(
            "/portal/v1/admin/quotas",
            json_body={"workspace_id": "ws_default", "user_id": "q_emp", "monthly_token_quota": 0, "enabled": True},
        ),
        400,
    )

    set_q = ac.post(
        "/portal/v1/admin/quotas",
        json_body={
            "workspace_id": "ws_default",
            "user_id": "q_emp",
            "monthly_token_quota": 100000,
            "enabled": True,
        },
    )
    assert set_q.status == 200, set_q.text
    qobj = set_q.json()["data"]["quota"]
    assert qobj["monthly_token_quota"] == 100000
    assert qobj["enabled"] is True

    listed_q = ac.get("/portal/v1/admin/quotas?workspace_id=ws_default&user_id=q_emp").json()
    assert listed_q["data"]["total"] == 1
    assert listed_q["data"]["items"][0]["monthly_token_quota"] == 100000

    mock_llm.clear()
    mock_llm.default_answer = "hello from agent"
    chat_r = user_c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "q_emp",
            "messages": [{"role": "user", "content": "hello world"}],
        },
    )
    assert chat_r.status == 200, chat_r.text
    assert chat_r.json()["status"] == "success", chat_r.text

    usage = ac.get("/portal/v1/admin/usage?workspace_id=ws_default&user_id=q_emp").json()
    assert usage["status"] == "success"
    udata = usage["data"]
    assert "items" in udata and "total" in udata
    if udata["total"] > 0:
        item = next((i for i in udata["items"] if i["user_id"] == "q_emp"), udata["items"][0])
        assert item.get("total_tokens", 0) > 0

    ac.post(
        "/portal/v1/admin/quotas",
        json_body={
            "workspace_id": "ws_default",
            "user_id": "q_emp",
            "monthly_token_quota": 1,
            "enabled": True,
        },
    )
    mock_llm.clear()
    chat_blocked = user_c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "spoof_other_user",
            "messages": [{"role": "user", "content": "hello world from over-quota user"}],
        },
    )
    detail = assert_detail_error(chat_blocked, 429)
    if isinstance(detail, dict):
        assert detail.get("error") == "quota_exceeded"
    assert len(mock_llm.chat_requests) == 0, "LLM must NOT be called when chat quota is exceeded"

    st_status, _, st_events, raw = user_c.stream_sse(
        "POST",
        "/v1/chat/stream",
        json_body={
            "agent": "pm-minimal",
            "user_id": "spoof_other_user",
            "messages": [{"role": "user", "content": "hello stream"}],
        },
        max_seconds=5.0,
    )
    if st_status != 429:
        assert st_status == 200
        ev_names = {e["event"] for e in st_events}
        assert "error" in ev_names or "done" in ev_names, (ev_names, raw[:400])
    assert len(mock_llm.chat_requests) == 0, "LLM must NOT be called for over-quota stream"

    disable_q = ac.post(
        "/portal/v1/admin/quotas",
        json_body={
            "workspace_id": "ws_default",
            "user_id": "q_emp",
            "monthly_token_quota": 0,
            "enabled": False,
        },
    )
    assert disable_q.status == 200, disable_q.text
    mock_llm.clear()
    unblocked = user_c.post(
        "/v1/chat",
        json_body={
            "agent": "pm-minimal",
            "user_id": "q_emp",
            "messages": [{"role": "user", "content": "unblocked now"}],
        },
    )
    assert unblocked.status == 200 and unblocked.json().get("status") == "success", unblocked.text


def test_quota_tenant_scope_for_tenant_admin(server) -> None:
    # Portal role is resolved from the AuthStore user record (Python _role_for_me), so
    # create a real admin user in tenant_acme via platform admin first.
    boot_admin = server.client(token=server.admin_token(), workspace_id="ws_default")
    create_r = boot_admin.post(
        "/portal/v1/admin/users",
        json_body={
            "username": "admin2",
            "password": "password123",
            "role": "admin",
            "tenant_id": "tenant_acme",
        },
    )
    assert create_r.status == 200, create_r.text
    admin2_tok = server.login("admin2", "password123")["access_token"]
    ac = server.client(token=admin2_tok, workspace_id="ws_default")
    ok = ac.post(
        "/portal/v1/admin/quotas",
        json_body={
            "workspace_id": "ws_default",
            "user_id": "employee1",
            "monthly_token_quota": 100,
            "enabled": True,
        },
    )
    assert ok.status == 200, ok.text
    assert ok.json()["data"]["quota"]["tenant_id"] == "tenant_acme"

    assert_detail_error(
        ac.post(
            "/portal/v1/admin/quotas",
            json_body={
                "tenant_id": "tenant_other",
                "workspace_id": "ws_default",
                "user_id": "employee1",
                "monthly_token_quota": 100,
                "enabled": True,
            },
        ),
        403,
    )

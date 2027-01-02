"""Black-box parity: 3-tier canonical JSON memory (preferences/semantic/stm) + bitemporal lifecycle.

Runs only against the compiled Rust `amf` binary (no Python differential): the removed
`wm`/`graph` memory tiers are asserted to be rejected with HTTP 422 and legacy on-disk
`wm/`/`graph/` markdown files must never surface through `/search`, `/read`, `/get` or `/stats`.
"""

from __future__ import annotations

import json
import re
import time
from pathlib import Path
from typing import Any, Dict, List

import pytest

from _helpers import assert_detail_error

pytestmark = [pytest.mark.parity, pytest.mark.hermetic]

ISO_Z_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$")

PREFERENCES_DATA_KEYS = {
    "key",
    "value",
    "type",
    "user_id",
    "valid_from",
    "valid_until",
    "recorded_at",
    "created_at",
    "updated_at",
    "expires_at",
    "entry_id",
}
SEMANTIC_DATA_KEYS = {
    "text",
    "category",
    "tags",
    "importance",
    "source",
    "user_id",
    "occurred_at",
    "valid_from",
    "valid_until",
    "recorded_at",
    "created_at",
    "expires_at",
    "supersedes",
    "relationship",
    "entry_id",
}
STM_DATA_KEYS = {
    "summary",
    "content",
    "covers_from_turn",
    "covers_to_turn",
    "round_id",
    "conversation_id",
    "key_points",
    "occurred_at",
    "occurred_from",
    "occurred_to",
    "recorded_at",
    "created_at",
    "expires_at",
    "relationship",
    "entry_id",
}


def _call(sc, path: str, body: Dict[str, Any], timeout: float = 30.0):
    """POST with a generous timeout: the first search/context after a write may build the
    per-workspace SQLite index (rebuild-once) which can take a few seconds."""
    return sc.post(path, json_body=body, timeout=timeout)


def _data(resp):
    assert resp.status == 200, f"expected 200, got {resp.status}: {resp.text[:800]}"
    body = resp.json()
    assert isinstance(body, dict) and body.get("status") == "success", body
    return body["data"]


def _svc(server):
    return server.client(service_key=server.service_key)


def _scope(tenant: str = "t_3t", ws: str = "ws_3t") -> Dict[str, str]:
    return {"tenant_id": tenant, "workspace_id": ws}


def _alice() -> Dict[str, str]:
    return {"actor_user_id": "alice", "actor_role": "user"}


def _bob() -> Dict[str, str]:
    return {"actor_user_id": "bob", "actor_role": "user"}


def _write(sc, tier: str, scope: str = "project", tenant: str = "t_3t", ws: str = "ws_3t", **fields: Any):
    body = {"tenant_id": tenant, "workspace_id": ws, "tier": tier, "scope": scope, **fields}
    return _call(sc, "/v1/memory/write", body)


def _search(sc, query: str, top_k: int = 10, tenant: str = "t_3t", ws: str = "ws_3t", **fields: Any):
    body = {"tenant_id": tenant, "workspace_id": ws, "query": query, "top_k": top_k, **fields}
    return _data(_call(sc, "/v1/memory/search", body))


def _read(sc, tier: str, tenant: str = "t_3t", ws: str = "ws_3t", **fields: Any):
    body = {"tenant_id": tenant, "workspace_id": ws, "tier": tier, **fields}
    return _call(sc, "/v1/memory/read", body)


def _context(sc, tenant: str = "t_3t", ws: str = "ws_3t", **fields: Any):
    body = {"tenant_id": tenant, "workspace_id": ws, **fields}
    return _call(sc, "/v1/memory/context", body, timeout=60.0)


def _hits_by_marker(hits: List[Dict[str, Any]], marker: str) -> List[Dict[str, Any]]:
    return [
        h
        for h in hits
        if marker in json.dumps(h, ensure_ascii=False)
    ]


def _assert_iso_or_null(value: Any, field: str) -> None:
    if value is None:
        return
    assert isinstance(value, str) and ISO_Z_RE.match(value), f"{field} not strict UTC ISO Z: {value!r}"


# ---------------------------------------------------------------------------
# 1. Removed wm/graph tiers
# ---------------------------------------------------------------------------


def test_wm_and_graph_tiers_rejected(server) -> None:
    sc = _svc(server)

    for tier in ("wm", "graph"):
        assert_detail_error(
            _write(sc, tier, content="legacy state", metadata={"user_id": "alice"}, **_alice()),
            422,
        )
        assert_detail_error(
            _read(sc, tier, user_id="alice", **_alice()),
            422,
        )
        assert_detail_error(
            _call(sc, "/v1/memory/search", {**_scope(), "query": "legacy", "tiers": [tier], "top_k": 5}),
            422,
        )
    # target: wm/graph on a canonical tier is rejected as well.
    for target in ("wm", "graph"):
        assert_detail_error(
            _write(sc, "semantic", content="bad target", target=target, **_alice()),
            422,
        )
        assert_detail_error(
            _write(sc, "stm", scope="user", conversation_id="conv_bad_t", content="bad target", target=target, **_alice()),
            422,
        )
    for tier, target in (("wm", "wm"), ("graph", "graph")):
        detail = assert_detail_error(
            _write(sc, tier, content="x", target=target, **_alice()),
            422,
        )
        assert "Unsupported tier" in json.dumps(detail), detail

    # `task_id` is still accepted on request bodies and never routes to wm.
    w = _data(
        _write(
            sc,
            "semantic",
            content="task_id accepted legacy field marker_tid_accept",
            task_id="task_legacy_1",
            **_alice(),
        )
    )
    assert w["path"].startswith("memory/"), w
    hits = _search(sc, "marker_tid_accept", tiers=["semantic"])["hits"]
    assert hits and all(h["tier"] == "semantic" for h in hits), hits
    assert not [h for h in hits if h["tier"] in ("wm", "graph")], hits

    # /read for the removed semantic-read 422 contract remains.
    assert_detail_error(_read(sc, "semantic", query="marker_tid_accept", **_alice()), 422)


# ---------------------------------------------------------------------------
# 2. Exact canonical key sets + native types
# ---------------------------------------------------------------------------


def test_canonical_data_exact_key_sets_and_native_types(server) -> None:
    sc = _svc(server)
    marker = "canon_keys_roundtrip"

    _data(
        _write(
            sc,
            "preferences",
            scope="user",
            key="max_tokens",
            value=15,
            content="max_tokens",
            **_alice(),
        )
    )
    _data(
        _write(
            sc,
            "preferences",
            scope="user",
            key="pin",
            value="123",
            content="pin",
            **_alice(),
        )
    )
    _data(
        _write(
            sc,
            "preferences",
            scope="user",
            key="dark_mode",
            value=True,
            content="dark_mode",
            **_alice(),
        )
    )
    _data(
        _write(
            sc,
            "preferences",
            scope="user",
            key="opts",
            value={"a": 1, "b": [True, "x"]},
            content="opts",
            **_alice(),
        )
    )

    # /read preferences with key -> native value types preserved (never string-parsed).
    assert _data(_read(sc, "preferences", key="max_tokens", user_id="alice", **_alice())) == 15
    pin_val = _data(_read(sc, "preferences", key="pin", user_id="alice", **_alice()))
    assert pin_val == "123" and isinstance(pin_val, str)
    assert _data(_read(sc, "preferences", key="dark_mode", user_id="alice", **_alice())) is True
    assert _data(_read(sc, "preferences", key="opts", user_id="alice", **_alice())) == {"a": 1, "b": [True, "x"]}

    # /read preferences without key -> map of native values.
    prefs_map = _data(_read(sc, "preferences", user_id="alice", **_alice()))
    assert prefs_map["max_tokens"] == 15 and isinstance(prefs_map["max_tokens"], int)
    assert prefs_map["pin"] == "123" and isinstance(prefs_map["pin"], str)
    assert prefs_map["dark_mode"] is True
    assert prefs_map["opts"] == {"a": 1, "b": [True, "x"]}

    p_hits = _search(sc, "max_tokens", tiers=["preferences"], **_alice())["hits"]
    assert p_hits, "preference search returned no hits"
    p_hit = next(h for h in p_hits if h["data"].get("key") == "max_tokens")
    assert set(p_hit["data"].keys()) == PREFERENCES_DATA_KEYS, p_hit["data"]
    assert p_hit["data"]["value"] == 15 and isinstance(p_hit["data"]["value"], int)
    assert p_hit["data"]["type"] == "number"
    assert p_hit["tier"] == "preferences"
    assert p_hit["snippet"] == "max_tokens: 15"
    assert isinstance(p_hit["snippet"], str) and not p_hit["snippet"].lstrip().startswith("{")
    for k in ("score", "snippet", "path", "line", "entry_id", "tier", "scope", "memory_kind", "created_at", "metadata", "data"):
        assert k in p_hit, f"outer hit missing {k}: {p_hit}"
    pin_hits = _search(sc, "pin", tiers=["preferences"], **_alice())["hits"]
    pin_hit = next(h for h in pin_hits if h["data"].get("key") == "pin")
    assert pin_hit["data"]["value"] == "123" and isinstance(pin_hit["data"]["value"], str)

    # Semantic: relationship default None + populated canonical round-trip.
    _data(_write(sc, "semantic", content=f"{marker} plain fact without relationship", **_alice()))
    _data(
        _write(
            sc,
            "semantic",
            content=f"{marker} billing depends on auth gateway",
            data={
                "text": f"{marker} billing depends on auth gateway",
                "relationship": {"subject": "billing-service", "relation": "Depends On", "obj": "auth-gateway"},
            },
            **_alice(),
        )
    )
    _data(
        _write(
            sc,
            "semantic",
            content=f"{marker} canonical relationship",
            data={
                "text": f"{marker} canonical relationship",
                "relationship": {"subject": "web", "relation": "uses", "object": "postgres"},
            },
            **_alice(),
        )
    )
    sem_hits = _search(sc, marker, tiers=["semantic"], top_k=20)["hits"]
    plain = next(h for h in sem_hits if "plain fact without relationship" in h["data"]["text"])
    assert set(plain["data"].keys()) == SEMANTIC_DATA_KEYS, plain["data"]
    assert plain["data"]["relationship"] is None
    assert plain["data"]["category"] == "fact"
    assert plain["data"]["tags"] == []
    assert plain["data"]["importance"] == pytest.approx(0.7)
    assert plain["data"]["source"] == "api"
    assert plain["data"]["supersedes"] == []
    assert plain["data"]["user_id"] == "alice"
    for f in ("created_at", "recorded_at"):
        _assert_iso_or_null(plain["data"][f], f)
        assert plain["data"][f] is not None
    for f in ("occurred_at", "valid_from", "valid_until", "expires_at"):
        assert plain["data"][f] is None, plain["data"]

    rel = next(h for h in sem_hits if "billing depends on auth gateway" in h["data"]["text"])
    assert rel["data"]["relationship"] == {
        "subject": "billing-service",
        "relation": "depends_on",
        "object": "auth-gateway",
    }, rel["data"]["relationship"]
    assert set(rel["data"]["relationship"].keys()) == {"subject", "relation", "object"}

    canon = next(h for h in sem_hits if "canonical relationship" in h["data"]["text"])
    assert canon["data"]["relationship"] == {"subject": "web", "relation": "uses", "object": "postgres"}

    # STM search hit exact 15 keys.
    _data(
        _write(
            sc,
            "stm",
            scope="user",
            conversation_id="conv_keys",
            content=f"{marker} stm summary content",
            **_alice(),
        )
    )
    stm_hits = _search(sc, f"{marker} stm summary", tiers=["stm"], **_alice())["hits"]
    assert stm_hits, "stm search returned no hits"
    stm_hit = stm_hits[0]
    assert stm_hit["tier"] == "stm"
    assert set(stm_hit["data"].keys()) == STM_DATA_KEYS, stm_hit["data"]
    assert "user_id" not in stm_hit["data"]
    assert stm_hit["data"]["summary"] == stm_hit["data"]["content"]

    # /read stm items use the exact same 15 keys.
    items = _data(_read(sc, "stm", conversation_id="conv_keys", user_id="alice", **_alice()))
    assert isinstance(items, list) and items
    assert set(items[0].keys()) == STM_DATA_KEYS, items[0]
    assert items[0]["summary"] == items[0]["content"]
    assert items[0]["conversation_id"] == "conv_keys"

    # /read stm without conversation_id -> 422.
    assert_detail_error(_read(sc, "stm", user_id="alice", **_alice()), 422)

    # /read semantic -> 422 (semantic reads ALWAYS go through search).
    detail = assert_detail_error(_read(sc, "semantic", query="anything", **_alice()), 422)
    assert "semantic" in json.dumps(detail).lower()


# ---------------------------------------------------------------------------
# 3. Legacy + string data normalization
# ---------------------------------------------------------------------------


def test_legacy_and_string_data_input_normalized(server) -> None:
    sc = _svc(server)

    # Legacy `content` string for stm.
    _data(
        _write(
            sc,
            "stm",
            scope="user",
            conversation_id="conv_legacy",
            content="legacy stm plain content text",
            **_alice(),
        )
    )
    items = _data(_read(sc, "stm", conversation_id="conv_legacy", user_id="alice", **_alice()))
    assert isinstance(items, list) and len(items) == 1, items
    item = items[0]
    assert set(item.keys()) == STM_DATA_KEYS
    assert item["summary"] == "legacy stm plain content text"
    assert item["content"] == "legacy stm plain content text"
    assert item["conversation_id"] == "conv_legacy"

    # Legacy `content` string for semantic.
    _data(_write(sc, "semantic", content="legacy semantic content fact marker_legacy_sem", **_alice()))
    sem_hits = _search(sc, "marker_legacy_sem", tiers=["semantic"])["hits"]
    assert sem_hits
    assert set(sem_hits[0]["data"].keys()) == SEMANTIC_DATA_KEYS
    assert sem_hits[0]["data"]["text"] == "legacy semantic content fact marker_legacy_sem"

    # Legacy metadata.key/value preferences.
    _data(
        _write(
            sc,
            "preferences",
            scope="user",
            content="legacy pref content",
            metadata={"key": "pref_from_metadata", "value": "meta-value"},
            **_alice(),
        )
    )
    assert _data(_read(sc, "preferences", key="pref_from_metadata", user_id="alice", **_alice())) == "meta-value"
    prefs_map = _data(_read(sc, "preferences", user_id="alice", **_alice()))
    assert prefs_map["pref_from_metadata"] == "meta-value"
    p_hits = _search(sc, "pref_from_metadata", tiers=["preferences"], **_alice())["hits"]
    assert p_hits
    assert set(p_hits[0]["data"].keys()) == PREFERENCES_DATA_KEYS
    assert p_hits[0]["data"]["key"] == "pref_from_metadata"
    assert p_hits[0]["data"]["value"] == "meta-value"

    # Top-level key/value preferences still work (new canonical `data` preferred).
    _data(_write(sc, "preferences", scope="user", key="top_level_pref", value=42, content="42", **_alice()))
    assert _data(_read(sc, "preferences", key="top_level_pref", user_id="alice", **_alice())) == 42

    # Plain-string `data` for semantic.
    _data(
        _write(
            sc,
            "semantic",
            content="",
            data="备份保留35天",
            **_alice(),
        )
    )
    zh_hits = _search(sc, "备份保留35天", tiers=["semantic"])["hits"]
    assert zh_hits, "plain-string data semantic write not searchable"
    assert zh_hits[0]["data"]["text"] == "备份保留35天"
    assert set(zh_hits[0]["data"].keys()) == SEMANTIC_DATA_KEYS


# ---------------------------------------------------------------------------
# 4. Tolerant salvage (bucket B) + format_repaired
# ---------------------------------------------------------------------------


def test_tolerant_salvage_bucket_b_and_format_repaired(server) -> None:
    sc = _svc(server)
    tag = "salvage_marker_"

    def _salvaged_text_hit(text: str) -> Dict[str, Any]:
        hits = _search(sc, text, tiers=["semantic"], top_k=10)["hits"]
        matched = [h for h in hits if h["data"]["text"] == text]
        assert matched, f"salvaged semantic write missing for {text!r}: {hits}"
        return matched[0]

    # 1. unparseable occurred_at -> null, text preserved.
    text1 = f"{tag}1 bad occurred at"
    _data(_write(sc, "semantic", content=text1, data={"text": text1, "occurred_at": "昨晚十一点"}, **_alice()))
    h1 = _salvaged_text_hit(text1)
    assert h1["data"]["occurred_at"] is None
    assert set(h1["data"].keys()) == SEMANTIC_DATA_KEYS
    assert h1["metadata"].get("format_repaired") is True, h1["metadata"]
    assert isinstance(h1["metadata"].get("format_notes"), list) and h1["metadata"]["format_notes"], h1["metadata"]

    # 2. tags string -> array.
    text2 = f"{tag}2 tags string"
    _data(_write(sc, "semantic", content=text2, data={"text": text2, "tags": "release, canary"}, **_alice()))
    h2 = _salvaged_text_hit(text2)
    assert h2["data"]["tags"] == ["release", "canary"], h2["data"]["tags"]
    assert h2["metadata"].get("format_repaired") is True, h2["metadata"]
    assert h2["metadata"].get("format_notes")

    # 3. unknown category -> fact; rule -> constraint.
    text3 = f"{tag}3 unknown category"
    _data(_write(sc, "semantic", content=text3, data={"text": text3, "category": "weird"}, **_alice()))
    h3 = _salvaged_text_hit(text3)
    assert h3["data"]["category"] == "fact", h3["data"]
    assert h3["metadata"].get("format_repaired") is True, h3["metadata"]

    text3b = f"{tag}3b rule category"
    _data(_write(sc, "semantic", content=text3b, data={"text": text3b, "category": "rule"}, **_alice()))
    h3b = _salvaged_text_hit(text3b)
    assert h3b["data"]["category"] == "constraint", h3b["data"]
    assert h3b["metadata"].get("format_repaired") is True, h3b["metadata"]

    # 4. importance clamp/string-parse.
    for label, raw, expected in (("hi", 3.5, 1.0), ("lo", -1, 0.0), ("str", "0.8", 0.8)):
        text4 = f"{tag}4 importance {label}"
        _data(_write(sc, "semantic", content=text4, data={"text": text4, "importance": raw}, **_alice()))
        h4 = _salvaged_text_hit(text4)
        assert h4["data"]["importance"] == pytest.approx(expected), (label, h4["data"])
        assert h4["metadata"].get("format_repaired") is True, (label, h4["metadata"])

    # 5. relationship salvage: missing relation -> related_to; non-object -> null;
    #    obj alias -> object, predicate alias -> relation; "Depends On" -> "depends_on".
    text5a = f"{tag}5a missing relation"
    _data(
        _write(
            sc,
            "semantic",
            content=text5a,
            data={"text": text5a, "relationship": {"subject": "A", "object": "B"}},
            **_alice(),
        )
    )
    h5a = _salvaged_text_hit(text5a)
    assert h5a["data"]["relationship"] == {"subject": "A", "relation": "related_to", "object": "B"}, h5a["data"]
    assert h5a["metadata"].get("format_repaired") is True, h5a["metadata"]

    text5b = f"{tag}5b non object relationship"
    _data(
        _write(
            sc,
            "semantic",
            content=text5b,
            data={"text": text5b, "relationship": "not-an-object"},
            **_alice(),
        )
    )
    h5b = _salvaged_text_hit(text5b)
    assert h5b["data"]["relationship"] is None, h5b["data"]
    assert h5b["metadata"].get("format_repaired") is True, h5b["metadata"]

    text5c = f"{tag}5c alias relationship"
    _data(
        _write(
            sc,
            "semantic",
            content=text5c,
            data={"text": text5c, "relationship": {"subject": "svc", "predicate": "Depends On", "obj": "db"}},
            **_alice(),
        )
    )
    h5c = _salvaged_text_hit(text5c)
    assert h5c["data"]["relationship"] == {"subject": "svc", "relation": "depends_on", "object": "db"}, h5c["data"]

    # 6. inverted valid_from >= valid_until -> both null.
    text6 = f"{tag}6 inverted window"
    _data(
        _write(
            sc,
            "semantic",
            content=text6,
            data={
                "text": text6,
                "valid_from": "2027-01-10T00:00:00Z",
                "valid_until": "2027-01-01T00:00:00Z",
            },
            **_alice(),
        )
    )
    h6 = _salvaged_text_hit(text6)
    assert h6["data"]["valid_from"] is None and h6["data"]["valid_until"] is None, h6["data"]
    assert h6["metadata"].get("format_repaired") is True, h6["metadata"]

    # 7. covers_to_turn < covers_from_turn on stm -> both null (salvaged, HTTP 2xx).
    r7 = _write(
        sc,
        "stm",
        scope="user",
        conversation_id="conv_salvage_stm",
        content=f"{tag}7 inverted turns",
        data={"summary": f"{tag}7 inverted turns", "covers_from_turn": 12, "covers_to_turn": 3},
        **_alice(),
    )
    assert r7.status == 200, r7.text
    stm_hits = _search(sc, f"{tag}7 inverted turns", tiers=["stm"], **_alice())["hits"]
    assert stm_hits, "salvaged stm write missing"
    h7 = stm_hits[0]
    assert h7["data"]["covers_from_turn"] is None and h7["data"]["covers_to_turn"] is None, h7["data"]
    assert set(h7["data"].keys()) == STM_DATA_KEYS
    assert h7["metadata"].get("format_repaired") is True, h7["metadata"]

    # 8. Clean canonical control: not format_repaired.
    text8 = f"{tag}8 clean canonical"
    _data(
        _write(
            sc,
            "semantic",
            content=text8,
            data={
                "text": text8,
                "category": "decision",
                "tags": ["clean", "canonical"],
                "importance": 0.9,
                "source": "parity",
                "occurred_at": "2027-01-01T08:00:00Z",
                "valid_from": "2027-01-01T00:00:00Z",
                "valid_until": "2027-02-01T00:00:00Z",
                "relationship": {"subject": "svc-a", "relation": "uses", "object": "db-b"},
            },
            **_alice(),
        )
    )
    h8 = _salvaged_text_hit(text8)
    assert h8["data"]["category"] == "decision"
    assert h8["data"]["tags"] == ["clean", "canonical"]
    assert h8["data"]["importance"] == pytest.approx(0.9)
    assert h8["data"]["source"] == "parity"
    assert h8["data"]["occurred_at"] == "2027-01-01T08:00:00Z"
    assert h8["data"]["valid_from"] == "2027-01-01T00:00:00Z"
    assert h8["data"]["valid_until"] == "2027-02-01T00:00:00Z"
    assert h8["data"]["relationship"] == {"subject": "svc-a", "relation": "uses", "object": "db-b"}
    assert not h8["metadata"].get("format_repaired", False), h8["metadata"]

    # Hard 422s: blank semantic text; blank stm with conversation_id; stm missing conversation_id.
    assert_detail_error(_write(sc, "semantic", content="", data=None, **_alice()), 422)
    assert_detail_error(_write(sc, "semantic", content="   ", **_alice()), 422)
    assert_detail_error(
        _write(sc, "stm", scope="user", conversation_id="conv_blank_stm", content="", data=None, **_alice()),
        422,
    )
    assert_detail_error(_write(sc, "stm", scope="user", content="stm without conversation", **_alice()), 422)
    assert_detail_error(
        _write(sc, "preferences", scope="user", content="no key anywhere", **_alice()),
        422,
    )


# ---------------------------------------------------------------------------
# 5. Bitemporal: occurred vs recorded, as_of / valid_at
# ---------------------------------------------------------------------------


def test_bitemporal_occurred_vs_recorded_and_as_of_valid_at(server) -> None:
    sc = _svc(server)
    now_epoch = int(time.time())

    def _iso(epoch: int) -> str:
        return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))

    yesterday_2340 = _iso(now_epoch - 86400 + 23 * 3600 + 40 * 60)
    yesterday_2330 = _iso(now_epoch - 86400 + 23 * 3600 + 30 * 60)
    yesterday_2359 = _iso(now_epoch - 86400 + 23 * 3600 + 59 * 60)
    now_plus_min = _iso(now_epoch + 60)
    next_week = _iso(now_epoch + 7 * 86400)

    text = "bitemporal_event_marker yesterday late deploy"
    _data(
        _write(
            sc,
            "semantic",
            content=text,
            data={"text": text, "occurred_at": yesterday_2340},
            **_alice(),
        )
    )
    all_hits = _search(sc, "bitemporal_event_marker", tiers=["semantic"])["hits"]
    assert all_hits
    d = all_hits[0]["data"]
    assert d["occurred_at"] == yesterday_2340, d
    assert d["recorded_at"] is not None and d["recorded_at"] != d["occurred_at"], d
    assert d["recorded_at"] > yesterday_2340, d
    for f in ("occurred_at", "recorded_at", "created_at"):
        _assert_iso_or_null(d[f], f)

    # as_of = record/system time: recorded today -> excluded by last night's as_of, included at now/min.
    s_early = _search(sc, "bitemporal_event_marker", tiers=["semantic"], as_of=yesterday_2359)["hits"]
    assert not [h for h in s_early if h["data"]["text"] == text], f"as_of before recorded_at leaked hit: {s_early}"
    s_late = _search(sc, "bitemporal_event_marker", tiers=["semantic"], as_of=now_plus_min)["hits"]
    assert [h for h in s_late if h["data"]["text"] == text], f"as_of after recorded_at missed hit: {s_late}"

    # valid_at = event/valid time: occurred_at start must be <= valid_at.
    v_before = _search(sc, "bitemporal_event_marker", tiers=["semantic"], valid_at=yesterday_2330)["hits"]
    assert not [h for h in v_before if h["data"]["text"] == text], "valid_at before occurred_at leaked hit"
    v_after = _search(sc, "bitemporal_event_marker", tiers=["semantic"], valid_at=yesterday_2359)["hits"]
    assert [h for h in v_after if h["data"]["text"] == text], "valid_at after occurred_at missed hit"

    # as_of and valid_at are independent: as_of yesterday excludes even with valid_at now.
    s_indep = _search(sc, "bitemporal_event_marker", tiers=["semantic"], as_of=yesterday_2359, valid_at=now_plus_min)["hits"]
    assert not [h for h in s_indep if h["data"]["text"] == text]

    # valid_from / valid_until window filter on valid_at (future window).
    ftext = "bitemporal_future_window_marker quarterly window"
    _data(
        _write(
            sc,
            "semantic",
            content=ftext,
            data={"text": ftext, "valid_from": next_week},
            **_alice(),
        )
    )
    w_now = _search(sc, "bitemporal_future_window_marker", tiers=["semantic"], valid_at=_iso(now_epoch))["hits"]
    assert not [h for h in w_now if h["data"]["text"] == ftext], "future valid_from leaked at valid_at now"
    w_next = _search(sc, "bitemporal_future_window_marker", tiers=["semantic"], valid_at=_iso(now_epoch + 8 * 86400))["hits"]
    assert [h for h in w_next if h["data"]["text"] == ftext], "future valid_from missed at valid_at next week"
    # Without valid_at it is visible (no window filter).
    w_plain = _search(sc, "bitemporal_future_window_marker", tiers=["semantic"])["hits"]
    assert [h for h in w_plain if h["data"]["text"] == ftext]

    # valid_until only filters when set; verifying an inclusive lower bound (valid_from) &
    # exclusive upper bound needs both bounds present, so write an explicit window entry.
    wtext = "bitemporal_explicit_window_marker windowed"
    _data(
        _write(
            sc,
            "semantic",
            content=wtext,
            data={"text": wtext, "valid_from": yesterday_2330, "valid_until": next_week},
            **_alice(),
        )
    )
    assert [h for h in _search(sc, "bitemporal_explicit_window_marker", tiers=["semantic"], valid_at=yesterday_2330)["hits"] if h["data"]["text"] == wtext]
    assert not [h for h in _search(sc, "bitemporal_explicit_window_marker", tiers=["semantic"], valid_at=_iso(now_epoch - 86400 + 23 * 3600 + 29 * 60))["hits"] if h["data"]["text"] == wtext]
    assert [h for h in _search(sc, "bitemporal_explicit_window_marker", tiers=["semantic"], valid_at=_iso(now_epoch + 7 * 86400 - 60))["hits"] if h["data"]["text"] == wtext]
    assert not [h for h in _search(sc, "bitemporal_explicit_window_marker", tiers=["semantic"], valid_at=next_week)["hits"] if h["data"]["text"] == wtext], "valid_until must be exclusive"

    # valid_from with no valid_until stays valid at/after valid_from.
    w_no_until = _search(sc, "bitemporal_future_window_marker", tiers=["semantic"], valid_at=next_week)["hits"]
    assert [h for h in w_no_until if h["data"]["text"] == ftext], "missing valid_until must not expire entry"

    # /read respects as_of as well.
    _data(_write(sc, "preferences", scope="user", key="pref_time", value="v1", content="v1", **_alice()))
    r_early = _data(_read(sc, "preferences", key="pref_time", user_id="alice", as_of=yesterday_2359, **_alice()))
    assert r_early is None, r_early
    r_now = _data(_read(sc, "preferences", key="pref_time", user_id="alice", as_of=now_plus_min, **_alice()))
    assert r_now == "v1"

    # Invalid as_of on /read, /search, /context -> 422.
    for bad in ("not-a-date", True, -5):
        assert_detail_error(_read(sc, "preferences", key="pref_time", user_id="alice", as_of=bad, **_alice()), 422)
        assert_detail_error(
            _call(sc, "/v1/memory/search", {**_scope(), "query": "bitemporal", "top_k": 5, "as_of": bad}),
            422,
        )
        assert_detail_error(
            _call(sc, "/v1/memory/context", {**_scope(), "query": "bitemporal", "user_id": "alice", "as_of": bad, **_alice()},
            ),
            422,
        )
    # Invalid valid_at is rejected too.
    assert_detail_error(
        _call(sc, "/v1/memory/search", {**_scope(), "query": "bitemporal", "top_k": 5, "valid_at": "yesterday-ish"}),
        422,
    )

    # STM occurred_from/occurred_to remain None when not given; occurred_to sets occurred_at.
    now_z = _iso(now_epoch)
    _data(
        _write(
            sc,
            "stm",
            scope="user",
            conversation_id="conv_bt_stm",
            content="bitemporal stm plain",
            occurred_to=now_z,
            **_alice(),
        )
    )
    stm_items = _data(_read(sc, "stm", conversation_id="conv_bt_stm", user_id="alice", **_alice()))
    assert stm_items
    si = stm_items[0]
    assert si["occurred_to"] == now_z
    assert si["occurred_at"] == now_z, si
    assert si["occurred_from"] is None
    _assert_iso_or_null(si["recorded_at"], "recorded_at")


# ---------------------------------------------------------------------------
# 6. supersedes + auto_supersede + cross-user private protection
# ---------------------------------------------------------------------------


def test_supersedes_and_cross_user_private_protection(server) -> None:
    sc = _svc(server)

    a_id_text = "supersedes_target_alpha marker"
    w_a = _data(_write(sc, "semantic", content=a_id_text, **_alice()))
    a_id = w_a["entry_id"]
    assert a_id

    b_text = "supersedes_replacement_beta marker"
    w_b = _data(_write(sc, "semantic", content=b_text, supersedes=[a_id], **_alice()))
    b_id = w_b["entry_id"]
    assert b_id != a_id
    assert a_id in (w_b.get("superseded") or []), w_b

    active = _search(sc, "marker", tiers=["semantic"], top_k=50)["hits"]
    active_texts = {h["data"]["text"] for h in active}
    assert b_text in active_texts
    assert a_id_text not in active_texts, "superseded entry still returned by default search"

    with_sup = _search(sc, "marker", tiers=["semantic"], top_k=50, include_superseded=True)["hits"]
    old_hit = next((h for h in with_sup if h["entry_id"] == a_id), None)
    assert old_hit is not None, "include_superseded did not return superseded entry"
    assert old_hit["metadata"].get("superseded_by") == b_id, old_hit["metadata"]

    # /retrieve search lane excludes the superseded entry.
    ret = _data(
        _call(sc, "/v1/memory/retrieve", {
                **_scope(),
                "queries": [
                    {
                        "name": "sem",
                        "kind": "search",
                        "query": "marker",
                        "tiers": ["semantic"],
                        "top_k": 50,
                        **{"actor_user_id": "alice", "actor_role": "user"},
                    }
                ],
            },
        )
    )
    results = ret.get("results") or []
    assert results and results[0].get("ok") is True, ret
    lane_hits = (results[0].get("data") or {}).get("hits") or []
    assert not [h for h in lane_hits if h.get("entry_id") == a_id], lane_hits

    # Non-existent target id ignored idempotently (200).
    ghost = _data(
        _write(sc, "semantic", content="supersedes_non_existent_target marker", supersedes=["no_such_entry_id_xyz"], **_alice())
    )
    assert ghost["entry_id"]

    # Cross-user private target protection: Bob superseding Alice's private STM entry -> 403,
    # Alice's entry untouched and NOT superseded, no new entry persisted from Bob.
    alice_stm_text = "alice_private_stm_supersede_guard"
    alice_stm = _data(
        _write(
            sc,
            "stm",
            scope="user",
            conversation_id="conv_guard",
            content=alice_stm_text,
            **_alice(),
        )
    )
    alice_stm_id = alice_stm["entry_id"]
    assert alice_stm_id
    before_count = len(_search(sc, "stm", tiers=["stm"], top_k=100)["hits"])
    assert_detail_error(
        _write(
            sc,
            "stm",
            scope="user",
            conversation_id="conv_bob_guard",
            content="bob tries to supersede alice stm",
            supersedes=[alice_stm_id],
            **_bob(),
        ),
        403,
    )
    # Preferences are upserted by (owner, key) logical key (not append-superseded), matching byrag-mem:
    # another user passing supersedes on preferences cannot touch Alice's preference key.
    alice_pref = _data(
        _write(sc, "preferences", scope="user", key="guard_pref", value="secret-pref-value", content="guard", **_alice())
    )
    _write(
        sc,
        "preferences",
        scope="user",
        key="bob_guard_pref",
        value="bob-value",
        content="bob",
        supersedes=[alice_pref["entry_id"]],
        **_bob(),
    )
    assert _data(_read(sc, "preferences", key="guard_pref", user_id="alice", **_alice())) == "secret-pref-value"

    # Alice's entries still active and readable; not superseded.
    with_sup_stm = _search(sc, "stm", tiers=["stm"], top_k=100, include_superseded=True, **_alice())["hits"]
    hit = next((h for h in with_sup_stm if h["entry_id"] == alice_stm_id), None)
    assert hit is not None, "alice stm entry vanished after bob's 403 supersedes attempt"
    assert "superseded_by" not in hit["metadata"], hit["metadata"]
    alice_items = _data(_read(sc, "stm", conversation_id="conv_guard", user_id="alice", **_alice()))
    assert any(it["entry_id"] == alice_stm_id for it in alice_items), alice_items
    assert _data(_read(sc, "preferences", key="guard_pref", user_id="alice", **_alice())) == "secret-pref-value"

    # Bob got nothing persisted: search count unchanged and Bob has no entries.
    after_count = len(_search(sc, "stm", tiers=["stm"], top_k=100)["hits"])
    assert after_count == before_count, (before_count, after_count)
    bob_items = _data(_read(sc, "stm", conversation_id="conv_bob_guard", user_id="bob", **_bob()))
    assert bob_items == [], bob_items
    bob_pref = _data(_read(sc, "preferences", key="bob_guard_pref", user_id="bob", **_bob()))
    assert bob_pref == "bob-value", bob_pref

    # Same-user supersede of private entries is allowed.
    w_stm2 = _data(
        _write(
            sc,
            "stm",
            scope="user",
            conversation_id="conv_guard",
            content="alice stm replacement",
            supersedes=[alice_stm_id],
            **_alice(),
        )
    )
    assert alice_stm_id in (w_stm2.get("superseded") or []), w_stm2
    alice_after = _data(_read(sc, "stm", conversation_id="conv_guard", user_id="alice", **_alice()))
    texts = [it["summary"] for it in alice_after]
    assert "alice stm replacement" in texts and alice_stm_text not in texts, texts

    # auto_supersede: single-valued relation replaces prior same-subject cluster.
    auto1 = _data(
        _write(
            sc,
            "semantic",
            content="auto_sup_marker svc hosted in cluster-1",
            data={"text": "auto_sup_marker svc hosted in cluster-1", "relationship": {"subject": "svc", "relation": "hosted_in", "object": "cluster-1"}},
            auto_supersede=True,
            **_alice(),
        )
    )
    auto2 = _data(
        _write(
            sc,
            "semantic",
            content="auto_sup_marker svc hosted in cluster-2",
            data={"text": "auto_sup_marker svc hosted in cluster-2", "relationship": {"subject": "svc", "relation": "hosted_in", "object": "cluster-2"}},
            auto_supersede=True,
            **_alice(),
        )
    )
    assert auto1["entry_id"] in (auto2.get("superseded") or []), auto2
    active_auto = [h["data"]["text"] for h in _search(sc, "auto_sup_marker", tiers=["semantic"], top_k=20)["hits"]]
    assert any("cluster-2" in t for t in active_auto), active_auto
    assert not any("cluster-1" in t for t in active_auto), active_auto
    all_auto = [h["data"]["text"] for h in _search(sc, "auto_sup_marker", tiers=["semantic"], top_k=20, include_superseded=True)["hits"]]
    assert any("cluster-1" in t for t in all_auto) and any("cluster-2" in t for t in all_auto), all_auto

    # Multi-valued relation (depends_on) is NEVER auto-superseded.
    dep1 = _data(
        _write(
            sc,
            "semantic",
            content="auto_dep_marker svc depends on cache",
            data={"text": "auto_dep_marker svc depends on cache", "relationship": {"subject": "svc", "relation": "depends_on", "object": "cache"}},
            auto_supersede=True,
            **_alice(),
        )
    )
    _data(
        _write(
            sc,
            "semantic",
            content="auto_dep_marker svc depends on queue",
            data={"text": "auto_dep_marker svc depends on queue", "relationship": {"subject": "svc", "relation": "depends_on", "object": "queue"}},
            auto_supersede=True,
            **_alice(),
        )
    )
    dep_active = [h["data"]["text"] for h in _search(sc, "auto_dep_marker", tiers=["semantic"], top_k=20)["hits"]]
    assert any("cache" in t for t in dep_active) and any("queue" in t for t in dep_active), dep_active
    assert dep1["entry_id"]


# ---------------------------------------------------------------------------
# 7. entity / relation filters
# ---------------------------------------------------------------------------


def test_entity_and_relation_search_filters(server) -> None:
    sc = _svc(server)
    tag = "entrel_marker"
    _data(
        _write(
            sc,
            "semantic",
            content=f"{tag} billing depends on auth",
            data={"text": f"{tag} billing depends on auth", "relationship": {"subject": "Billing-Service", "relation": "Depends On", "object": "Auth-Gateway"}},
            **_alice(),
        )
    )
    _data(
        _write(
            sc,
            "semantic",
            content=f"{tag} plain note no relationship",
            **_alice(),
        )
    )

    def _texts(hits: List[Dict[str, Any]]) -> List[str]:
        return [h["data"]["text"] for h in hits]

    by_subject = _search(sc, tag, tiers=["semantic"], entity="billing-service")["hits"]
    assert _texts(by_subject) == [f"{tag} billing depends on auth"], by_subject
    by_object = _search(sc, tag, tiers=["semantic"], entity="AUTH-gateway")["hits"]
    assert _texts(by_object) == [f"{tag} billing depends on auth"], by_object
    none = _search(sc, tag, tiers=["semantic"], entity="nobody-here")["hits"]
    assert none == [], none

    rel_filtered = _search(sc, tag, tiers=["semantic"], relation="Depends On")["hits"]
    assert _texts(rel_filtered) == [f"{tag} billing depends on auth"], rel_filtered
    rel_canon = _search(sc, tag, tiers=["semantic"], relation="depends_on")["hits"]
    assert _texts(rel_canon) == [f"{tag} billing depends on auth"], rel_canon
    rel_none = _search(sc, tag, tiers=["semantic"], relation="hosted_in")["hits"]
    assert rel_none == [], rel_none

    # Items without relationship are excluded whenever entity/relation filter is given.
    plain_only = _search(sc, "plain note relationship", tiers=["semantic"], top_k=20, entity="Billing-Service")["hits"]
    assert plain_only == [], plain_only

    # /retrieve queries[] forward entity/relation filters.
    ret = _data(
        _call(sc, "/v1/memory/retrieve", {
                **_scope(),
                "queries": [
                    {
                        "name": "by_entity",
                        "kind": "search",
                        "query": tag,
                        "tiers": ["semantic"],
                        "top_k": 10,
                        "entity": "billing-service",
                    },
                    {
                        "name": "by_relation",
                        "kind": "search",
                        "query": tag,
                        "tiers": ["semantic"],
                        "top_k": 10,
                        "relation": "Depends On",
                    },
                ],
            },
        )
    )
    results = {r["name"]: r for r in ret.get("results") or []}
    assert results["by_entity"]["ok"] is True, results
    ent_hits = (results["by_entity"].get("data") or {}).get("hits") or []
    assert _texts(ent_hits) == [f"{tag} billing depends on auth"], ent_hits
    assert results["by_relation"]["ok"] is True, results
    rel_hits = (results["by_relation"].get("data") or {}).get("hits") or []
    assert _texts(rel_hits) == [f"{tag} billing depends on auth"], rel_hits


# ---------------------------------------------------------------------------
# 8. STM chunk ranges, exclude_recent_turns, plain content
# ---------------------------------------------------------------------------


def test_stm_chunk_ranges_exclude_recent_turns_and_plain_content(server) -> None:
    sc = _svc(server)
    conv = "conv_chunks"
    for start, end in ((1, 5), (6, 10), (11, 15)):
        _data(
            _write(
                sc,
                "stm",
                scope="user",
                conversation_id=conv,
                content=f"chunk summary {start}-{end}",
                data={
                    "summary": f"chunk summary {start}-{end}",
                    "covers_from_turn": start,
                    "covers_to_turn": end,
                },
                **_alice(),
            )
        )

    # /read chronological oldest -> newest.
    items = _data(_read(sc, "stm", conversation_id=conv, user_id="alice", **_alice()))
    assert [(it["covers_from_turn"], it["covers_to_turn"]) for it in items] == [(1, 5), (6, 10), (11, 15)], items
    for it in items:
        assert set(it.keys()) == STM_DATA_KEYS
        assert it["summary"] == it["content"]

    # exclude_recent_turns=5: max_turn=15, cutoff=10 -> keeps covers_to [5, 10].
    ex5 = _data(_read(sc, "stm", conversation_id=conv, user_id="alice", exclude_recent_turns=5, **_alice()))
    assert [it["covers_to_turn"] for it in ex5] == [5, 10], ex5
    assert [it["covers_from_turn"] for it in ex5] == [1, 6], ex5

    # exclude_recent_turns=10: cutoff=5 -> keeps [5].
    ex10 = _data(_read(sc, "stm", conversation_id=conv, user_id="alice", exclude_recent_turns=10, **_alice()))
    assert [it["covers_to_turn"] for it in ex10] == [5], ex10

    # exclude_recent_turns=20: cutoff=-5 -> empty.
    ex20 = _data(_read(sc, "stm", conversation_id=conv, user_id="alice", exclude_recent_turns=20, **_alice()))
    assert ex20 == [], ex20

    # /retrieve read lane forwards exclude_recent_turns.
    ret = _data(
        _call(sc, "/v1/memory/retrieve", {
                **_scope(),
                "queries": [
                    {
                        "name": "stm_lane",
                        "kind": "read",
                        "tier": "stm",
                        "conversation_id": conv,
                        "user_id": "alice",
                        "exclude_recent_turns": 5,
                        **{"actor_user_id": "alice", "actor_role": "user"},
                    }
                ],
            },
        )
    )
    lane = (ret.get("results") or [])[0]
    assert lane["ok"] is True, ret
    lane_items = lane.get("data") or []
    assert [it["covers_to_turn"] for it in lane_items] == [5, 10], lane_items

    # Plain content-only STM write (no summary/data) is readable and renders once in /context.
    plain_conv = "conv_plain"
    plain_text = "今晚只对灰度集群发布 plain_stm_marker"
    _data(_write(sc, "stm", scope="user", conversation_id=plain_conv, content=plain_text, **_alice()))
    plain_items = _data(_read(sc, "stm", conversation_id=plain_conv, user_id="alice", **_alice()))
    assert len(plain_items) == 1, plain_items
    assert set(plain_items[0].keys()) == STM_DATA_KEYS
    assert plain_items[0]["summary"] == plain_text
    assert plain_items[0]["content"] == plain_text

    ctx = _data(
        _call(sc, "/v1/memory/context", {
                **_scope(),
                "query": "no sem",
                "user_id": "alice",
                "conversation_id": plain_conv,
                "include_preferences": False,
                "include_semantic": False,
                "include_stm": True,
                **_alice(),
            },
        )
    )
    assert ctx["content"].count("plain_stm_marker") == 1, ctx["content"]
    assert ctx["dynamic_context"].count("plain_stm_marker") == 1, ctx["dynamic_context"]

    # Cross-user /read isolation: Bob cannot read Alice's conversation entries.
    bob_items = _data(_read(sc, "stm", conversation_id=plain_conv, user_id="bob", **_bob()))
    assert bob_items == [], bob_items
    assert_detail_error(_read(sc, "stm", conversation_id=plain_conv, user_id="alice", **_bob()), 403)
    assert _data(_read(sc, "stm", conversation_id=plain_conv, **_bob())) == []
    alice_own = _data(_read(sc, "stm", conversation_id=plain_conv, **_alice()))
    assert isinstance(alice_own, list) and any("plain_stm_marker" in it["summary"] for it in alice_own), alice_own
    # Bob's own write to the same conversation_id is isolated from Alice's.
    _data(_write(sc, "stm", scope="user", conversation_id=plain_conv, content="bob private plain", **_bob()))
    bob_own = _data(_read(sc, "stm", conversation_id=plain_conv, user_id="bob", **_bob()))
    assert [it["summary"] for it in bob_own] == ["bob private plain"], bob_own
    alice_own = _data(_read(sc, "stm", conversation_id=plain_conv, user_id="alice", **_alice()))
    assert [it["summary"] for it in alice_own] == [plain_text], alice_own


# ---------------------------------------------------------------------------
# 9. Context stable_prefix / dynamic_context / cache semantics
# ---------------------------------------------------------------------------


def test_context_stable_prefix_dynamic_context_and_cache_semantics(server) -> None:
    sc = _svc(server)

    for key, val in (("zeta", "last"), ("alpha", "first"), ("mid", 7)):
        _data(_write(sc, "preferences", scope="user", key=key, value=val, content=str(val), **_alice()))
    _data(_write(sc, "semantic", content="ctxstable_marker semantic fact about deploys", **_alice()))
    for start, end in ((1, 5), (6, 10)):
        _data(
            _write(
                sc,
                "stm",
                scope="user",
                conversation_id="conv_ctx",
                content=f"ctxstable chunk {start}-{end}",
                data={"summary": f"ctxstable chunk {start}-{end}", "covers_from_turn": start, "covers_to_turn": end},
                **_alice(),
            )
        )

    body = {
        **_scope(),
        "query": "ctxstable_marker",
        "user_id": "alice",
        "conversation_id": "conv_ctx",
        "system_prompt": "You are a test assistant.",
        "top_k": 5,
        **_alice(),
    }
    d = _data(_call(sc, "/v1/memory/context", body))
    for k in (
        "content",
        "messages",
        "backend_calls",
        "prefix_stable",
        "prompt_chars",
        "degraded",
        "state",
        "stable_prefix",
        "dynamic_context",
    ):
        assert k in d, f"context data missing {k}: {sorted(d.keys())}"
    assert isinstance(d["stable_prefix"], str) and d["stable_prefix"]
    assert isinstance(d["dynamic_context"], str) and d["dynamic_context"]
    assert isinstance(d["prefix_stable"], bool)
    assert isinstance(d["messages"], list) and d["messages"] and d["messages"][0]["role"] == "system"

    sp = d["stable_prefix"]
    assert "## User Preferences" in sp, sp
    assert "- alpha: first" in sp and "- zeta: last" in sp and "- mid: 7" in sp, sp
    assert sp.index("- alpha: first") < sp.index("- mid: 7") < sp.index("- zeta: last"), sp
    assert "Relevant Semantic Facts" not in sp, sp
    assert "Recent Conversation Memory" not in sp, sp

    dyn = d["dynamic_context"]
    assert "## Relevant Semantic Facts" in dyn, dyn
    assert "## Recent Conversation Memory" in dyn, dyn
    assert "ctxstable_marker semantic fact about deploys" in dyn, dyn
    assert "ctxstable chunk 1-5" in dyn and "ctxstable chunk 6-10" in dyn, dyn
    assert dyn.index("## Relevant Semantic Facts") < dyn.index("## Recent Conversation Memory"), dyn
    assert dyn.index("ctxstable chunk 1-5") < dyn.index("ctxstable chunk 6-10"), dyn
    assert dyn.count("ctxstable chunk 1-5") == 1, dyn
    assert dyn.count("ctxstable chunk 6-10") == 1, dyn
    assert d["content"].count("ctxstable chunk 1-5") == 1, d["content"]

    content = d["content"]
    assert "You are a test assistant." in content
    assert "## Memory Use Rules" in content
    assert sp in content and dyn in content, content
    assert content.index(sp) < content.index(dyn), content

    # Legacy include_wm/include_graph flags are accepted and ignored: no WM/Graph sections.
    legacy = _data(
        _call(sc, "/v1/memory/context", {**body, "include_wm": True, "include_graph": True, "task_id": "task_ctx", "graph_top_k": 5},
        )
    )
    for section in ("Knowledge Graph", "Working Memory", "## WM"):
        assert section not in legacy["content"], (section, legacy["content"])
        assert section not in legacy["dynamic_context"], (section, legacy["dynamic_context"])
    assert legacy["stable_prefix"] == sp, "stable_prefix must be byte-identical across turns"

    # /context alias build_context behaves identically.
    alias = _data(_call(sc, "/v1/memory/build_context", body))
    assert alias["stable_prefix"] == sp
    assert alias["dynamic_context"] == dyn

    # prefix_stable is honest: True when no query-ranked semantic and no STM lane is included.
    stable_only = _data(
        _call(sc, "/v1/memory/context", {
                **_scope(),
                "query": "ctxstable_marker",
                "user_id": "alice",
                "include_preferences": True,
                "include_semantic": False,
                "include_stm": False,
                **_alice(),
            },
        )
    )
    assert stable_only["prefix_stable"] is True, stable_only
    assert stable_only["stable_prefix"] == sp
    assert stable_only["dynamic_context"] == "", stable_only["dynamic_context"]

    # False when query-ranked semantic lane is enabled (default include_semantic True).
    assert d["prefix_stable"] is False, d
    # False when only STM is enabled too.
    stm_only = _data(
        _call(sc, "/v1/memory/context", {
                **_scope(),
                "query": "ctxstable_marker",
                "user_id": "alice",
                "conversation_id": "conv_ctx",
                "include_preferences": False,
                "include_semantic": False,
                "include_stm": True,
                **_alice(),
            },
        )
    )
    assert stm_only["prefix_stable"] is False, stm_only
    assert stm_only["stable_prefix"] == ""
    assert "## Recent Conversation Memory" in stm_only["dynamic_context"]

    # exclude_recent_turns forwarded to the STM lane on /context.
    ex = _data(
        _call(sc, "/v1/memory/context", {
                **_scope(),
                "query": "ctxstable_marker",
                "user_id": "alice",
                "conversation_id": "conv_ctx",
                "include_preferences": False,
                "include_semantic": False,
                "include_stm": True,
                "exclude_recent_turns": 5,
                **_alice(),
            },
        )
    )
    assert "ctxstable chunk 1-5" in ex["dynamic_context"], ex["dynamic_context"]
    assert "ctxstable chunk 6-10" not in ex["dynamic_context"], ex["dynamic_context"]


# ---------------------------------------------------------------------------
# 10. Stats + legacy files never surface
# ---------------------------------------------------------------------------


def test_stats_and_legacy_files_never_surface(server_factory) -> None:
    server = server_factory(env={"AGENT_MEMORY_INDEX_REBUILD_ENABLED": "1"})
    sc = _svc(server)
    tenant, ws = "t_legacy", "ws_legacy"
    scope = _scope(tenant, ws)

    # Ensure workspace directory exists via one canonical write first, then locate its exact
    # on-disk root from `stats.file_first.root` (paths are hash-encoded by `safe_scope_part`).
    _data(_call(sc, "/v1/memory/write", {**scope, "tier": "preferences", "scope": "user", "key": "theme", "value": "dark", "content": "dark", **_alice()}))
    st_init = _data(sc.post("/v1/memory/stats", json_body=scope))
    ws_root = Path(st_init["file_first"]["root"])
    # Pre-seed legacy wm/ and graph/ markdown files directly on disk (old 5-tier layout).
    assert ws_root.is_dir(), f"workspace dir missing: {ws_root}"
    legacy_files = {
        ws_root / "wm" / "alice" / "legacy_task.md": {
            "wm_legacy_marker": "legacy working memory state that must never surface",
            "metadata": {"id": "legacy_wm_entry_1", "tier": "wm", "user_id": "alice", "task_id": "legacy_task", "key": "legacy_wm_key", "value": "legacy_wm_value", "memory_kind": "working_state"},
        },
        ws_root / "graph" / "relations" / "legacy_rel.md": {
            "graph_legacy_marker": "legacy graph relation that must never surface",
            "metadata": {"id": "legacy_graph_entry_1", "tier": "graph", "subject": "graph_legacy_marker", "relation": "uses", "obj": "legacy", "memory_kind": "kg_relation"},
        },
        ws_root / "wm" / "legacy_root_task.md": {
            "wm_legacy_root_marker": "legacy root working memory that must never surface",
            "metadata": {"id": "legacy_wm_entry_2", "tier": "wm", "user_id": "alice", "task_id": "legacy_root_task", "memory_kind": "working_state"},
        },
    }
    for path, (text, meta) in legacy_files.items():
        path.parent.mkdir(parents=True, exist_ok=True)
        header = "<!-- am:entry " + json.dumps(meta, ensure_ascii=False) + " -->"
        path.write_text(f"{header}\n{text}\n", encoding="utf-8")

    # Write one canonical entry of each tier so stats reflect real counts only.
    _data(_call(sc, "/v1/memory/write", {**scope, "tier": "preferences", "scope": "user", "key": "theme", "value": "dark", "content": "dark", **_alice()}))
    _data(_call(sc, "/v1/memory/write", {**scope, "tier": "semantic", "scope": "project", "content": "stats canonical semantic fact", **_alice()}))
    _data(_call(sc, "/v1/memory/write", {**scope, "tier": "stm", "scope": "user", "conversation_id": "conv_stats", "content": "stats canonical stm summary", **_alice()}))

    rb = _data(sc.post("/v1/memory/index/rebuild", json_body={**scope, "actor_role": "admin"}))
    assert isinstance(rb, dict)

    st = _data(sc.post("/v1/memory/stats", json_body=scope))
    for k in ("preferences", "semantic", "stm", "ltm", "entries", "file_first"):
        assert k in st, f"stats missing {k}: {sorted(st.keys())}"
    assert "wm" not in st, f"stats must not expose wm: {sorted(st.keys())}"
    assert "knowledge_graph" not in st, f"stats must not expose knowledge_graph: {sorted(st.keys())}"
    assert "graph_enabled" not in st, f"stats must not expose graph_enabled: {sorted(st.keys())}"
    assert st["preferences"]["count"] == 1, st["preferences"]
    assert st["semantic"]["count"] == 1, st["semantic"]
    assert st["stm"]["count"] == 1, st["stm"]
    assert st["ltm"]["count"] == st["preferences"]["count"] + st["semantic"]["count"], st["ltm"]
    assert st["entries"] == 3, st["entries"]

    # Legacy entries never surface through /search (default tiers, explicit canonical tiers, all tiers).
    for marker in ("wm_legacy_marker", "graph_legacy_marker", "wm_legacy_root_marker", "legacy_wm_value"):
        for tiers in (None, ["preferences", "semantic", "stm"]):
            body = {**scope, "query": marker, "top_k": 20, "actor_role": "admin"}
            if tiers is not None:
                body["tiers"] = tiers
            hits = _data(_call(sc, "/v1/memory/search", body))["hits"]
            assert not [h for h in hits if h.get("entry_id", "").startswith("legacy_") or h.get("tier") in ("wm", "graph")], (marker, hits)
            assert not _hits_by_marker(hits, "wm_legacy_marker"), (marker, hits)
            assert not _hits_by_marker(hits, "graph_legacy_marker"), (marker, hits)

    # Legacy wm/graph /read and /get never return legacy content.
    for tier, kw in (("wm", {"task_id": "legacy_task"}), ("graph", {"query": "graph_legacy_marker"})):
        r = _read(sc, tier, user_id="alice", **kw, **_alice())
        assert_detail_error(r, 422)
        assert "legacy" not in r.text.lower() or "unsupported tier" in r.text.lower(), r.text
    for rel in ("wm/alice/legacy_task.md", "graph/relations/legacy_rel.md", "wm/legacy_root_task.md"):
        g = _call(sc, "/v1/memory/get", {**scope, "path": rel, "actor_role": "admin"})
        assert g.status in (403, 404, 422), f"legacy path {rel} readable: {g.status} {g.text[:300]}"
        assert "legacy" not in g.text.lower() or "not found" in g.text.lower(), g.text

    # /context never picks up legacy entries either.
    ctx = _data(
        _call(sc, "/v1/memory/context", {**scope, "query": "legacy", "user_id": "alice", "include_wm": True, "include_graph": True, "task_id": "legacy_task", **_alice()},
        )
    )
    assert "Working Memory" not in ctx["content"] and "Knowledge Graph" not in ctx["content"], ctx["content"]
    assert "legacy graph relation that must never surface" not in ctx["content"]
    assert "legacy working memory state" not in ctx["content"]

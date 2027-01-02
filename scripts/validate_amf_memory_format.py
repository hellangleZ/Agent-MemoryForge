#!/usr/bin/env python3
"""Standalone validation of the canonical AMF 3-tier JSON memory format.

Exercises a live AMF memory service over HTTP with stdlib only:

  Bucket A  clean canonical JSON -> exact 11/15/15 keys, native types preserved,
            metadata.format_repaired == False
  Bucket B  messy LLM-shaped writes -> HTTP 2xx, text preserved, canonical data,
            metadata.format_repaired == True with non-empty format_notes
  Bucket C  hard rejections (removed tiers, blank text, missing pref key) -> HTTP 422
            and zero entries persisted

Usage:
  AMF_BASE_URL=http://127.0.0.1:18080 MEMORY_SERVICE_API_KEY=... \
      python3 scripts/validate_amf_memory_format.py

Environment:
  AMF_BASE_URL               base URL (default http://127.0.0.1:18080)
  MEMORY_SERVICE_API_KEY / AGENT_MEMORY_SERVICE_API_KEY / AMF_SERVICE_API_KEY
                             optional service key sent as x-agent-memory-service-key

Exit code: 0 if every check in all three buckets passes, 1 otherwise (non-zero on
connection errors). No keys or secrets are ever printed or written to disk.
"""

from __future__ import annotations

import datetime
import json
import os
import sys
import time
import urllib.error
import urllib.request
import uuid

BASE_URL = (os.environ.get("AMF_BASE_URL") or "http://127.0.0.1:18080").rstrip("/")

PREFERENCE_KEYS = {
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

SEMANTIC_KEYS = {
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

STM_KEYS = {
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


def _service_key() -> str:
    for env_name in (
        "MEMORY_SERVICE_API_KEY",
        "AGENT_MEMORY_SERVICE_API_KEY",
        "AMF_SERVICE_API_KEY",
    ):
        val = (os.environ.get(env_name) or "").strip()
        if val:
            return val
    return ""


SERVICE_KEY = _service_key()


class HttpResult:
    def __init__(self, status: int, body, error: str = ""):
        self.status = status
        self.body = body
        self.error = error

    @property
    def ok(self) -> bool:
        return 200 <= self.status < 300

    @property
    def data(self):
        if isinstance(self.body, dict) and "data" in self.body and "status" in self.body:
            return self.body.get("data")
        return self.body


def post(path: str, payload: dict, timeout: float = 30.0) -> HttpResult:
    url = BASE_URL + path
    raw = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    headers = {"Content-Type": "application/json", "Accept": "application/json"}
    if SERVICE_KEY:
        headers["x-agent-memory-service-key"] = SERVICE_KEY
    req = urllib.request.Request(url, data=raw, headers=headers, method="POST")
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            text = resp.read().decode("utf-8", errors="replace")
            try:
                body = json.loads(text) if text else None
            except json.JSONDecodeError:
                body = text
            return HttpResult(resp.status, body)
    except urllib.error.HTTPError as exc:
        text = ""
        try:
            text = exc.read().decode("utf-8", errors="replace")
        except Exception:
            pass
        try:
            body = json.loads(text) if text else None
        except json.JSONDecodeError:
            body = text
        return HttpResult(exc.code, body)
    except urllib.error.URLError as exc:
        return HttpResult(0, None, error=f"connection error: {exc.reason}")
    except Exception as exc:  # pragma: no cover - defensive
        return HttpResult(0, None, error=f"request error: {exc}")


class Checker:
    """Collects PASS/FAIL rows for one bucket."""

    def __init__(self, name: str):
        self.name = name
        self.rows = []  # (label, passed, detail)

    def check(self, label: str, cond: bool, detail: str = "") -> bool:
        self.rows.append((label, bool(cond), detail))
        return bool(cond)

    def failed(self) -> bool:
        return any(not passed for _, passed, _ in self.rows)

    def print(self) -> None:
        print(f"\n=== {self.name} ===")
        for label, passed, detail in self.rows:
            mark = "PASS" if passed else "FAIL"
            suffix = f" — {detail}" if detail and not passed else ""
            print(f"  [{mark}] {label}{suffix}")


def _scope() -> dict:
    return {
        "tenant_id": TENANT_ID,
        "workspace_id": WORKSPACE_ID,
        "actor_user_id": USER_ID,
        "actor_role": "user",
    }


TENANT_ID = "fmtcheck_" + uuid.uuid4().hex[:12]
WORKSPACE_ID = "ws_fmt"
USER_ID = "u_fmt_alice"

# Track everything we write so cleanup can remove it even if an assertion fails midway.
TRACKED_PATHS: list[tuple[str, str]] = []  # (path, key-or-empty)
TRACKED_ENTRY_IDS: list[str] = []


def tracked_write(payload: dict) -> HttpResult:
    res = post("/v1/memory/write", payload)
    data = res.data if isinstance(res.data, dict) else {}
    path = data.get("path")
    entry_id = data.get("entry_id")
    if isinstance(path, str) and path:
        TRACKED_PATHS.append((path, str(payload.get("key") or "")))
    if isinstance(entry_id, str) and entry_id:
        TRACKED_ENTRY_IDS.append(entry_id)
    return res


def cleanup() -> None:
    print("\n=== CLEANUP ===")
    seen_paths = []
    for path, _ in TRACKED_PATHS:
        if path not in seen_paths:
            seen_paths.append(path)
    seen_ids = []
    for eid in TRACKED_ENTRY_IDS:
        if eid not in seen_ids:
            seen_ids.append(eid)

    for path in seen_paths:
        res = post(
            "/v1/memory/delete",
            {"tenant_id": TENANT_ID, "workspace_id": WORKSPACE_ID, "path": path},
        )
        status = "deleted" if res.ok else f"status={res.status} (ignored)"
        print(f"  delete path={path}: {status}")
    for eid in seen_ids:
        res = post(
            "/v1/memory/delete",
            {"tenant_id": TENANT_ID, "workspace_id": WORKSPACE_ID, "entry_id": eid},
        )
        status = "deleted" if res.ok else f"status={res.status} (ignored)"
        print(f"  delete entry_id={eid}: {status}")

    # Best-effort verification that preferences map for this user is empty.
    try:
        res = post(
            "/v1/memory/read",
            {
                **_scope(),
                "tier": "preferences",
                "user_id": USER_ID,
            },
        )
        if res.ok and isinstance(res.data, dict):
            remaining = res.data
            print(f"  preferences remaining for {USER_ID}: {remaining}")
        elif res.ok and res.data in (None, {}, []):
            print(f"  preferences remaining for {USER_ID}: {{}}")
        else:
            print(f"  preferences cleanup check status={res.status}")
    except Exception as exc:  # pragma: no cover - best effort
        print(f"  preferences cleanup check error (ignored): {exc}")


def _keys(obj) -> set:
    return set(obj.keys()) if isinstance(obj, dict) else set()


def _search(token: str, tiers=None, top_k: int = 20) -> HttpResult:
    payload = {**_scope(), "query": token, "top_k": top_k}
    if tiers:
        payload["tiers"] = tiers
    return post("/v1/memory/search", payload)


def _hit_for_token(res: HttpResult, token: str):
    """Find the hit whose canonical data text/summary/value carries the unique token."""
    if not res.ok or not isinstance(res.data, dict):
        return None
    hits = res.data.get("hits") or []
    for hit in hits:
        data = hit.get("data") or {}
        hay = json.dumps(data, ensure_ascii=False)
        if token in hay:
            return hit
    return None


def _fmt_repaired(hit) -> tuple:
    meta = hit.get("metadata") or {}
    return bool(meta.get("format_repaired", False)), meta.get("format_notes") or []


# ---------------------------------------------------------------------------
# Bucket A: clean canonical JSON
# ---------------------------------------------------------------------------
def bucket_a() -> Checker:
    c = Checker("Bucket A — clean canonical JSON (exact 11/15/15 keys, native types, format_repaired=False)")

    # ---- preferences ----
    r1 = tracked_write(
        {
            **_scope(),
            "tier": "preferences",
            "scope": "user",
            "user_id": USER_ID,
            "data": {"key": "output_language", "value": "zh-CN"},
        }
    )
    c.check("A1 preferences write output_language -> 2xx", r1.ok, f"status={r1.status} body={r1.body}")
    r2 = tracked_write(
        {
            **_scope(),
            "tier": "preferences",
            "scope": "user",
            "user_id": USER_ID,
            "data": {"key": "retry_limit", "value": 15},
        }
    )
    c.check("A2 preferences write retry_limit=15 -> 2xx", r2.ok, f"status={r2.status} body={r2.body}")
    r3 = tracked_write(
        {
            **_scope(),
            "tier": "preferences",
            "scope": "user",
            "user_id": USER_ID,
            "data": {"key": "code_str", "value": "123"},
        }
    )
    c.check("A3 preferences write code_str='123' -> 2xx", r3.ok, f"status={r3.status} body={r3.body}")

    # /read with key returns native value
    rd_lang = post(
        "/v1/memory/read",
        {**_scope(), "tier": "preferences", "user_id": USER_ID, "key": "output_language"},
    )
    c.check(
        "A4 /read preferences key=output_language -> native 'zh-CN'",
        rd_lang.ok and rd_lang.data == "zh-CN",
        f"status={rd_lang.status} data={rd_lang.data!r}",
    )
    rd_retry = post(
        "/v1/memory/read",
        {**_scope(), "tier": "preferences", "user_id": USER_ID, "key": "retry_limit"},
    )
    c.check(
        "A5 /read preferences key=retry_limit -> native int 15",
        rd_retry.ok and rd_retry.data == 15 and isinstance(rd_retry.data, int) and not isinstance(rd_retry.data, bool),
        f"status={rd_retry.status} data={rd_retry.data!r}",
    )
    rd_str = post(
        "/v1/memory/read",
        {**_scope(), "tier": "preferences", "user_id": USER_ID, "key": "code_str"},
    )
    c.check(
        "A6 /read preferences key=code_str -> string '123' (not parsed to int)",
        rd_str.ok and rd_str.data == "123" and isinstance(rd_str.data, str),
        f"status={rd_str.status} data={rd_str.data!r}",
    )
    rd_map = post("/v1/memory/read", {**_scope(), "tier": "preferences", "user_id": USER_ID})
    m = rd_map.data if isinstance(rd_map.data, dict) else {}
    c.check(
        "A7 /read preferences (no key) -> map with native values",
        rd_map.ok and m.get("output_language") == "zh-CN" and m.get("retry_limit") == 15 and m.get("code_str") == "123",
        f"status={rd_map.status} data={m!r}",
    )

    # /search preferences hit data keys and formats
    token_lang = f"output_language zh-CN {uuid.uuid4().hex[:8]}"
    # preferences are indexed as "key: value"; search for the key name.
    sr_pref = _search("output_language", tiers=["preferences"])
    pref_hit = None
    if sr_pref.ok and isinstance(sr_pref.data, dict):
        for hit in sr_pref.data.get("hits") or []:
            d = hit.get("data") or {}
            if d.get("key") == "output_language":
                pref_hit = hit
                break
    if pref_hit is not None:
        d = pref_hit.get("data") or {}
        c.check("A8 preferences search hit.data has exact 11 keys", _keys(d) == PREFERENCE_KEYS, f"keys={sorted(_keys(d))}")
        c.check(
            "A9 preferences search hit data preserved native types",
            d.get("value") == "zh-CN" and d.get("type") == "string",
            f"data={d!r}",
        )
        rep, notes = _fmt_repaired(pref_hit)
        c.check("A10 preferences search hit format_repaired == False", rep is False, f"repaired={rep} notes={notes}")
    else:
        c.check("A8 preferences search hit for output_language found", False, f"status={sr_pref.status} data={sr_pref.data!r}")
    _ = token_lang

    # ---- semantic ----
    semantic_text = "灰度发布高峰期流量上限为 15%"
    r_sem = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": semantic_text,
            "data": {
                "text": semantic_text,
                "category": "constraint",
                "tags": ["release"],
                "importance": 0.8,
                "source": "distill",
                "occurred_at": "2027-01-01T23:40:00Z",
                "relationship": {
                    "subject": "billing-service",
                    "relation": "depends_on",
                    "object": "auth-gateway",
                },
            },
        }
    )
    c.check("A11 semantic canonical write -> 2xx", r_sem.ok, f"status={r_sem.status} body={r_sem.body}")
    sem_token = f"{semantic_text} {uuid.uuid4().hex[:8]}"
    # Write a second uniquely-tokenized semantic so search can find it deterministically.
    sem_unique_text = f"灰度发布高峰期流量上限为 15% {sem_token}"
    r_sem2 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": sem_unique_text,
            "data": {
                "text": sem_unique_text,
                "category": "constraint",
                "tags": ["release"],
                "importance": 0.8,
                "source": "distill",
                "occurred_at": "2027-01-01T23:40:00Z",
                "relationship": {
                    "subject": "billing-service",
                    "relation": "depends_on",
                    "object": "auth-gateway",
                },
            },
        }
    )
    c.check("A12 semantic unique-token write -> 2xx", r_sem2.ok, f"status={r_sem2.status} body={r_sem2.body}")
    sr_sem = _search("流量上限", tiers=["semantic"])
    sem_hit = None
    if sr_sem.ok and isinstance(sr_sem.data, dict):
        for hit in sr_sem.data.get("hits") or []:
            d = hit.get("data") or {}
            if (d.get("text") or "") == sem_unique_text or sem_token in json.dumps(d, ensure_ascii=False):
                sem_hit = hit
                break
        if sem_hit is None:
            # Fall back to any hit whose data.text starts with the shared prefix.
            for hit in sr_sem.data.get("hits") or []:
                d = hit.get("data") or {}
                if (d.get("text") or "").startswith(semantic_text):
                    sem_hit = hit
                    break
    if sem_hit is not None:
        d = sem_hit.get("data") or {}
        c.check("A13 semantic search hit.data has exact 15 keys", _keys(d) == SEMANTIC_KEYS, f"keys={sorted(_keys(d))}")
        c.check(
            "A14 semantic search hit data values preserved",
            (d.get("text") or "").startswith(semantic_text)
            and d.get("category") == "constraint"
            and d.get("tags") == ["release"]
            and d.get("importance") == 0.8
            and d.get("source") == "distill"
            and d.get("occurred_at") == "2027-01-01T23:40:00Z"
            and d.get("relationship")
            == {"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"}
            and d.get("valid_from") is None
            and d.get("valid_until") is None
            and d.get("supersedes") == [],
            f"data={d!r}",
        )
        rep, notes = _fmt_repaired(sem_hit)
        c.check("A15 semantic search hit format_repaired == False", rep is False, f"repaired={rep} notes={notes}")
    else:
        c.check("A13 semantic search hit found", False, f"status={sr_sem.status} data={sr_sem.data!r}")

    # /retrieve search query returns canonical hit data
    ret = post(
        "/v1/memory/retrieve",
        {
            **_scope(),
            "queries": [
                {
                    "name": "s1",
                    "kind": "search",
                    "query": "流量上限",
                    "tiers": ["semantic"],
                    "top_k": 5,
                }
            ],
        },
    )
    ret_ok = False
    ret_detail = f"status={ret.status} data={ret.data!r}"
    if ret.ok and isinstance(ret.data, dict):
        results = ret.data.get("results") or []
        if results:
            r0 = results[0]
            hits = ((r0.get("data") or {}).get("hits")) or []
            for hit in hits:
                d = hit.get("data") or {}
                if (d.get("text") or "").startswith(semantic_text):
                    ret_ok = _keys(d) == SEMANTIC_KEYS
                    ret_detail = f"keys={sorted(_keys(d))}"
                    break
    c.check("A16 /retrieve search query results[0].data.hits[].data canonical 15 keys", ret_ok, ret_detail)

    # /read semantic -> 422
    rd_sem = post("/v1/memory/read", {**_scope(), "tier": "semantic", "user_id": USER_ID})
    detail = json.dumps(rd_sem.body, ensure_ascii=False) if rd_sem.body is not None else ""
    c.check(
        "A17 /read tier=semantic -> HTTP 422 semantic memories are read through search",
        rd_sem.status == 422 and "semantic memories are read through search" in detail,
        f"status={rd_sem.status} body={detail[:200]}",
    )

    # ---- stm ----
    conv = "conv_fmt_a_" + uuid.uuid4().hex[:8]
    stm_summary = "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。"
    r_stm = tracked_write(
        {
            **_scope(),
            "tier": "stm",
            "scope": "conversation",
            "conversation_id": conv,
            "user_id": USER_ID,
            "data": {
                "summary": stm_summary,
                "covers_from_turn": 1,
                "covers_to_turn": 10,
                "round_id": "10",
                "key_points": ["上限 15%"],
            },
        }
    )
    c.check("A18 stm canonical write -> 2xx", r_stm.ok, f"status={r_stm.status} body={r_stm.body}")
    rd_stm = post(
        "/v1/memory/read",
        {**_scope(), "tier": "stm", "conversation_id": conv, "user_id": USER_ID},
    )
    stm_items = rd_stm.data if isinstance(rd_stm.data, list) else []
    if stm_items:
        it = stm_items[-1]
        c.check("A19 /read stm items have exact 15 keys", _keys(it) == STM_KEYS, f"keys={sorted(_keys(it))}")
        c.check(
            "A20 /read stm summary == content and fields preserved",
            it.get("summary") == stm_summary
            and it.get("content") == stm_summary
            and it.get("covers_from_turn") == 1
            and it.get("covers_to_turn") == 10
            and it.get("round_id") == "10"
            and it.get("conversation_id") == conv
            and it.get("key_points") == ["上限 15%"],
            f"item={it!r}",
        )
    else:
        c.check("A19 /read stm returns items", False, f"status={rd_stm.status} data={rd_stm.data!r}")

    # Legacy plain content stm write normalizes into canonical fields
    conv_legacy = "conv_fmt_legacy_" + uuid.uuid4().hex[:8]
    legacy_summary = "旧格式纯文本 STM 摘要，不带 data 对象。"
    r_stm_legacy = tracked_write(
        {
            **_scope(),
            "tier": "stm",
            "scope": "conversation",
            "conversation_id": conv_legacy,
            "user_id": USER_ID,
            "content": legacy_summary,
        }
    )
    c.check("A21 legacy plain-content stm write -> 2xx", r_stm_legacy.ok, f"status={r_stm_legacy.status} body={r_stm_legacy.body}")
    rd_stm_legacy = post(
        "/v1/memory/read",
        {**_scope(), "tier": "stm", "conversation_id": conv_legacy, "user_id": USER_ID},
    )
    legacy_items = rd_stm_legacy.data if isinstance(rd_stm_legacy.data, list) else []
    if legacy_items:
        it = legacy_items[-1]
        c.check(
            "A22 legacy stm /read item canonical 15 keys, summary == content == plain text",
            _keys(it) == STM_KEYS and it.get("summary") == legacy_summary and it.get("content") == legacy_summary,
            f"item={it!r}",
        )
    else:
        c.check("A22 legacy stm /read returns items", False, f"status={rd_stm_legacy.status} data={rd_stm_legacy.data!r}")

    # Legacy plain-content semantic write
    legacy_sem_text = f"旧格式语义文本：备份保留 35 天。{uuid.uuid4().hex[:8]}"
    r_sem_legacy = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": legacy_sem_text,
            "metadata": {"user_id": USER_ID},
        }
    )
    c.check("A23 legacy plain semantic write -> 2xx", r_sem_legacy.ok, f"status={r_sem_legacy.status} body={r_sem_legacy.body}")
    sr_legacy = _search("备份保留", tiers=["semantic"])
    legacy_hit = _hit_for_token(sr_legacy, legacy_sem_text) if sr_legacy.ok else None
    if legacy_hit is not None:
        d = legacy_hit.get("data") or {}
        c.check(
            "A24 legacy semantic search hit canonical 15 keys, text preserved",
            _keys(d) == SEMANTIC_KEYS
            and d.get("text") == legacy_sem_text
            and d.get("category") == "fact"
            and d.get("importance") == 0.7
            and d.get("source") == "api"
            and d.get("relationship") is None,
            f"data={d!r}",
        )
    else:
        c.check("A24 legacy semantic search hit found", False, f"status={sr_legacy.status} data={sr_legacy.data!r}")

    return c


# ---------------------------------------------------------------------------
# Bucket B: messy LLM-shaped format cases
# ---------------------------------------------------------------------------
def bucket_b() -> Checker:
    c = Checker("Bucket B — messy LLM format (salvaged to canonical data, format_repaired=True)")

    tag = uuid.uuid4().hex[:8]

    # 1a. data as plain string for semantic
    text1 = f"备份保留35天 {tag}"
    r1 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": "",
            "data": text1,
            "metadata": {"user_id": USER_ID},
        }
    )
    c.check("B1a semantic write with data as plain string -> 2xx", r1.ok, f"status={r1.status} body={r1.body}")
    sr1 = _search(tag, tiers=["semantic"])
    hit1 = _hit_for_token(sr1, text1) if sr1.ok else None
    if hit1 is not None:
        d = hit1.get("data") or {}
        rep, notes = _fmt_repaired(hit1)
        c.check(
            "B1b semantic data string -> data.text == original string, canonical 15 keys",
            _keys(d) == SEMANTIC_KEYS and d.get("text") == text1,
            f"data={d!r}",
        )
        c.check(
            "B1c semantic data string -> format_repaired == True with notes",
            rep is True and len(notes) >= 1,
            f"repaired={rep} notes={notes}",
        )
    else:
        c.check("B1b semantic data string search hit found", False, f"status={sr1.status} data={sr1.data!r}")

    # 1b. data as plain string for stm
    conv_b = "conv_fmt_b_" + tag
    text1_stm = f"今晚灰度只动 2 台机器 {tag}"
    r1_stm = tracked_write(
        {
            **_scope(),
            "tier": "stm",
            "scope": "conversation",
            "conversation_id": conv_b,
            "user_id": USER_ID,
            "content": "",
            "data": text1_stm,
            "metadata": {"user_id": USER_ID},
        }
    )
    c.check("B1d stm write with data as plain string -> 2xx", r1_stm.ok, f"status={r1_stm.status} body={r1_stm.body}")
    rd_b = post(
        "/v1/memory/read",
        {**_scope(), "tier": "stm", "conversation_id": conv_b, "user_id": USER_ID},
    )
    items_b = rd_b.data if isinstance(rd_b.data, list) else []
    if items_b:
        it = items_b[-1]
        c.check(
            "B1e stm data string -> summary == content == original string, canonical 15 keys",
            _keys(it) == STM_KEYS and it.get("summary") == text1_stm and it.get("content") == text1_stm,
            f"item={it!r}",
        )
    else:
        c.check("B1e stm data string /read returns items", False, f"status={rd_b.status} data={rd_b.data!r}")
    sr1_stm = _search(tag, tiers=["stm"])
    hit1_stm = _hit_for_token(sr1_stm, text1_stm) if sr1_stm.ok else None
    if hit1_stm is not None:
        rep, notes = _fmt_repaired(hit1_stm)
        c.check(
            "B1f stm data string search hit -> format_repaired == True, canonical 15 keys",
            rep is True
            and len(notes) >= 1
            and _keys(hit1_stm.get("data") or {}) == STM_KEYS
            and (hit1_stm.get("data") or {}).get("summary") == text1_stm,
            f"repaired={rep} notes={notes} data={hit1_stm.get('data')!r}",
        )
    else:
        c.check("B1f stm data string search hit found", False, f"status={sr1_stm.status} data={sr1_stm.data!r}")

    # 2. occurred_at: "昨晚十一点" -> null
    text2 = f"灰度窗口定在凌晨 {tag}"
    r2 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text2,
            "data": {
                "text": text2,
                "occurred_at": "昨晚十一点",
                "category": "fact",
                "tags": [],
                "importance": 0.8,
                "source": "distill",
            },
        }
    )
    c.check("B2a occurrence_at garbage write -> 2xx", r2.ok, f"status={r2.status} body={r2.body}")
    sr2 = _search(tag, tiers=["semantic"])
    hit2 = _hit_for_token(sr2, text2) if sr2.ok else None
    if hit2 is not None:
        d = hit2.get("data") or {}
        rep, notes = _fmt_repaired(hit2)
        c.check(
            "B2b occurred_at '昨晚十一点' -> null, text preserved, format_repaired True",
            d.get("occurred_at") is None and d.get("text") == text2 and rep is True and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B2b occurred_at garbage search hit found", False, f"status={sr2.status} data={sr2.data!r}")

    # 3. tags: "release, canary" -> ["release", "canary"]
    text3 = f"灰度默认开关已打开 {tag}"
    r3 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text3,
            "data": {
                "text": text3,
                "tags": "release, canary",
                "category": "fact",
                "importance": 0.8,
                "source": "distill",
            },
        }
    )
    c.check("B3a tags string write -> 2xx", r3.ok, f"status={r3.status} body={r3.body}")
    hit3 = _hit_for_token(_search(tag, tiers=["semantic"]), text3)
    if hit3 is not None:
        d = hit3.get("data") or {}
        rep, notes = _fmt_repaired(hit3)
        c.check(
            "B3b tags 'release, canary' -> ['release','canary'], format_repaired True",
            d.get("tags") == ["release", "canary"] and rep is True and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B3b tags string search hit found", False, "no hit")

    # 4. category: "some_weird_label" -> "fact"
    text4 = f"服务健康检查间隔 30 秒 {tag}"
    r4 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text4,
            "data": {
                "text": text4,
                "category": "some_weird_label",
                "tags": [],
                "importance": 0.8,
                "source": "distill",
            },
        }
    )
    c.check("B4a weird category write -> 2xx", r4.ok, f"status={r4.status} body={r4.body}")
    hit4 = _hit_for_token(_search(tag, tiers=["semantic"]), text4)
    if hit4 is not None:
        d = hit4.get("data") or {}
        rep, notes = _fmt_repaired(hit4)
        c.check(
            "B4b category 'some_weird_label' -> 'fact', format_repaired True",
            d.get("category") == "fact" and rep is True and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B4b weird category search hit found", False, "no hit")

    # 5. importance: 3.5 -> 1.0 and "0.8" -> 0.8
    text5a = f"灰度发布需要两人复核 {tag}"
    r5a = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text5a,
            "data": {
                "text": text5a,
                "category": "constraint",
                "tags": [],
                "importance": 3.5,
                "source": "distill",
            },
        }
    )
    c.check("B5a importance 3.5 write -> 2xx", r5a.ok, f"status={r5a.status} body={r5a.body}")
    hit5a = _hit_for_token(_search(tag, tiers=["semantic"]), text5a)
    if hit5a is not None:
        d = hit5a.get("data") or {}
        rep, notes = _fmt_repaired(hit5a)
        c.check(
            "B5b importance 3.5 clamped to 1.0, format_repaired True",
            d.get("importance") == 1.0 and isinstance(d.get("importance"), (int, float)) and rep is True and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B5b importance 3.5 search hit found", False, "no hit")

    text5b = f"灰度发布前先做预检 {tag}"
    r5b = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text5b,
            "data": {
                "text": text5b,
                "category": "constraint",
                "tags": [],
                "importance": "0.8",
                "source": "distill",
            },
        }
    )
    c.check("B5c importance '0.8' string write -> 2xx", r5b.ok, f"status={r5b.status} body={r5b.body}")
    hit5b = _hit_for_token(_search(tag, tiers=["semantic"]), text5b)
    if hit5b is not None:
        d = hit5b.get("data") or {}
        rep, _notes = _fmt_repaired(hit5b)
        c.check(
            "B5d importance '0.8' -> numeric 0.8 (format_repaired may be True)",
            d.get("importance") == 0.8 and isinstance(d.get("importance"), (int, float)),
            f"data={d!r} repaired={rep}",
        )
    else:
        c.check("B5d importance '0.8' search hit found", False, "no hit")

    # 6. relationship missing relation
    text6 = f"计费服务依赖鉴权网关 {tag}"
    r6 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text6,
            "data": {
                "text": text6,
                "category": "fact",
                "tags": [],
                "importance": 0.8,
                "source": "distill",
                "relationship": {"subject": "billing-service", "object": "auth-gateway"},
            },
        }
    )
    c.check("B6a relationship missing relation write -> 2xx", r6.ok, f"status={r6.status} body={r6.body}")
    hit6 = _hit_for_token(_search(tag, tiers=["semantic"]), text6)
    if hit6 is not None:
        d = hit6.get("data") or {}
        rep, notes = _fmt_repaired(hit6)
        c.check(
            "B6b relationship missing relation -> relation 'related_to', format_repaired True",
            d.get("relationship")
            == {"subject": "billing-service", "relation": "related_to", "object": "auth-gateway"}
            and rep is True
            and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B6b relationship missing relation search hit found", False, "no hit")

    # 7. relationship as string -> null
    text7 = f"缓存集群位于华东一区 {tag}"
    r7 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text7,
            "data": {
                "text": text7,
                "category": "fact",
                "tags": [],
                "importance": 0.8,
                "source": "distill",
                "relationship": "not-an-object",
            },
        }
    )
    c.check("B7a relationship string write -> 2xx", r7.ok, f"status={r7.status} body={r7.body}")
    hit7 = _hit_for_token(_search(tag, tiers=["semantic"]), text7)
    if hit7 is not None:
        d = hit7.get("data") or {}
        rep, notes = _fmt_repaired(hit7)
        c.check(
            "B7b relationship 'not-an-object' -> null, format_repaired True",
            d.get("relationship") is None and rep is True and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B7b relationship string search hit found", False, "no hit")

    # 8. valid_from after valid_until -> both null
    text8 = f"临时限流策略只生效到月底 {tag}"
    r8 = tracked_write(
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": text8,
            "data": {
                "text": text8,
                "category": "constraint",
                "tags": [],
                "importance": 0.8,
                "source": "distill",
                "valid_from": "2027-02-01T00:00:00Z",
                "valid_until": "2027-01-01T00:00:00Z",
            },
        }
    )
    c.check("B8a inverted valid window write -> 2xx", r8.ok, f"status={r8.status} body={r8.body}")
    hit8 = _hit_for_token(_search(tag, tiers=["semantic"]), text8)
    if hit8 is not None:
        d = hit8.get("data") or {}
        rep, notes = _fmt_repaired(hit8)
        c.check(
            "B8b valid_from >= valid_until -> both null, text preserved, format_repaired True",
            d.get("valid_from") is None and d.get("valid_until") is None and d.get("text") == text8 and rep is True and len(notes) >= 1,
            f"data={d!r} repaired={rep} notes={notes}",
        )
    else:
        c.check("B8b inverted valid window search hit found", False, "no hit")

    # /context surfaces salvaged semantic text
    ctx = post(
        "/v1/memory/context",
        {
            **_scope(),
            "query": text1,
            "conversation_id": conv_b,
            "user_id": USER_ID,
            "include_semantic": True,
            "include_stm": True,
            "stm_last_k": 10,
            "top_k": 10,
            "exclude_recent_turns": 0,
        },
    )
    ctx_content = ""
    if ctx.ok and isinstance(ctx.data, dict):
        ctx_content = ctx.data.get("content") or ""
    c.check(
        "B9 /context -> 2xx and content contains salvaged text '备份保留35天'",
        ctx.ok and "备份保留35天" in ctx_content,
        f"status={ctx.status} content={ctx_content[:300]!r}",
    )

    return c


# ---------------------------------------------------------------------------
# Bucket C: hard rejections -> 422, zero persisted
# ---------------------------------------------------------------------------
def bucket_c() -> Checker:
    c = Checker("Bucket C — hard rejections (HTTP 422, zero entries persisted)")
    marker = "zzfmt_reject_" + uuid.uuid4().hex[:10]

    r_wm = post(
        "/v1/memory/write",
        {
            **_scope(),
            "tier": "wm",
            "scope": "user",
            "content": f"{marker} wm",
            "task_id": "t",
            "user_id": USER_ID,
            "metadata": {"user_id": USER_ID},
        },
    )
    c.check("C1 write tier=wm -> 422", r_wm.status == 422, f"status={r_wm.status} body={r_wm.body}")

    r_graph = post(
        "/v1/memory/write",
        {
            **_scope(),
            "tier": "graph",
            "scope": "project",
            "content": f"{marker} graph",
            "subject": "a",
            "relation": "b",
            "obj": "c",
            "metadata": {},
        },
    )
    c.check("C2 write tier=graph -> 422", r_graph.status == 422, f"status={r_graph.status} body={r_graph.body}")

    r_target = post(
        "/v1/memory/write",
        {
            **_scope(),
            "tier": "stm",
            "scope": "conversation",
            "target": "wm",
            "content": f"{marker} target wm",
            "conversation_id": "conv_target_wm",
            "user_id": USER_ID,
            "metadata": {"user_id": USER_ID},
        },
    )
    c.check("C3 write tier=stm target=wm -> 422", r_target.status == 422, f"status={r_target.status} body={r_target.body}")

    r_search = post(
        "/v1/memory/search",
        {**_scope(), "query": marker, "top_k": 5, "tiers": ["wm"]},
    )
    c.check("C4 search tiers=['wm'] -> 422", r_search.status == 422, f"status={r_search.status} body={r_search.body}")

    r_read = post("/v1/memory/read", {**_scope(), "tier": "graph", "user_id": USER_ID})
    c.check("C5 read tier=graph -> 422", r_read.status == 422, f"status={r_read.status} body={r_read.body}")

    r_blank_sem = post(
        "/v1/memory/write",
        {
            **_scope(),
            "tier": "semantic",
            "scope": "project",
            "content": "",
            "data": None,
            "metadata": {},
        },
    )
    c.check(
        "C6 semantic write content='' data=null metadata={} -> 422",
        r_blank_sem.status == 422,
        f"status={r_blank_sem.status} body={r_blank_sem.body}",
    )

    r_blank_stm = post(
        "/v1/memory/write",
        {
            **_scope(),
            "tier": "stm",
            "scope": "conversation",
            "conversation_id": "conv_blank_stm",
            "content": "",
            "data": None,
            "metadata": {},
        },
    )
    c.check(
        "C7 stm write conversation_id set, content='' data=null no stm_summary -> 422",
        r_blank_stm.status == 422,
        f"status={r_blank_stm.status} body={r_blank_stm.body}",
    )

    r_pref_nokey = post(
        "/v1/memory/write",
        {
            **_scope(),
            "tier": "preferences",
            "scope": "user",
            "user_id": USER_ID,
            "content": f"{marker} pref",
            "metadata": {"user_id": USER_ID},
        },
    )
    c.check(
        "C8 preferences write without any key -> 422",
        r_pref_nokey.status == 422,
        f"status={r_pref_nokey.status} body={r_pref_nokey.body}",
    )

    # Zero garbage entries persisted: search for the marker across all canonical tiers.
    sr = _search(marker, tiers=["preferences", "semantic", "stm"])
    hits = []
    if sr.ok and isinstance(sr.data, dict):
        hits = sr.data.get("hits") or []
    elif sr.ok and isinstance(sr.data, list):
        hits = sr.data
    # Note: hybrid vector backends return nearest-neighbor hits even for an unseen token;
    # the invariant is that NONE of the rejected marker strings were persisted in any hit.
    leaked = [h for h in hits if marker in json.dumps(h, ensure_ascii=False)]
    c.check(
        "C9 rejected bodies left zero persisted entries containing marker",
        sr.ok and len(leaked) == 0,
        f"status={sr.status} leaked={len(leaked)}",
    )

    # Also verify blank-stm conversation has no items.
    rd_blank = post(
        "/v1/memory/read",
        {**_scope(), "tier": "stm", "conversation_id": "conv_blank_stm", "user_id": USER_ID},
    )
    blank_items = rd_blank.data if isinstance(rd_blank.data, list) else []
    c.check(
        "C10 rejected blank stm conversation has zero /read items",
        rd_blank.ok and len(blank_items) == 0,
        f"status={rd_blank.status} items={blank_items!r}",
    )

    return c


def preflight() -> bool:
    """Quick reachability/health check."""
    try:
        req = urllib.request.Request(BASE_URL + "/health", method="GET")
        with urllib.request.urlopen(req, timeout=10) as resp:
            return 200 <= resp.status < 300
    except Exception:
        # /health may require auth or not exist; fall back to a benign POST probe.
        res = post("/v1/memory/search", {**_scope(), "query": "ping", "top_k": 1})
        return res.status != 0


def main() -> int:
    print(f"AMF memory format validation against {BASE_URL}")
    print(f"tenant_id={TENANT_ID} workspace_id={WORKSPACE_ID} user_id={USER_ID}")
    print(f"service key configured: {'yes' if SERVICE_KEY else 'no'}")

    if not preflight():
        print(f"ERROR: cannot reach AMF service at {BASE_URL} (connection error)")
        return 2

    checkers: list[Checker] = []
    try:
        checkers.append(bucket_a())
        checkers.append(bucket_b())
        checkers.append(bucket_c())
    except Exception as exc:  # pragma: no cover - unexpected script error
        print(f"ERROR during validation: {exc!r}")
        # Give a partial summary for whatever checkers exist.
        for c in checkers:
            c.print()
        return 1
    finally:
        try:
            cleanup()
        except Exception as exc:  # pragma: no cover - best effort
            print(f"cleanup error (ignored): {exc!r}")

    total_pass = 0
    total_fail = 0
    for c in checkers:
        c.print()
        for _, passed, _ in c.rows:
            if passed:
                total_pass += 1
            else:
                total_fail += 1

    print("\n=== SUMMARY ===")
    for c in checkers:
        passed = sum(1 for _, p, _ in c.rows if p)
        failed = sum(1 for _, p, _ in c.rows if not p)
        status = "PASS" if failed == 0 and passed > 0 else "FAIL"
        print(f"  [{status}] {c.name}: {passed} passed, {failed} failed")
    print(f"\nTOTAL: {total_pass} passed, {total_fail} failed")
    return 0 if total_fail == 0 else 1


if __name__ == "__main__":
    sys.exit(main())

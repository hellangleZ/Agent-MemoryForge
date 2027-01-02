# API Reference

## Rust service and gateway

The Rust service adds the following authenticated `POST /v1/memory/` operations. See [agent use, authority and examples](AGENT_EVIDENCE.zh-CN.md). Legacy FastAPI sections below describe the original interface.

| Operation | Request and result |
|---|---|
| `context`, `build_context` | `query`, `source=auto\|memory\|documents\|both`, `budget_ms`, `require_documents`, `preview` and `record_query`. Get `trace_id`, `route`, `memory_state`, `document_state`, `selections` and `truncated`. Use `messages` for budgeted memory and `documents.items` for separate evidence |
| `capabilities`, `demo` | Scoped deployment capabilities or a disposable offline example |
| `traces`, `receipt` | List calls for the current identity. Report `trace_id` and the `sent_entry_ids` actually sent to the model. Previews cannot be acknowledged |
| `passage` | `trace_id` and zero-based `index` recheck the calling user's original passage. Changed or deleted references are unavailable |
| `write`, `list` | Optional `idempotency_key`, `source_event_id`, `derived_from`, `fact_key`, `expected_entry_id` or `expected_revision_id`. Conflicting retries and stale edits return 409. List by `entry_id`, `tier`, `lifecycle`, `limit` and `offset` |
| `observe`, `observations`, `review` | Submit a selected statement with `author=user`, `consent=true` and `event_id`. Inspect by `job_id`. Approve or dismiss, explicitly confirming project sharing |
| `forget`, `maintenance` | Preview by `entry_id`, then supply the returned `plan` and `confirm=true`. Inspect pending cleanup and retry by `job_id` with confirmation |
| `graph/schema`, `graph/publish`, `graph/retract` | Admin or trusted service only. Map a live project relationship using `entry_id`, `schema_revision`, `subject_type`, `relation` and `object_type`. Preflight by default. `confirm_tenant_share=true` authorizes publication to a broader scope |


This document describes the HTTP APIs exposed by:

- Memory Service (`agent_memory_service/`)
- Product Gateway (`agent_runtime/product/`)

For local startup instructions, see `docs/RUST_DEPLOYMENT.md`.

---

## Memory Service API (FastAPI)

Base URL (local): `http://127.0.0.1:8001`

Production posture:

- Keep the Memory Service on an internal network.
- Let the Product Gateway or trusted SDK clients call it.
- `AGENT_MEMORY_SERVICE_API_KEY` or `MEMORY_SERVICE_API_KEY` is required by
  default. Callers must send `x-agent-memory-service-key: <value>`.
- Local unauthenticated development requires the explicit escape hatch
  `AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV=1`.

### `GET /health`

Returns:

```json
{"status":"healthy","message":"Memory service is running"}
```

### Memory tiers and canonical `data` schemas

Agent-MemoryForge supports **exactly three memory tiers: `preferences`, `semantic`, `stm`**.

| Tier | Access scope | Purpose | Canonical `data` key count |
| --- | --- | --- | --- |
| `preferences` | Actor-private (owner `user_id`; privileged roles `admin`/`owner`/`system`/`service` may access others) | Durable user preferences; upsert by `(user_id, key)`; value is any native JSON value | **11** |
| `semantic` | Workspace-shared (`(tenant_id, workspace_id)`) | Facts / decisions / constraints / contracts; optional inline `relationship` | **15** |
| `stm` | Actor-private (owner `user_id`) | Short-term conversation **summary chunks** (`covers_from_turn`..`covers_to_turn`), chronological oldest → newest | **15** |

> **Removed tiers (breaking change):** the legacy `wm` (working memory) and `graph`
> (`kg_relations` text-triple memory lane) tiers are **removed** from code, storage,
> context lanes, stats keys, and docs. The only supported tier values are
> `preferences`, `semantic`, `stm`.
>
> - `POST /v1/memory/write` with `tier: "wm"` or `"graph"` (or `target: "wm"` / `"graph"`),
>   `POST /v1/memory/read` with `tier: "wm"` or `"graph"`, and `POST /v1/memory/search`
>   with explicit `tiers` containing `"wm"` or `"graph"` all return **HTTP 422** with
>   `"Unsupported tier: wm"` / `"Unsupported tier: graph"`. They are **never** silently
>   stored into `stm` or `semantic`.
> - `task_id` is still accepted on request bodies for JSON deserialization backward
>   compatibility (it never triggers a 422 `unknown field`), but it is only an optional
>   metadata tag — it is never routed to a `wm` tier.
> - Legacy pre-existing `wm/` or `graph/` files on disk (or rows in an older upstream
>   `byrag-mem`) never appear in `/read`, `/search`, `/retrieve`, `/context`, `/get`,
>   or `/stats`.
> - `stats` response `data` now reports `preferences`, `semantic`, `stm`, `ltm`
>   (`preferences + semantic`), `entries` (total canonical entries), and `file_first`
>   (index/file metadata). The keys `wm`, `knowledge_graph`, and `graph_enabled` are gone.
>
> **What replaced them:**
>
> - **Task state / step-mode / SOP / plan progress** belongs to **skills / agent runtime
>   session state and checkpointers**, not to a memory tier. In AMF's own built-in Agent
>   runtime, step-mode state lives in conversation session metadata, and `amf-task-graph`
>   task artifacts/snapshots persist to local task-run JSON files instead of memory —
>   never polluting `semantic` recall.
> - **Entity-to-entity relationships** now live **inside each `semantic` or `stm` record**
>   through the optional nullable `relationship` field
>   `{"subject", "relation", "object"}` (see [relationship field](#relationship-field)),
>   not as a separate `graph` memory tier. They are queryable with the `entity` and
>   `relation` filters on `/v1/memory/search`.
> - **Not removed:** BY_RAG's *document* Neo4j knowledge graph (the knowledge graph over
>   ingested documents used by BY_RAG `/api/retrieve` `graph_context`) is a separate
>   document-QA product capability. AMF's optional `AGENT_MEMORY_BYRAG_DOCS_*` document
>   fanout is independent of memory tiers and remains unchanged.

#### Input is flexible, output `data` is strict

`WriteRequest` accepts an optional top-level `data` JSON value (also accepted under the
alias `"json"`, i.e. `{"json": {...}}` is treated the same as `{"data": {...}}`).

- **Input** is forgiving: plain `content`, a `data` string, a partial `data` object,
  `metadata` fields, legacy top-level fields, synonyms, unparseable timestamps, etc. are
  salvaged into the canonical shape (see
  [Tolerant field-level salvage vs hard 422](#tolerant-field-level-salvage-vs-hard-422)).
- **Output `data` is strict and fixed-field**: every key listed below is always present,
  nullable keys are emitted as `null` (never omitted), and no ad-hoc keys appear inside
  `data`. `superseded_by` lives in `metadata` **only**, never inside `data`.
- `data` is identical whether serviced by `profile=simple` (local file-first) or
  `profile=byrag` (`byrag-mem`).

#### 1. `preferences` — `data` / search `hits[].data` has EXACTLY 11 keys

`key`, `value`, `type`, `user_id`, `valid_from`, `valid_until`, `recorded_at`, `created_at`, `updated_at`, `expires_at`, `entry_id`

```json
{
  "key": "output_language",
  "value": "zh-CN",
  "type": "string",
  "user_id": "alice",
  "valid_from": null,
  "valid_until": null,
  "recorded_at": "2027-01-02T10:00:00Z",
  "created_at": "2027-01-02T09:00:00Z",
  "updated_at": "2027-01-02T10:00:00Z",
  "expires_at": null,
  "entry_id": "9f1c..."
}
```

- `value` is **any native JSON value**: `"123"` stays the string `"123"`, `15` stays the
  number `15`, `true` stays a boolean, objects and arrays are preserved — there is never
  lossy string-to-number parsing. `type` is derived from `value`'s JSON type:
  `string | number | boolean | array | object | null`.
- Preferences are upserted by `(user_id, key)` (normalized key). An overwrite preserves
  the first-created `created_at` and sets `recorded_at = updated_at = now`
  (`YYYY-MM-DDTHH:MM:SSZ`).

#### 2. `semantic` — `data` has EXACTLY 15 keys

`text`, `category`, `tags`, `importance`, `source`, `user_id`, `occurred_at`, `valid_from`, `valid_until`, `recorded_at`, `created_at`, `expires_at`, `supersedes`, `relationship`, `entry_id`

```json
{
  "text": "灰度发布高峰期流量上限为 15%",
  "category": "constraint",
  "tags": ["release"],
  "importance": 0.8,
  "source": "distill",
  "user_id": "alice",
  "occurred_at": "2027-01-01T23:40:00Z",
  "valid_from": null,
  "valid_until": null,
  "recorded_at": "2027-01-02T08:00:00Z",
  "created_at": "2027-01-02T08:00:00Z",
  "expires_at": null,
  "supersedes": [],
  "relationship": {"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"},
  "entry_id": "a41e..."
}
```

- `category` canonical values: `fact | decision | constraint | contract` (default `"fact"`).
  Legacy synonyms are normalized on write: `rule`/`rules` → `constraint`,
  `interface`/`schema` → `contract`, `choice` → `decision`; unknown/non-string → `"fact"`.
- `tags`: array of strings (max 20).
- `importance`: number `0.0..=1.0` (default `0.7`; clamped on write).
- `source`: string (default `"api"`; the distill worker passes `"distill"`).
- `user_id`: provenance user id string (`""` when not supplied; `semantic` is workspace-shared regardless of `user_id`).
- `relationship`: `null` or `{subject, relation, object}` (see below).
- `supersedes`: array of `entry_id` strings that this entry declared it replaces (the
  entry ids from the request that were actually found).

#### 3. `stm` — `data` AND `/read` `stm` items have EXACTLY 15 keys

`summary`, `content`, `covers_from_turn`, `covers_to_turn`, `round_id`, `conversation_id`, `key_points`, `occurred_at`, `occurred_from`, `occurred_to`, `recorded_at`, `created_at`, `expires_at`, `relationship`, `entry_id`

```json
{
  "summary": "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。",
  "content": "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。",
  "covers_from_turn": 1,
  "covers_to_turn": 10,
  "round_id": "10",
  "conversation_id": "conv-1",
  "key_points": ["上限 15%"],
  "occurred_at": "2027-01-02T09:55:00Z",
  "occurred_from": "2027-01-02T09:00:00Z",
  "occurred_to": "2027-01-02T09:55:00Z",
  "recorded_at": "2027-01-02T10:00:05Z",
  "created_at": "2027-01-02T10:00:05Z",
  "expires_at": null,
  "relationship": null,
  "entry_id": "b72d..."
}
```

- `summary` is the canonical text; `content` is **always set equal to `summary`** so that
  older readers that look at `content` keep working. Plain-text `content`-only writes also
  normalize to this shape (`summary = content = <text>`).
- `user_id` is **not** inside `stm.data`; the owner `user_id` is carried in
  `metadata.user_id` on search hits (and used for private-tier RBAC).
- `key_points`: array of strings (default `[]`).
- `covers_from_turn` / `covers_to_turn`: nullable integers `>= 1` for the exact turn range
  covered by the summary chunk.
- `round_id` / `conversation_id`: strings (nullable).
- Distill writes **immutable, append-only chunk summaries over disjoint turn ranges**
  (`[1..5]`, `[6..10]`, `[11..15]`), not overlapping rolling summaries.

#### `relationship` field

`relationship` exists on `semantic` and `stm` ONLY — `preferences` has no such field.

- `null` **or** a JSON object with **EXACTLY 3 keys**:
  `{"subject": "<entity, non-empty, ≤256 chars>", "relation": "<canonical predicate, ≤64 chars>", "object": "<entity, non-empty, ≤256 chars>"}`.
  The case of entity names is preserved.
- Input aliases accepted: `obj` → `object`, `predicate` or `rel` → `relation`; extra keys
  are ignored.
- `relation` canonical normalization: first the built-in alias map (for example
  `"depends on"` / `"依赖"` / `"依赖于"` → `depends_on`, `"hosted in"` / `"托管于"` /
  `"部署于"` → `hosted_in`, `"owned by"` / `"负责人"` → `owned_by`, etc.), then lowercase
  snake_case for English (`"Depends On"` → `"depends_on"`); CJK strings that are not in
  the alias map are kept as-is.
- Preferred predicate vocabulary: `depends_on`, `calls`, `uses`, `hosted_in`,
  `deployed_in`, `owned_by`, `reports_to`, `belongs_to`, `part_of`, `caused_by`, `leads_to`
  (plus `related_to`, the default when the object has `subject` + `object` but a blank
  `relation`).
- Queryable via the `entity` and `relation` search filters (see `/v1/memory/search`).
- AMF distill extracts `relationship` inside `semantic_facts[]` and `stm_summary`
  (preferring `null` over guessing). There is **no** separate `kg_relations` list anymore.

### File-First (Markdown truth) APIs

These endpoints treat Markdown files as the source of truth and return citations
as `path` + `line`. All memory endpoints below require `tenant_id` and `workspace_id`
(except gateway endpoints that derive `tenant_id` from the token).

### `POST /v1/memory/write`

Write one record into one of the three canonical tiers. Input is parsed tolerantly into
the canonical schema (see [Tolerant field-level salvage vs hard 422](#tolerant-field-level-salvage-vs-hard-422)).

Body (canonical `data` form):

```json
{
  "tenant_id": "t1",
  "workspace_id": "ws1",
  "tier": "semantic",
  "scope": "project",
  "data": {
    "text": "We decided to make Markdown the source of truth.",
    "category": "decision",
    "tags": ["architecture"],
    "importance": 0.9,
    "source": "chat",
    "occurred_at": "2027-01-02T09:00:00Z",
    "relationship": {"subject": "memory-service", "relation": "depends_on", "object": "sqlite-fts"}
  },
  "metadata": {"source": "chat"},
  "auto_supersede": false
}
```

Top-level (optional) write fields accepted alongside `tier`/`scope`/`content`/`metadata`:

| Field | Type | Meaning |
| --- | --- | --- |
| `data` (alias `json`) | any JSON | Canonical payload (object, or string/array — salvaged). Wins over `content`/`metadata` for the same field. |
| `content` | string | Plain content fallback (`text` for semantic, `summary` for stm, `k:v` for preferences). |
| `metadata` | object | Open key-value bag; canonical fields are mirrored here for indexes. |
| `target` | string | Optional routing label; `target: "wm"` / `"graph"` → **422**. |
| `conversation_id` | string | STM routing (`conversation_id` is required for `stm`; `round_id` goes inside `data`). |
| `user_id`, `actor_user_id`, `actor_role` | string | Private-tier owner + RBAC actor. |
| `key`, `value` | string / any JSON | Preference key/value (also accepted inside `data`/`metadata`). |
| `ttl_s` | integer | Expiry TTL in seconds; positive integer applies to all 3 tiers; `<= 0` / non-integer returns HTTP 422 (`"ttl_s must be a positive integer"`). |
| `supersedes` | string[] | `entry_id`s to mark `superseded_by` (also accepted in `data.supersedes` which wins if both, or `metadata.supersedes`). |
| `auto_supersede` | bool | Default `false`; see below. |
| `occurred_at`, `occurred_from`, `occurred_to`, `valid_from`, `valid_until`, `expires_at` | timestamp | Bitemporal / lifecycle fields (tolerant on write — unparseable becomes `null`). |
| `task_id` | string | Legacy optional metadata tag; accepted, never routed to a `wm` tier. |

Response:

```json
{
  "status": "success",
  "data": {
    "entry_id": "a41e...",
    "path": "memory/2027-01-02.md",
    "created_at": "2027-01-02T10:00:00Z",
    "line_start": 1,
    "superseded": [],
    "data": { "text": "...", "category": "decision", "tags": ["architecture"], "importance": 0.9, "source": "chat", "user_id": "alice", "occurred_at": "2027-01-02T09:00:00Z", "valid_from": null, "valid_until": null, "recorded_at": "2027-01-02T10:00:00Z", "created_at": "2027-01-02T10:00:00Z", "expires_at": null, "supersedes": [], "relationship": {"subject": "memory-service", "relation": "depends_on", "object": "sqlite-fts"}, "entry_id": "a41e..." }
  }
}
```

- `data.superseded`: array of the **actual** superseded `entry_id`s (explicit
  `supersedes` plus any `auto_supersede` replacements).
- `data.data`: the canonical tier JSON object (11 / 15 / 15 keys).

Errors:

- `422`: unsupported tier (`"Unsupported tier: wm"` / `"Unsupported tier: graph"`),
  nothing left to store after salvage (blank `semantic` text, blank `stm` summary,
  missing `stm` `conversation_id`, `preferences` with no determinable `key`), malformed
  JSON body, missing scope.
- `403`: cross-user private write without privilege (including a `supersedes` /
  `auto_supersede` target owned by another user — atomic reject before any mutation).

**Bitemporal / lifecycle write fields**

- Timestamps: all emitted JSON timestamps are strict ISO 8601 UTC strings ending in `Z`
  with second precision `YYYY-MM-DDTHH:MM:SSZ` (no fractional seconds). Input accepts
  RFC3339/ISO8601 with `Z` or offset (e.g. `+08:00`) and positive numeric Unix epoch
  seconds (integer or float).
- **Write input source precedence** for timestamps: `data.<field>` → top-level
  `WriteRequest.<field>` → `metadata.<field>` (for `stm`, also `metadata.stm_summary.<field>`).
- `recorded_at` (and `updated_at` on preferences): system record/update time — stamped
  by the server when written.
- `created_at`: entry creation time (preserved across preference upserts).
- `occurred_at`: event/valid time — when the fact/event actually happened; may be earlier
  than `recorded_at`; unknown stays `null` (never fabricated).
- `occurred_from` / `occurred_to` (stm): time span of the conversation chunk covered by
  the summary. Deterministic rule: `occurred_at` defaults to `occurred_to` **only** when
  `occurred_at` is absent and `occurred_to` is present; `occurred_from`/`occurred_to`
  stay `null` when not given (never fabricated from `occurred_at` alone).
- `valid_from` / `valid_until` (preferences, semantic): business rule/state effective
  window.
- `expires_at` (ISO `Z` or `null`) plus `metadata.expires_at_s` (epoch seconds): TTL
  expiry. An explicit `expires_at` in the past is accepted on write and immediately
  filtered out on reads.

**`supersedes` semantics**

- Non-existent target `entry_id`s are ignored idempotently (the write still succeeds).
- An unauthorized cross-user PRIVATE target (`preferences` / `stm` owned by another user
  when the caller is not privileged) rejects the **entire write with HTTP 403 before any
  mutation** (atomic pre-check — the new entry is never half-written and the victim is
  never marked). Both profiles (`simple` and `byrag`) enforce this.
- Authorized supersede: the new entry is stored, the target rows persist
  `metadata.superseded_by = <new entry_id>` (survives restart and index rebuild), and
  `data.superseded` lists the actually superseded `entry_id`s.

**`auto_supersede`** (optional bool on `WriteRequest`; default `false` on public
`/v1/memory/write`):

- When `true` **and** `tier == "semantic"` **and** `relationship.relation` is in the
  single-valued allowlist **`hosted_in`, `deployed_in`, `reports_to`, `belongs_to`**:
  automatically supersedes existing active `semantic` entries in the same
  `(tenant_id, workspace_id)` with the same `relationship.subject` (case-insensitive) and
  the same `relation`, but a **different** `relationship.object` (case-insensitive).
  The auto-superseded ids are returned together with explicit `supersedes` in
  `data.superseded`.
- **Never** auto-supersedes multi-valued relations (`depends_on`, `calls`, `uses`,
  `part_of`, ...) — a service can depend on many services simultaneously.
- AMF distill passes `auto_supersede: true` for the `semantic` facts it writes.

### `POST /v1/memory/search`

Body:

```json
{
  "tenant_id": "t1",
  "workspace_id": "ws1",
  "query": "billing-service dependencies",
  "top_k": 5,
  "tiers": ["semantic"],
  "entity": "billing-service",
  "relation": "depends_on",
  "as_of": "2027-01-02T00:00:00Z",
  "valid_at": "2027-01-01T23:59:00Z",
  "include_superseded": false,
  "memory_kinds": ["semantic_fact"],
  "path_prefixes": ["memory/"]
}
```

- `tiers`: optional subset of `preferences | semantic | stm`. Explicit `tiers` containing
  `"wm"` or `"graph"` → **HTTP 422** (`"Unsupported tier: wm"`). When omitted, all three
  canonical tiers are searched (legacy `wm`/`graph` records are never returned).
- `entity` / `relation`: filter hits by `relationship` (`entity` matches `subject` **or**
  `object` via ASCII case-insensitive equality; `relation` matches the canonicalized predicate).
  Items with `relationship: null` are excluded when either filter is given. Optional; passing
  an empty `entity` / `relation`, `entity` > 256 chars, or `relation` > 64 chars returns HTTP 422.
- `as_of` / `valid_at` / `include_superseded`: lifecycle filters (see
  [Lifecycle & point-in-time retrieval](#lifecycle--point-in-time-retrieval)).
- `top_k` is clamped by validation (`1..100`).

Response `data.hits[]` — every hit keeps the existing outer keys **plus `data`**:

```json
{
  "status": "success",
  "data": {
    "hits": [
      {
        "score": 1.23,
        "snippet": "billing-service depends_on auth-gateway for token introspection",
        "path": "memory/2027-01-02.md",
        "line": 1,
        "entry_id": "a41e...",
        "tier": "semantic",
        "scope": "project",
        "memory_kind": "semantic_fact",
        "created_at": "2027-01-02T08:00:00Z",
        "metadata": {
          "source": "api",
          "relationship": {"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"},
          "superseded_by": null,
          "format_repaired": false,
          "format_notes": []
        },
        "data": {
          "text": "billing-service depends_on auth-gateway for token introspection",
          "category": "fact",
          "tags": [],
          "importance": 0.7,
          "source": "api",
          "user_id": null,
          "occurred_at": null,
          "valid_from": null,
          "valid_until": null,
          "recorded_at": "2027-01-02T08:00:00Z",
          "created_at": "2027-01-02T08:00:00Z",
          "expires_at": null,
          "supersedes": [],
          "relationship": {"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"},
          "entry_id": "a41e..."
        }
      }
    ]
  }
}
```

- Outer hit keys: `score`, `snippet`, `path`, `line`, `entry_id`, `tier`, `scope`,
  `memory_kind`, `created_at`, `metadata`, and `data`.
- `data` is the exact canonical object for the hit's tier (11 / 15 / 15 keys).
- `snippet` is clean readable text: `{key}: {value}` for preferences, `text` for semantic,
  `summary` for stm (never raw JSON).
- `metadata` is an open key-value bag: the caller's custom business keys are preserved
  alongside mirrored canonical fields and audit markers — `superseded_by` when superseded,
  `format_repaired` (bool), and `format_notes` (array of ≤5 short strings) when repaired.
- Expired, superseded, and legacy non-canonical (`wm`/`graph`) records are excluded from
  results.

Errors:

- `422`: invalid request (`top_k` out of range, invalid search query syntax after
  normalization, explicit `tiers` containing `"wm"`/`"graph"`, invalid `as_of`/`valid_at`
  format)
- `503`: search index unavailable/corrupted (rebuild the index; see `/v1/memory/index/rebuild`)

### `POST /v1/memory/get`

Body:

```json
{"tenant_id":"t1","workspace_id":"ws1","path":"memory/2027-01-02.md","start_line":1,"max_lines":200}
```

Returns:

```json
{"status":"success","data":{"path":"memory/2027-01-02.md","content":"<!-- am:entry ... -->\\n..." }}
```

Paths under legacy `wm/` or `graph/` directories return `404`.

### `GET /v1/memory/status`

Returns backend selection and file-root configuration. This endpoint requires
the same internal service key as the write/search/read APIs.

### `POST /v1/memory/index/rebuild` (disabled by default)

Requires `AGENT_MEMORY_INDEX_REBUILD_ENABLED=1`.

### `POST /v1/memory/read`

Direct reads are for the state-like tiers: `preferences` and `stm`.
`tier: "semantic"` is rejected with **HTTP 422** `"semantic memories are read through search"`
on **both** profiles — use `/v1/memory/search` (or `/v1/memory/retrieve` with
`kind: "search"`). `tier: "wm"` / `"graph"` → **422** `"Unsupported tier: ..."`.

Shared optional filters on `/read`: `as_of`, `valid_at`, `include_superseded`,
`exclude_recent_turns` (stm), `user_id`, `actor_user_id`, `actor_role`.
Invalid `as_of`/`valid_at` → **422** (`Invalid timestamp field 'as_of'...`).

**`tier: "preferences"`**

```json
{"tenant_id":"t1","workspace_id":"ws1","tier":"preferences","user_id":"u1"}
```

- **Without `key`**: response `data` is a JSON object **map** `{"<key>": <native_json_value>, ...}`
  (NOT a list of objects). Example: `{"output_language": "zh-CN", "max_retries": 3, "beta": true}`.
- **With `key`**: `{"tenant_id":"t1","workspace_id":"ws1","tier":"preferences","user_id":"u1","key":"output_language"}`
  → response `data` is the **native JSON value itself** (`"123"` stays the string `"123"`,
  `15` stays the number `15`); `null` when not found.
- TTL / `superseded_by` / `as_of` / `valid_at` / `include_superseded` filters apply to which
  keys are returned.

**`tier: "stm"`** — requires `conversation_id` (422 if missing):

```json
{"tenant_id":"t1","workspace_id":"ws1","tier":"stm","conversation_id":"conv_123","limit":15,"exclude_recent_turns":5}
```

- Response `data` is a JSON **array of canonical 15-key STM items** (same shape as
  `stm.data`), in **chronological order oldest → newest**.
- `limit` (default 15) is applied after `exclude_recent_turns`.
- `exclude_recent_turns: N`: keeps STM entries with `covers_to_turn <= max_turn - N`
  (excluding any summary chunk overlapping the last N turns); when `covers_to_turn`
  metadata is absent on all items, it falls back to skipping the newest N items.

**`tier: "semantic"`** → HTTP 422 `"semantic memories are read through search"`.

Example removed-tier body — returns 422, never a `wm` read:

```json
{"tenant_id":"t1","workspace_id":"ws1","tier":"wm","task_id":"task_123"}
```

### `POST /v1/memory/stats`

Body:

```json
{"tenant_id":"t1","workspace_id":"ws1"}
```

Returns per-tier counts for the three canonical tiers plus derived index status:

```json
{
  "status": "success",
  "data": {
    "preferences": {"count": 12, "size_bytes": 5120},
    "semantic": {"count": 240, "size_bytes": 1048576},
    "stm": {"count": 40, "size_bytes": 20480},
    "ltm": {"count": 252, "size_bytes": 1053696},
    "entries": 292,
    "file_first": {
      "files": 7,
      "size_bytes": 1074176,
      "index": {"mtime_s": 1767340000, "stale": false}
    }
  }
}
```

- `ltm` = `preferences + semantic` (kept for compatibility).
- `entries` = total canonical entries (`preferences + semantic + stm`).
- Keys `wm`, `knowledge_graph`, and `graph_enabled` are **removed**.
- Legacy `wm/` / `graph/` files are never counted; legacy upstream `byrag-mem` stats
  keys are normalized away.

The Memory Service is data plane only. It does not expose agent discovery or MCP
tool discovery endpoints.

Private tiers (`preferences`, `stm`) support `actor_user_id` and
`actor_role` request fields for service-side RBAC. Ordinary users can only read
or write their own private-tier memory; `admin`, `owner`, `system`, and `service`
actors can access workspace-private memory for operational flows. Shared workspace
knowledge belongs in `semantic`.

### `POST /v1/memory/retrieve` (batch lanes)

Runs several read/search lanes in one call. `queries[]` items each describe one lane:

```json
{
  "tenant_id": "t1",
  "workspace_id": "ws1",
  "queries": [
    {"kind": "search", "tiers": ["semantic"], "query": "release constraint", "top_k": 5, "entity": "billing-service", "relation": "depends_on", "as_of": "2027-01-02T00:00:00Z", "valid_at": "2027-01-01T23:59:00Z", "include_superseded": false},
    {"kind": "read", "tier": "stm", "conversation_id": "conv-1", "limit": 50, "exclude_recent_turns": 5},
    {"kind": "read", "tier": "preferences", "user_id": "alice"}
  ]
}
```

- **Per-query params go INSIDE each `queries[]` item — never on the `RetrieveRequest`
  envelope.** These include `exclude_recent_turns`, `as_of`, `valid_at`,
  `include_superseded`, `entity`, `relation`.
- `kind: "search"` lanes: `results[].data.hits[]` is the same format as `/search` (each
  hit carries canonical `data`).
- `kind: "read"` lanes: `results[].data` is the same as `/read` — `preferences` map (or
  native value when `key` is given), `stm` array of 15-key items.
- `kind: "read"` on `tier: "semantic"` yields a **lane-level** error `ok: false` with
  status 422 `"semantic memories are read through search"`; other lanes in the batch
  still succeed.
- `kind: "read"` on `tier: "wm"` / `"graph"` or a search lane with explicit `tiers`
  containing `"wm"` / `"graph"` yields a lane-level 422 `"Unsupported tier: ..."`.

### Lifecycle & point-in-time retrieval

**Automatic exclusions on default reads** (`/read`, `/search`, `/retrieve`, `/context` lanes):

1. **TTL-expired** entries (`expires_at` / `metadata.expires_at_s` `<= now`) — on all 3
   tiers. `ttl_s` works on all 3 tiers when set to a positive integer; an explicit
   `expires_at` in the past is accepted on write and immediately filtered out.
2. **Superseded** entries (`metadata.superseded_by` non-null/non-empty) — excluded unless
   `include_superseded: true` is passed on `/read` or `/search` (also accepted inside
   `/retrieve` `queries[]` items).
3. Rust `/context` defaults to the current effective time. A supplied `as_of` also sets
   the default `valid_at`. Pass `valid_at` explicitly to query a different effective
   time. `time_policy: "archive"` or `include_superseded: true` disables that implicit
   effective time. `/read`, `/search` and individual `/retrieve` lanes retain their raw
   defaults and can include scheduled entries when no effective time is supplied.
   A scheduled replacement keeps its predecessor effective until the switch.

**Two independent optional point-in-time query params** (supported on `/read`,
`/search`, `/context`, and inside `/retrieve` `queries[]` items):

| Param | Time axis | Question it answers | Rule |
| --- | --- | --- | --- |
| `as_of` | System/record time | *"What did we KNOW at time T?"* | Only entries with `recorded_at <= as_of`. |
| `valid_at` | Event/valid time | *"What was true at event time T among what we know?"* | Occurrence start (`occurred_from` if set, else `occurred_at`) `<= valid_at` (when start is set) **AND** `valid_from <= valid_at` (when non-null) **AND** (`valid_until` is null or `valid_until > valid_at`). |

- Both work independently and can be combined.
- **Classic example (record time vs event time):** an incident happened yesterday at 23:40
  (`occurred_at = 2027-01-01T23:40:00Z`) but was recorded today
  (`recorded_at = 2027-01-02T08:00:00Z`). Querying with `as_of = "2027-01-01T23:59:00Z"`
  **excludes** it — you did not know it yet yesterday. Querying with
  `valid_at = "2027-01-01T23:59:00Z"` **includes** it (if `valid_from` is null or earlier,
  and `valid_until` is null or later) — it was already true at that event time.
- Invalid `as_of` / `valid_at` format (unparseable string, bool, negative epoch) → **HTTP
  422** (`Invalid timestamp field 'as_of'...`).
- **Over-fetch buffer:** the backend over-fetches candidates (`max(limit*5, limit+50)`,
  capped at 500) before applying post-filters, so filtered queries still return up to the
  requested `limit` / `top_k` valid items.

### Tolerant field-level salvage vs hard 422

Design philosophy: memory text is consumed by LLMs, and LLM-extracted JSON is often messy.
A broken field should not discard the whole memory — repair what can be repaired, keep the
text, and continue.

| Input problem | Result |
| --- | --- |
| `data` passed as a plain string (`"data": "备份保留35天"`) for `semantic`/`stm` | Used directly as `text` / `summary`. |
| `data` is an object without `text` (semantic) / `summary` (stm) | The object is compact-JSON stringified into `text` / `summary` so the content is not lost. |
| `preferences` `data` string `"k:v"` | Parsed on the first `:`; a missing `key` falls back to `metadata.key` / top-level `key` / `content` `"k:v"`. |
| Unparseable timestamps in **write** fields (`occurred_at: "昨晚十一点"`, bad `valid_from`, ...) | That field is set to `null` (never 422 on write timestamps). |
| Inverted windows (`valid_from >= valid_until`, `occurred_from > occurred_to`, `covers_to_turn < covers_from_turn`) | The offending pair is set to `null, null` (never 422). |
| `category` synonyms / unknown / non-string | `rule`/`rules` → `constraint`, `interface`/`schema` → `contract`, `choice` → `decision`; unknown or non-string → `"fact"`. |
| `tags` given as a single string `"release, canary"` | Split into `["release", "canary"]`; arrays are filtered to string items, max 20. |
| `importance` out of range / numeric string / non-numeric | Clamped into `0.0..=1.0` (`3.5` → `1.0`, `-1` → `0.0`); numeric strings parsed (`"0.8"` → `0.8`); non-numeric → default `0.7`. |
| `relationship` is a string (`"A depends_on B"`) | `relationship: null`; the original string is kept in `metadata.relationship_text`. |
| `relationship` object with valid `subject` + `object` but missing/blank `relation` | `relation` filled with `"related_to"`. |
| `relationship` partial object missing `subject` or `object` | `relationship: null`. |
| `relationship.relation` invalid (e.g. `> 64` chars) | Normalized, or `related_to` when it cannot be normalized. |
| `preferences` `data.type` disagrees with `value` | `type` is derived from `value` with a format note. |
| `ttl_s <= 0` or non-integer | **Hard 422** (`"ttl_s must be a positive integer"`), identical on both profiles. |
| Clean, conformant write | `metadata.format_repaired = false`. |

- Every salvaged write still returns HTTP **2xx**, memory text is always preserved, the
  broken field is repaired with a default/`null`, and the response/search `metadata`
  carries `format_repaired: true` plus `format_notes` (≤5 short strings describing why).
- Hard **HTTP 422** happens only for non-negotiable rejections:
  1. Removed tiers: `tier: "wm"`/`"graph"`, `target: "wm"`/`"graph"`, or explicit `tiers`
     containing `"wm"`/`"graph"`.
  2. Truly nothing left to store after all fallbacks: completely blank `semantic` text,
     blank `stm` summary, `stm` missing `conversation_id`, or `preferences` with no
     determinable `key`.
  3. Malformed JSON body / non-object top-level body (400/422 as the HTTP layer returns),
     missing `tenant_id`/`workspace_id` scope, or invalid `as_of`/`valid_at` query
     timestamp format.
- Cross-user private read/supersede returns **403** (authorization error); superseding
  another user's private memory is an **atomic 403** reject.

### Standalone format validator: `scripts/validate_amf_memory_format.py`

A stdlib-only Python script (no pip dependencies) that validates a running service
end-to-end against the canonical contract:

- `AMF_BASE_URL` env (default `http://127.0.0.1:18080`); the service key is read from the
  `MEMORY_SERVICE_API_KEY` or `AGENT_MEMORY_SERVICE_API_KEY` env var only.
- Uses a random `fmtcheck_<hex>` tenant and cleans up every entry it wrote in `finally`.
- **Bucket A** — clean canonical writes across all 3 tiers (asserts exact 11/15/15 key
  sets, native value types, bitemporal fields).
- **Bucket B** — 8 messy LLM-style payloads asserting the salvage path (`format_repaired`
  true, salvaged `data` still has the exact key sets, and downstream `/context` /
  `/search` can still consume the text).
- **Bucket C** — hard 422 rejections (`wm` / `graph` tiers, blank content, etc.) leaving
  zero garbage behind.
- Exits `0` when all checks PASS, `1` on any FAIL.

```bash
AMF_BASE_URL=http://127.0.0.1:18080 MEMORY_SERVICE_API_KEY="$MEMORY_SERVICE_API_KEY" \
  python3 scripts/validate_amf_memory_format.py
```

### `POST /v1/memory/context`

Assembles a ready-to-use system context from the three canonical tiers.
The Rust gateway uses whole memory items under `max_chars` by default. The
`stable_prefix` and `dynamic_context` fields preserve the unbudgeted sections.
`messages` and `content` are the authoritative budgeted memory.
Legacy `include_graph`, `include_wm`, and `graph_top_k` fields on `ContextRequest` are
**accepted-and-ignored** (old clients never get a 422 for sending them, but they never
fetch or return `wm` / `graph` lanes — context only ever has `preferences`, `semantic`,
and `stm` sections). `task_id` is accepted and ignored.

Request fields: `tenant_id`, `workspace_id`, `query`, `user_id`, `conversation_id`,
`system_prompt`, `top_k` / `semantic_top_k`, `stm_last_k` (default 2), `preference_limit`
(default 50), `include_preferences` / `include_stm` / `include_semantic` (default true),
`include_sources`, `fail_open`, `max_chars` (default 6000), `max_search_queries`,
`exclude_recent_turns`, `as_of`, `valid_at`, `include_superseded`, `actor_user_id`,
`actor_role`, plus the legacy ignored `include_graph`, `include_wm`, `graph_top_k`,
`task_id`.

Response `data` keeps `content`, `messages`, `backend_calls`, `prefix_stable`,
`prompt_chars`, `degraded`, `state`, and adds **`stable_prefix`** (string) and
**`dynamic_context`** (string):

```json
{
  "status": "success",
  "data": {
    "content": "## Memory Use Rules\n...\n\n## User Preferences\n- output_language: zh-CN\n\n## Relevant Semantic Facts\n- 灰度发布高峰期流量上限为 15% (关系: billing-service depends_on auth-gateway)\n\n## Recent Conversation Memory\n- 今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。",
    "messages": [{"role": "system", "content": "## Memory Use Rules\n..."}],
    "backend_calls": 1,
    "prefix_stable": false,
    "prompt_chars": 188,
    "degraded": false,
    "state": "ok",
    "stable_prefix": "## User Preferences\n- output_language: zh-CN",
    "dynamic_context": "## Relevant Semantic Facts\n- 灰度发布高峰期流量上限为 15% (关系: billing-service depends_on auth-gateway)\n\n## Recent Conversation Memory\n- 今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。"
  }
}
```

**Section composition**

- `stable_prefix` = the `## User Preferences` block **only**, **deterministically sorted by
  `key` ascending**. Preferences are upsert-only, so `stable_prefix` changes **only** when
  a preference actually changes (or a preference TTL expires / is superseded). It is
  byte-identical across turns and is truly cache-stable. Empty string when preferences are
  not requested or there are none.
- `dynamic_context` =
  1. `## Relevant Semantic Facts` — query-ranked semantic hits (changes with the query),
  2. followed by `## Recent Conversation Memory` — non-overlapping STM chunk summaries in
     chronological order oldest → newest, filtered by `exclude_recent_turns` if given.
     (The header label is kept as `## Recent Conversation Memory` for client
     compatibility; it contains chunk summaries of conversation history.)
  Non-empty sections are joined with `"\n\n"`.
- `content` = legacy combined text: `system_prompt` (if any) + `Memory Use Rules` +
  `stable_prefix` + `dynamic_context` (subject to `max_chars`).
- `messages` = `[{"role": "system", "content": content}]`.

**`prefix_stable` exact meaning** (an honest flag about the legacy combined `content`):
`prefix_stable` is `true` **only** when `!degraded` **and** `!truncated` (the `max_chars`
budget did not cut `content`) **and** `content` contains no volatile query-ranked
`semantic` lane and no `stm` lane — i.e. `content` itself consists only of stable
rules/preferences and is byte-stable across turns. `stable_prefix` (preferences only) is
always the cache-stable block regardless of this flag; when assembling prompts manually,
treat `stable_prefix` as your cacheable prefix block and `dynamic_context` as the
per-turn dynamic block.

**`exclude_recent_turns` on `/context`** (optional int on `ContextRequest`):

- When set (`> 0`), the STM lane runs whenever `include_stm` is true and
  `conversation_id` is present — even if `stm_last_k` is small or `0` — and context
  fetches up to ~50 candidate chunks so non-overlapping summaries are not starved.
- The same `exclude_recent_turns` value is forwarded on the STM lane of `/retrieve`
  `queries[]` items and on `/read` `tier: "stm"` bodies.

#### Prefix Cache best practice for external Agent clients

Retrieval changes per turn; the persona/system prompt and user preferences do not. Use the
two returned blocks to keep the Prompt Cache-able prefix byte-stable:

1. Put `stable_prefix` (preferences only) in the **front `system` message**, right after
   your persona/system prompt → byte-identical across turns → high Prefix Cache hit rate.
2. Put `dynamic_context` (query-ranked semantic facts + STM summaries) **after the
   conversation history, right before the latest user turn** (or as a separate context
   message appended after history), so changing per-turn retrieved facts never invalidate
   the cached prefix of system prompt + earlier conversation turns.
3. Pass **`exclude_recent_turns: N`** equal to how many recent turns the Agent keeps
   verbatim in its context (e.g. `exclude_recent_turns: 5` when keeping the last 5 turns
   raw). STM summaries then cover only older history and never duplicate raw turns the
   model already sees.

```python
import requests

def build_messages(headers, base_url, *, query, user_id, conversation_id,
                   persona, history, recent_turns_kept=5, keep_last_turns=5):
    ctx = requests.post(
        f"{base_url}/v1/memory/context",
        headers=headers,
        json={
            "query": query,
            "user_id": user_id,
            "conversation_id": conversation_id,
            "exclude_recent_turns": recent_turns_kept,   # STM covers only older history
            "include_preferences": True,
            "include_semantic": True,
            "include_stm": True,
        },
        timeout=10,
    ).json()["data"]

    # 1) Cache-stable prefix: persona + sorted preferences. Byte-identical every turn.
    system = persona
    if ctx["stable_prefix"]:
        system = f"{persona}\n\n{ctx['stable_prefix']}"

    # 2) Verbatim recent history (the last N turns the client keeps raw).
    recent = history[-keep_last_turns:]

    # 3) Dynamic block goes AFTER history, right before the latest user turn,
    #    so per-turn semantic facts never invalidate the cached prefix.
    messages = [{"role": "system", "content": system}, *recent]
    if ctx["dynamic_context"]:
        messages.append({"role": "system", "content": ctx["dynamic_context"]})
    messages.append({"role": "user", "content": query})
    return messages
```

```json
{
  "query": "今晚灰度发布要注意什么？",
  "user_id": "alice",
  "conversation_id": "conv-1",
  "exclude_recent_turns": 5,
  "stm_last_k": 2,
  "include_preferences": true,
  "include_semantic": true,
  "include_stm": true
}
```

#### STM chunk-frozen non-overlapping summaries from distill

Distill writes **immutable, append-only chunk summaries over disjoint turn ranges**
`[1..5]`, `[6..10]`, `[11..15]` (`covers_from_turn` / `covers_to_turn`) instead of
overwriting/appending overlapping rolling summaries (`[1..5]`, `[1..10]`, `[1..15]`).

- Previous chunk summaries are given to the LLM only as labeled **background context (do
  not repeat)** for narrative continuity; the summary text summarizes **only the new
  chunk's delta**.
- Old chunk blocks never change once written → append-only chronological blocks are
  naturally **Prefix Cache friendly**, and `exclude_recent_turns` cleanly drops only the
  recent overlapping chunks.

#### AMF built-in Agent 3-phase memory lifecycle

This lifecycle policy lives inside **AMF's own built-in Agent runtime**
(`crates/amf-agent`). It is **not** forced onto the public `/v1/memory/context` API,
which stays compositional via `include_*`, `exclude_recent_turns`, and `as_of`/`valid_at`.

```text
            ┌──────────────────────────── conversation start / first turn ────────────────────────────┐
            ▼                                                                                          │
      ┌───────────┐   next turns (still verbatim in window)   ┌──────────┐                            │
      │  initial  │ ─────────────────────────────────────────▶ │  steady  │ ◀─── next turns ───┐       │
      │  recall   │                                            │ (xN)     │                    │       │
      │ pref+sem  │                                            │ reuse    │                    │       │
      └───────────┘                                            └────┬─────┘                    │       │
                                                                   │ sliding-window trim /      │       │
                                                                   │ context rebuild (compact)  │       │
                                                                   ▼                            │       │
                                                              ┌──────────┐   next turns ───────┴───────┘
                                                              │ compact  │
                                                              │ recall   │
                                                              │ pre+sem  │
                                                              │ +stm     │
                                                              │ (exclude │
                                                              │ recent N)│
                                                              └────┬─────┘
                                                                   └──────────────▶ steady (xN) ...
```

- **`initial`** (conversation start / first turn, or right after a context rebuild):
  recall `preferences` + query-relevant `semantic` by the user's question `last_user`. No
  `stm` is needed since the early turns are still verbatim in history.
- **`steady`** (normal turns while those turns are still verbatim in the recent history
  window): reuse the stable memory block — re-read only the deterministic `preferences`
  (sorted by key); **do not** re-fetch query-ranked `semantic` per turn and **do not**
  inject `stm` summaries of turns that are already present verbatim in history. `stm` is
  still written asynchronously by distill in the background. Result:
  `[persona + rules + preferences] + [verbatim recent history]` is a byte-stable prefix
  and stays a Prefix Cache hit.
- **`compact`** (window-trimming boundary: when the sliding window
  `AGENT_GATEWAY_HISTORY_ROUNDS` trims older turns out of history, or the context is
  rebuilt): recall **`preferences` + `semantic` + `stm`** with
  `exclude_recent_turns` = number of verbatim recent turns retained
  (`AGENT_GATEWAY_HISTORY_ROUNDS`), so STM summaries replace the trimmed early turns
  **without duplicating the retained verbatim turns**. After the rebuild the loop returns
  to `steady`.

---

## Async Memory Distillation

The gateway does not run memory distillation inside `/v1/chat`. After a successful
assistant turn it enqueues a distillation job; the distill worker consumes it and writes
durable `stm` chunk summaries, `semantic` facts, and `preferences`.

**`DistillResult` schema** — the LLM extraction JSON outputs **only** these three keys:

```json
{
  "stm_summary": {
    "summary": "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。",
    "final_answer": "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。",
    "covers_from_turn": 1,
    "covers_to_turn": 10,
    "key_points": ["上限 15%"],
    "occurred_from": "2027-01-02T09:00:00Z",
    "occurred_to": "2027-01-02T09:55:00Z",
    "relationship": null
  },
  "semantic_facts": [
    {
      "text": "灰度发布高峰期流量上限为 15%",
      "category": "constraint",
      "tags": ["release"],
      "importance": 0.8,
      "occurred_at": "2027-01-01T23:40:00Z",
      "valid_from": null,
      "valid_until": null,
      "relationship": {"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"}
    }
  ],
  "preferences": [
    {"key": "output_language", "value": "zh-CN", "confidence": 0.95, "valid_from": null, "valid_until": null}
  ]
}
```

- `stm_summary`: `{summary, final_answer (= summary), covers_from_turn?, covers_to_turn?, key_points, occurred_from?, occurred_to?, relationship}`; written as one immutable chunk over the current delta turn range.
- `semantic_facts[]`: `{text, category, tags, importance, occurred_at, valid_from, valid_until, relationship}`; written with `source: "distill"` and `auto_supersede: true`.
- `preferences[]`: `{key, value (native JSON), confidence, valid_from?, valid_until?}`; written as `preferences` upserts.
- There is **no** `kg_relations` list and **no** `wm` output list — relationships travel
  inside `semantic_facts[].relationship` / `stm_summary.relationship` (preferring `null`
  over guessing).
- The distill job store summary's `written` and `candidate_counts` contain only `"stm"`,
  `"semantic"`, `"preferences"` (no `"graph"` key).

---

---

## Product Gateway API (FastAPI)

Base URL (local): `http://127.0.0.1:8080`

### `GET /health`

Returns:

```json
{"ok":true}
```

### Portal UI (HTML shell)

- `GET /portal`
- `GET /portal/*`

The portal is a gateway-served UI shell that calls API endpoints.

---

## Chat

### `POST /v1/chat` (reference runtime)

This endpoint hosts the built-in reference agent runtime. It is useful for
portal validation, demos, and smoke tests, but customer production agents do not
need to use it. Customer agents can call the Gateway memory proxy, SDK, or memory
MCP facade directly.

Headers:

- `authorization: Bearer <portal_access_token>` (required)
- `x-workspace-id: <workspace>` (required)
- `x-api-key: <key>` (required only if `AGENT_GATEWAY_API_KEY` is set)

Body (`agent_runtime/product/gateway_models.py`):

```json
{
  "agent": "pm-minimal",
  "user_id": "u_1",
  "conversation_id": "c_1",
  "messages": [{"role":"user","content":"Hello"}],
  "temperature": 0.2,
  "max_tool_turns": 12,
  "stm_top_k": 5,
  "stm_max_summaries": 15,
  "stm_relevance_threshold": 0.3
}
```

Response:

```json
{
  "status": "success",
  "conversation_id": "c_1",
  "trace_id": "...",
  "answer": "...",
  "messages": []
}
```

---

## Gateway Memory Proxy

The gateway exposes scoped memory APIs for customer integrations that should not
call the internal Memory Service directly.

- `POST /v1/memory/write`
- `POST /v1/memory/search`
- `POST /v1/memory/read`
- `POST /v1/memory/get`
- `POST /v1/memory/index/rebuild`

Headers:

- `authorization: Bearer <portal_access_token>` (required)
- `x-workspace-id: <workspace>` (required)
- `x-api-key: <key>` (required only if `AGENT_GATEWAY_API_KEY` is set)

The gateway derives `tenant_id` from the authenticated token and enforces
workspace access before proxying to the Memory Service. It also forwards the
authenticated user as `actor_user_id`, so private tiers remain user-scoped even
when searched through the proxy.

Removed endpoints:

- `/v1/jobs`
- `/v1/jobs/{job_id}`
- `/v1/jobs/{job_id}/artifacts`

These were placeholder workflow APIs and now return 404.

---

## Monitoring

- `GET /portal/v1/monitoring/metrics`
- `GET /portal/v1/monitoring/audit`

---

## Full-chain control plane (optional)

All `/v1/full-chain/*` endpoints:

- are **disabled by default**
- require `FULL_CHAIN_CONTROL_ENABLED=1`
- require RBAC headers:
  - `Authorization: Bearer <token>` (must include `tenant_id` claim)
  - `x-workspace-id: <workspace>`
- require platform-admin permission
- may also require `x-api-key` if `AGENT_GATEWAY_API_KEY` is set

### `GET /v1/full-chain/dependencies`

Returns structured dependency probes:

```json
{
  "status":"success",
  "data":{
    "ok":true,
    "dependencies":{
      "redis":{"ok":true},
      "embedding":{"ok":true},
      "neo4j":{"ok":true},
      "memory":{"ok":true}
    }
  }
}
```

### `GET /v1/full-chain/status`

Reports running service status and scoped log/pid paths.

### `GET /v1/full-chain/services`

Returns known service names.

### `POST /v1/full-chain/start`

Body:

```json
{
  "memory_port": 8001,
  "gateway_port": 8080,
  "memory_url": "http://127.0.0.1:8001",
  "verbose": false,
  "start_distill_worker": false,
  "restart": false,
  "require_dependencies_healthy": true
}
```

### `POST /v1/full-chain/restart`

Stop then start.

### `POST /v1/full-chain/stop`

Stop all in-scope services.

### `GET /v1/full-chain/logs?service=gateway&tail=200`

Tail logs.

### `GET /v1/full-chain/logs/stream?service=gateway&tail=50&interval_s=0.2`

Server-sent events stream:

- lines are emitted as `data: <line>`

---

## Python SDK Integration

The official Python SDK is designed so customers can keep their own agent
runtime. They do not need to use the hosted demo agent.

```python
from agent_memory_lib import MemoryClient

memory = MemoryClient(
    "https://gateway.example.com",
    tenant_id="tenant_acme",
    workspace_id="dw_ops",
    access_token="<gateway_access_token>",
    shared_pool=True,
)

query = "finance_mrr 的 freshness SLA 是什么？它上游依赖什么？"
memory_context = memory.build_context(
    query=query,
    user_id="user_123",
    conversation_id="conv_123",
    system_prompt="You are a data warehouse assistant.",
)

# Use with LangChain, LangGraph, OpenAI Agents SDK, or a custom LLM caller.
messages = [
    *memory_context,
    {"role": "user", "content": query},
]

# After a useful turn, write back a short-term summary chunk or durable facts.
memory.store_stm("conv_123", 2, "The user confirmed finance_mrr SLA ownership.")
memory.memory_write(
    tier="semantic",
    scope="project",
    content="finance_mrr SLA is 09:00 Asia/Shanghai and owner is Alice.",
    metadata={
        "source": "customer_agent",
        # Entity relationships live inside the semantic record (there is no `graph` tier):
        "relationship": {"subject": "finance_mrr", "relation": "owned_by", "object": "Alice"},
    },
)
```

- The **Python SDK** (`agent_memory_lib`) exposes `memory_write` / `memory_search` / `memory_read` / `build_context` /
  `store_stm` helpers. Use the three canonical tiers (`preferences`, `semantic`, `stm`);
  the removed `wm` / `graph` tiers return 422 from the Rust service.
- The **Rust SDK helpers** (`sdk-compat/amf-sdk`) target `preferences`, `semantic`, and
  `stm`; any `wm` helper methods are removed/deprecated.

`build_context()` reads preferences, recent STM summary chunks, and semantic facts
(including each fact's inline `relationship`) through the scoped Gateway memory proxy.
The SDK sends `Authorization: Bearer
<gateway_access_token>` and `x-workspace-id` when configured. It fails open by
default: if memory is unavailable, it still returns a small system message with
memory-use rules so the customer's agent can continue without blocking on the
memory service. It does not include internal memory paths by default; pass
`include_sources=True` when a source-citation workflow needs them. For
natural-language questions, the SDK tries the full query first and then falls
back to one high-signal identifier such as `finance_mrr`, which improves recall
without turning one customer turn into many backend searches.

### LangChain Memory-Layer E2E

Use this example for the preferred enterprise integration shape, where the
customer's LangChain agent owns the LLM and Agent-MemoryForge is only the memory
layer. Set `AGENT_MEMORY_ACCESS_TOKEN` to a gateway token before running the example.

```bash
python examples/langchain_memory_layer_agent.py \
  --gateway-url http://127.0.0.1:8080 \
  --tenant-id t_zhouboyang \
  --workspace-id ws_default \
  --user-id zhouboyang \
  --load-requests 20 \
  --concurrency 5
```

The script writes test memories through `/v1/memory/write`, builds context
through the SDK, runs a deterministic LangChain `RunnableLambda` in the customer
LLM slot, writes back STM, and reports end-to-end and concurrent recall latency.
Replace the deterministic Runnable with a real LangChain chat model in customer
code.

---

## BY_RAG document fanout & enterprise account sync (Rust gateway)

### `data.documents` on `/v1/memory/context` and `/v1/memory/retrieve`

When `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED=true` and `AGENT_MEMORY_BYRAG_DOCS_URL` + `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` are configured and the request selects documents, AMF calls `byrag-rag` `POST /api/retrieve` (retrieval only — **never** `/api/query`, zero LLM calls) and adds an optional **`data.documents`** object to the normal response:

```json
{
  "status": "success",
  "data": {
    "content": "## Memory Use Rules\n...",
    "messages": [{"role": "system", "content": "..."}],
    "backend_calls": 1,
    "documents": {
      "enabled": true,
      "ok": true,
      "source": "byrag-rag",
      "degraded": false,
      "count": 1,
      "items": [
        {
          "text": "Passage text from document",
          "content": "Passage text from document",
          "source": "handbook.pdf",
          "score": 0.95,
          "id": "chunk-id"
        }
      ],
      "source_documents": [],
      "graph_context": null,
      "reason": null,
      "warnings": []
    }
  }
}
```

- `data.backend_calls` counts memory requests. `document_calls` and `total_backend_calls` also expose document traffic. Both routes share the deadline. A documents-only request skips memory.
- `document_state` is `skipped`, `complete`, `empty`, `partial` or `unavailable`. When documents are required, only `complete` succeeds. Other document outcomes return HTTP 424. A memory-only request that also requires documents returns 422.
- **Identity headers**: for JWT callers `X-Tenant-Id`, `X-Workspace-Id` and `X-Actor-User-Id` are taken strictly from the authenticated principal (`tenant_id` claim, validated workspace, `sub`), so a caller cannot retrieve another user's/tenant's documents via body fields.
- Optional document retrieval can return 200 with available memory and the document failure details below.
  ```json
  "documents": {
    "enabled": true, "ok": false, "source": "byrag-rag", "degraded": true,
    "count": 0, "items": [], "source_documents": [], "graph_context": null,
    "reason": "http_400 | http_401 | http_403 | http_500 | timeout | unreachable",
    "warnings": ["byrag_docs_unavailable:<reason>"]
  }
  ```
  AMF never falls back to another tenant's `tenant_id` on `403`.

### Integrator notes on `/v1/memory/*` request contracts

- `/v1/memory/write` HTTP layer requires explicit **`scope`** (string label, e.g. `"project"`, `"user"`, `"conversation"`) alongside `tenant_id`, `workspace_id`, `tier` (`preferences` | `semantic` | `stm`) on service-key writes (JWT gateway writes default `scope` to `"project"`). The payload may be a canonical `data` object (or its `json` alias), a plain `content` string, or `metadata` fields — all are normalized into the canonical tier `data` (11/15/15 keys). `tier: "wm"` / `"graph"` and `target: "wm"` / `"graph"` return **422** `"Unsupported tier: ..."`. `task_id` is accepted as an optional metadata tag only.
- Only the three canonical tiers exist: `preferences`, `semantic`, `stm`. `wm` (working memory) and `graph` (`kg_relations` text triples) were removed — their functionality moved to agent runtime/skills (task state) and to the inline `relationship` field on `semantic`/`stm` records (entity relationships). BY_RAG's document Neo4j `graph_context` on `/api/retrieve` is a separate document-QA capability.
- Private preference lanes in `/v1/memory/context` and `/v1/memory/retrieve` require a resolved owner `user_id` (automatically defaulted to `sub` for JWT callers). For service-key callers, pass `user_id` (or `actor_user_id` for non-privileged roles) in body/queries; omitting it skips private lanes or returns `403` on direct `read`. STM lanes require `conversation_id`. `task_id` is a legacy optional metadata tag (accepted as optional metadata only, never routed to a memory tier — there is no `wm` tier). `include_graph` / `include_wm` / `graph_top_k` on `/v1/memory/context` are legacy accepted-and-ignored. Empty private sections without `user_id`/`conversation_id` are by design (least-privilege scoping).
- Per-query params on `/v1/memory/retrieve` (`exclude_recent_turns`, `as_of`, `valid_at`, `include_superseded`, `entity`, `relation`) belong **inside each `queries[]` item**, never on the envelope.

### Admin user activation & BY_RAG account sync endpoints

Auth for all four endpoints below: **either** an admin JWT (`Authorization: Bearer <admin JWT>`) **or** `x-agent-memory-service-key: <MEMORY_SERVICE_API_KEY>` (platform service scripts). Non-admin JWT callers receive **403**. Tenant admins (`role=admin` whose tenant is not in `PLATFORM_ADMIN_TENANTS` / `admin`) are restricted to their own `tenant_id` — passing a different `tenant_id` returns **403 `tenant scope denied`**. Service-key / platform-admin callers omitting `tenant_id` on `disable`/`enable` receive **400** (`tenant_id is required...`).

#### `POST /portal/v1/admin/users/disable`

Body:
```json
{
  "username": "alice",
  "tenant_id": "tenant_acme",
  "workspace_id": "ws_optional",
  "strict_byrag_sync": false
}
```

Behavior:
1. If `strict_byrag_sync=true` and the BY_RAG user sync bridge is enabled: pushes `is_active: false` to BY_RAG **first**. If BY_RAG fails/times out, returns **502** with `"detail": "strict_byrag_sync requested and BY_RAG sync failed; local state unchanged"` and leaves AMF user **active**.
2. Otherwise (default): sets local `portal_user_status.is_active = 0`, revokes all refresh tokens and families for that user immediately. The user's existing unexpired access JWT now returns **401** on `/v1/memory/*` and `/portal/v1/me`; login and `/portal/v1/token/refresh` return **401**.
3. If the BY_RAG bridge is enabled and not strict-aborted above, pushes `is_active: false` for `external_user_id = username` to `POST {AGENT_MEMORY_BYRAG_RAG_URL}/api/tenant/sync/users` with header `X-Byrag-Tenant-Key` (chunk ≤500 per call; single user here).

Response `200`:
```json
{
  "status": "success",
  "username": "alice",
  "tenant_id": "tenant_acme",
  "is_active": false,
  "byrag_sync": {
    "attempted": true,
    "ok": false,
    "detail": "BY_RAG sync timeout",
    "internal_tenant_id": null
  }
}
```
`byrag_sync` semantics:
- Bridge disabled: `"attempted": false, "ok": false, "detail": "bridge disabled ..."` — local disable still succeeded.
- Bridge enabled & push succeeded: `"attempted": true, "ok": true, "internal_tenant_id": "<projected tenant>"`.
- Bridge enabled but push timed out/failed: `"attempted": true, "ok": false, "detail": "BY_RAG sync timeout | BY_RAG sync HTTP <code>"` — local disable still succeeded (never fakes `ok: true`). `detail` never contains secrets or response bodies.

Errors: `400` missing `username`/`tenant_id`, `401` missing/invalid auth, `403` non-admin or cross-tenant scope, `404` user not found in tenant, `422` invalid JSON, `502` `strict_byrag_sync=true` failure.

#### `POST /portal/v1/admin/users/enable`

Same body and auth as `disable`. Sets local `is_active = 1` (new JWTs can be issued by login; previously revoked refresh tokens are not un-revoked) and, when bridge enabled, pushes `is_active: true` to BY_RAG. Returns the same JSON shape with `"is_active": true` and `byrag_sync` object.

#### `GET /portal/v1/admin/users` (and `GET /portal/v1/admin/users/status`)

Returns `{"users": [...], "total": N}` (never includes `password_hash`). Each user item now additionally includes:
- `username` (same as `id` — AMF's JWT `sub` and BY_RAG `external_user_id`);
- `is_active` (boolean local status from `portal_user_status`);
- `byrag_sync_enabled` (boolean — whether the BY_RAG user sync bridge is currently configured and active).

`GET /portal/v1/admin/users/status` also accepts the `x-agent-memory-service-key` header directly (service-key callers see all tenants or may filter by `?tenant_id=` for scoped automation scripts; JWT callers get the standard tenant-scoped view).

#### `POST /portal/v1/admin/byrag/sync-users` (one-click bulk sync)

Body:
```json
{"tenant_id": "tenant_acme", "workspace_id": "ws_optional"}
```
(`tenant_id` optional for tenant admin — defaults to caller's own tenant and mismatched values return 403; required or defaulted to `"admin"` for platform callers. `workspace_id` optional, forwarded in sync body when set.)

- If the bridge is not configured (`AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED` not true, or missing URL/key), returns **400** with `{"ok": false, "detail": "...set AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true, AGENT_MEMORY_BYRAG_RAG_URL..."}` (never fake success).
- Reads all users in `tenant_id` from `portal_users`, joins `is_active` from `portal_user_status` (default `true`), maps role `admin` → `"admin"`, all other roles → `"member"`, `external_user_id` = **`username`** (exactly AMF JWT `sub`).
- Chunks into batches of **≤500** and POSTs sequentially to `{AGENT_MEMORY_BYRAG_RAG_URL}/api/tenant/sync/users` (or falls back to `AGENT_MEMORY_BYRAG_DOCS_URL`).

Response (HTTP 200 even on partial failure so per-batch results remain visible):
```json
{
  "tenant_id": "tenant_acme",
  "users_total": 3,
  "batches": 1,
  "synced_batches": 1,
  "ok": true,
  "byrag": {"internal_tenant_id": "proj_...", "created": 3, "updated": 0, "activated": 3, "deactivated": 0},
  "errors": []
}
```
If any batch fails, `ok` is `false`, `synced_batches` reflects successful batches and `errors` contains non-sensitive strings like `"batch 2: BY_RAG sync HTTP 500"` (projection key is never leaked). Retrying is idempotent.

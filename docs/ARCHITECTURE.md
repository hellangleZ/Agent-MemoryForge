# Architecture

This repository is organized as a **5-surface product system**:

1) **Public Python SDK** (`agent_memory_lib/`)
2) **Reference agent framework** (`agent_memory_framework/`)
3) **Memory Service** (`agent_memory_service/`)
4) **Product Gateway** (`agent_runtime/product/`)
5) **Portal UI** (`portal-ui/`)

The goal is to keep the customer integration contract small (Gateway API and
official Python SDK), keep the reference agent runtime optional, keep persistence
and indexing isolated (Service), and keep authentication/workflows/ops UX
product-grade (Gateway + Portal).

---

## Components

### 1) Public Python SDK (`agent_memory_lib/`)

Responsibilities:

- Provide `MemoryClient` for Gateway-backed memory operations.
- Attach tenant, workspace, bearer-token, and actor headers/payload fields.
- Build memory context for external agents.
- Write the three canonical tiers — `preferences`, `semantic` (facts/decisions/constraints/contracts, optionally carrying an inline `relationship`), and `stm` (conversation summary chunks) — through product APIs.

This is the supported SDK surface for customer-owned agents. The REST Gateway
remains the canonical API contract; the SDK is the first official client.

### 2) Reference agent framework (`agent_memory_framework/`)

Responsibilities:

- Build request context (`ContextAssembler`) and compact under budget.
- Execute single-agent turns (`Agent.run_turn`) and multi-agent coordination
  (`MultiAgentRuntime`).
- Own the **agent core runtime**: tool registry, execution loop, memory
  manager/context builder, and the reusable agent shell.
- Resolve/wire LLM providers.
- Provide adapters to external systems (e.g. HTTP memory service).
- Discover tools and agents for local/reference runtimes when explicitly enabled.

The framework is **self-contained**: it has no import dependency on `agent_runtime`
(the product layer). The dependency direction is strictly
`agent_runtime` → `agent_memory_framework`.

Key modules:

- `agent_memory_framework/agent.py`: base `Agent` class (single agent root).
- `agent_memory_framework/demo_agent.py`: `DemoAgent`/`DemoRuntime` — a
  batteries-included `Agent` subclass used by the product gateway and templates.
- `agent_memory_framework/tools.py`: `ToolRegistry` (single source of truth).
- `agent_memory_framework/execution_loop.py`: `ExecutionLoop` tool-calling loop.
- `agent_memory_framework/memory_runtime/`: `MemoryManager`, `ContextBuilder`,
  context planner, memory policies (runtime-side memory orchestration).
- `agent_memory_framework/context.py`: message assembly + budget compaction.
  Optionally delegates to a pluggable builder via
  `AGENT_MEMORY_CONTEXT_BUILDER` / `config["context_builder"]`.
- `agent_memory_framework/multi_agent.py`: sequential/parallel coordinator.
- `agent_memory_framework/llm_clients.py` / `llm_resolver.py`: provider wiring.
- `agent_memory_framework/adapters/memory_service.py`: `MemoryServiceStore`
  adapter that talks to the memory service.
- `agent_memory_framework/trace.py`: spans for lightweight timing and debugging.

> Migration note (2026-06): the agent core (`ToolRegistry`, `ExecutionLoop`,
> the memory runtime, `DemoAgent`, and the LLM client factory) was moved out of
> `agent_runtime` into the SDK to remove an inverted dependency. `agent_runtime`
> now only hosts product concerns (gateway, auth, observability, templates); the
> obsolete `agent_runtime/core/` package was removed entirely.

### 3) Memory Service (`agent_memory_service/`)

Responsibilities:

- Persist and retrieve memories across exactly three tiers: `preferences` (LTM), `semantic` (LTM, workspace-shared), and `stm` (short-term conversation summary chunks).
- Enforce **tenant/workspace scoping** at the API edge.
- Manage backend routing and derived indexes.

Recommended entrypoint:

- `agent_memory_service/app.py:create_app` (FastAPI app factory)

Notes:

- The app factory exists to avoid import-time side effects.
- The service requires `tenant_id` and `workspace_id` on every `/v1/memory/*` request.
- **Default backend is File-First (and the only backend)**: Markdown files are
  the source of truth, SQLite FTS is a derived index for search.

### 4) Product Gateway (`agent_runtime/product/`)

Responsibilities:

- Expose public product APIs (`/v1/memory/*` proxy, monitoring, portal APIs).
- Provide a portal UI shell under `/portal/*`.
- Enforce auth + tenancy routing.
- Provide an optional **full-chain control plane** for trusted operator
  start/stop/logs. This is disabled by default and is not a customer memory API.
- Host a reference chat runtime under `/v1/chat`. Customer-owned agents can
  bypass it and use the SDK or memory APIs directly.

Entrypoint:

- `uvicorn agent_runtime.product.agent_gateway:app --port 8080`

### 5) Portal UI (`portal-ui/`)

Responsibilities:

- Customer workspace setup: MCP config, workspace secrets, tool policy, agents,
  memory inspection.
- Admin setup: users, workspace membership, quotas, usage, monitoring, audit.
- Reference chat/test surface.

The portal configures product state; it is not required for API/SDK-only
customers.

---

## Data flow vs control flow

### A) Reference chat data flow

High-level flow:

1. Client calls gateway `POST /v1/chat` (with workspace header).
2. Gateway resolves a reference agent spec and builds a scoped `MemoryClient`.
3. Reference agent/framework builds context and calls the LLM.
4. The runtime uses Memory Service for canonical read/write/search.
5. Gateway returns `ChatResponse` including `trace_id`.

```
Client
  └── POST /v1/chat
        └── Gateway (auth, tenancy)
              ├── Agent runtime (framework)
              │     ├── ContextAssembler
              │     ├── LLM provider
              │     └── MemoryServiceStore (adapter)
              └── Memory service (write/search/read/retrieve/context)
                    └── 3 canonical tiers: preferences / semantic / stm
                         ├── Markdown truth + SQLite FTS (default)
                         └── (optional) pgvector vectors / Redis cache
```

### B) Full-chain control flow (optional ops feature)

This is a *control plane* to start/stop the local subprocesses behind a guarded
gateway endpoint.

- Disabled by default.
- Requires `FULL_CHAIN_CONTROL_ENABLED=1`.
- Requires portal auth, platform-admin permission, and workspace headers.
- Writes logs/pids **under a tenant/workspace scoped directory**.
- Intended for local/operator environments, not normal customer application
  traffic.

See `docs/SERVICE_OPERATIONS.md` and `docs/API_REFERENCE.md`.

---

## Isolation model

The product has three primary isolation levels:

1. **Tenant**: enterprise/customer account boundary.
2. **Workspace**: operational boundary inside a tenant.
3. **Actor/user**: private memory boundary inside a workspace.

Where it is enforced:

- Gateway: requires `x-workspace-id` and uses a tenant claim in the bearer token.
- Workspace registry: workspaces are explicit tenant resources under
  `workspaces[tenant_id][workspace_id]`; legacy prompt/MCP/member config is
  migrated into that model on write/list.
- Memory service: rejects requests missing `tenant_id`/`workspace_id`.
- Memory service private-tier RBAC: `preferences` and `stm` use
  `actor_user_id`/`actor_role`; ordinary users can only access their own private
  memory (`admin`, `owner`, `system`, `service` are privileged). `semantic` is
  shared workspace knowledge. The legacy `wm` and `graph` memory tiers were
  removed (see "Memory tiers, canonical JSON data, and bitemporal lifecycle").
- Framework adapter: can be configured to refuse read/write when scoping is
  disabled (feature flag).
- Governance layer: workspace membership, RBAC, quota enforcement, token usage
  accounting, encrypted workspace secrets, and MCP tool policy sit on top of the
  data isolation model.

---

## Parallel multi-agent

`MultiAgentRuntime` supports:

- `sequential`: deterministic safe default
- `parallel`: thread pool execution

Engineering requirements for parallel mode:

- Trace collector must be thread-safe.
- Memory HTTP client must not share a single `requests.Session` across threads.

The framework enforces these by:

- Recording spans via a locked `TraceCollector`.
- Cloning `MemoryClient` per agent runtime.

---

## Dynamic orchestration (TaskGraph)

`MultiAgentRuntime` is intentionally a low-level “broadcast” primitive (same
query fan-out to multiple agents). For real collaboration, this repo adds a
dynamic **TaskGraph orchestrator**:

- Coordinator (LLM) emits a **TaskGraph JSON** program (DAG)
- Executor validates the DAG and runs tasks with optional parallel groups
- Each step can persist an **artifact**
- Executor also persists **Task Run snapshots** (a Markdown checklist) so UIs
  can show progress as tasks move `pending → running → done`
- Final output is deterministic: it is taken from `final.task_id`

### Task state belongs to the runtime, NOT to a memory tier

Task progress, step-mode state, SOP state, and plan snapshots are **agent runtime
state**, not memory. There is no `wm` (working memory) memory tier: the 3-tier
refactor removed it (code, storage, context lanes, and stats keys). The historical
Python orchestrator (`agent_memory_framework/orchestrator.py`) still passes
`tier="wm"` for artifacts/snapshots, which the Rust service now rejects with 422.
The replacements are:

- **Rust `amf-task-graph`** (`sdk-compat/amf-task-graph`) persists task artifacts and
  Task Run snapshots to **local task-run JSON files** instead of memory `wm`, so
  orchestration progress never pollutes `semantic` recall.
- **Built-in Agent step-mode state** (in AMF's own Agent runtime, `crates/amf-agent`)
  lives in conversation session metadata / checkpointers.
- Customer agents that keep their own task state should use their own
  session store, checkpointer, or skills — not a memory tier.

`workflows/AUTO_TASK_GRAPH.md` holds markdown-first coordinator instructions.
The Python runner entrypoint (`python scripts/run_task_graph.py --message "..."
--tenant-id t1 --workspace-id ws1`) is part of the frozen original Python source
(`agent_memory_framework/`), preserved read-only for reference; the supported Rust
binary is `amf-task-graph`.

---

## Memory tiers, canonical JSON data, and bitemporal lifecycle

### Three tiers only

| Tier | Scope | Record shape (`data`, strict fixed keys) |
| --- | --- | --- |
| `preferences` | Actor-private, upsert by `(user_id, key)` | **11 keys**: `key`, `value`, `type`, `user_id`, `valid_from`, `valid_until`, `recorded_at`, `created_at`, `updated_at`, `expires_at`, `entry_id` |
| `semantic` | Workspace-shared | **15 keys**: `text`, `category`, `tags`, `importance`, `source`, `user_id`, `occurred_at`, `valid_from`, `valid_until`, `recorded_at`, `created_at`, `expires_at`, `supersedes`, `relationship`, `entry_id` |
| `stm` | Actor-private | **15 keys**: `summary`, `content` (= `summary`), `covers_from_turn`, `covers_to_turn`, `round_id`, `conversation_id`, `key_points`, `occurred_at`, `occurred_from`, `occurred_to`, `recorded_at`, `created_at`, `expires_at`, `relationship`, `entry_id` |

- Input is flexible (plain `content`, string/partial `data`, `metadata` fields, legacy
  top-level fields, synonyms); output `data` is strict, fixed-field, and byte-identical
  across `profile=simple` and `profile=byrag`.
- Shared schema and helpers: `crates/amf-contract/src/lib.rs` (`WriteRequest`, etc.) and
  `crates/amf-memory-core/src/canonical.rs` (constants `PREFERENCES_DATA_KEYS`,
  `SEMANTIC_DATA_KEYS`, `STM_DATA_KEYS`, salvage, filters).
- Full schema tables and JSON examples: `docs/API_REFERENCE.md`
  ("Memory tiers and canonical `data` schemas").

### Removed: `wm` and `graph` memory tiers

- `wm` (working memory) and `graph` (`kg_relations` text-triple memory lane) are removed
  from code, storage, context lanes, stats keys, and docs.
- `POST /v1/memory/write` with `tier: "wm"`/`"graph"` or `target: "wm"`/`"graph"`,
  `POST /v1/memory/read` with `tier: "wm"`/`"graph"`, and `POST /v1/memory/search` with
  explicit `tiers` containing `"wm"`/`"graph"` return **HTTP 422** (`"Unsupported tier: wm"`
  / `"Unsupported tier: graph"`). They are never silently stored into `stm` or `semantic`.
- `task_id` is still accepted on request bodies for JSON-deserialization backward
  compatibility, but only as an optional metadata tag — never routed to a `wm` tier.
- Legacy pre-existing `wm/` or `graph/` files on disk (or rows in an older upstream
  `byrag-mem`) never appear in `/read`, `/search`, `/retrieve`, `/context`, `/get`, or
  `/stats`.
- `stats` reports only `preferences`, `semantic`, `stm`, `ltm` (= `preferences +
  semantic`), `entries` (total canonical entries), and `file_first`; the keys `wm`,
  `knowledge_graph`, and `graph_enabled` are gone.

**What replaced them:**

- **Task state / step-mode / SOP / plan progress** → skills / agent runtime session state
  and checkpointers (in AMF: built-in Agent step-mode state in conversation session
  metadata; `amf-task-graph` task artifacts/snapshots in local task-run JSON files).
- **Entity-to-entity relationships** → the optional nullable `relationship` field
  `{"subject", "relation", "object"}` on each `semantic` or `stm` record (input aliases
  `obj`, `predicate`, `rel`; canonical predicate normalization; `relation` defaults to
  `related_to` when blank; queryable with `entity` / `relation` search filters). No
  separate `kg_relations` list exists anymore.
- **Not removed:** BY_RAG's *document* Neo4j knowledge graph (knowledge graph over
  ingested documents, surfaced as `graph_context` on BY_RAG `/api/retrieve`) is a
  separate document-QA product capability. AMF's optional `AGENT_MEMORY_BYRAG_DOCS_*`
  document fanout is independent of memory tiers and stays unchanged.

### Bitemporal model

Two time axes are tracked on every record:

- **System record time** — `recorded_at` (and `updated_at` on preferences; `created_at`
  preserved across preference upserts). Stamped by the server when written.
- **Event / valid time** — `occurred_at` (when the event actually happened; unknown stays
  `null`, never fabricated), `occurred_from` / `occurred_to` (span of the conversation
  chunk covered by an `stm` summary), and `valid_from` / `valid_until` (business
  rule/state effective window on `preferences`/`semantic`).
- Timestamps are emitted as strict `YYYY-MM-DDTHH:MM:SSZ` (UTC, second precision). Input
  accepts RFC3339/ISO8601 with `Z` or offset and positive numeric Unix epoch seconds.
- **Query-time point-in-time filters** (independent): `as_of` = *"what did we know at T?"*
  (`recorded_at <= as_of`); `valid_at` = *"what was true at event time T among what we
  know?"* (occurrence start `<= valid_at`, `valid_from <= valid_at < valid_until`).
  Example: an incident that happened yesterday 23:40 but was recorded today is excluded by
  `as_of = yesterday 23:59` but included by `valid_at = yesterday 23:59`.

### Lifecycle

- **Default reads exclude** TTL-expired entries (all 3 tiers) and superseded entries
  (`metadata.superseded_by` non-empty; re-included only with `include_superseded: true`).
  Default reads do not filter on `valid_from`/`valid_until`.
- **`supersedes`**: marks target entries with `metadata.superseded_by = <new entry_id>`
  (persisted to disk, survives restart and index rebuild); non-existent targets are
  ignored; cross-user private targets are rejected atomically with **403** before any
  mutation; response `data.superseded` lists actual superseded ids.
- **`auto_supersede`** (default `false`): when `true` on `semantic` and the relation is
  single-valued (`hosted_in`, `deployed_in`, `reports_to`, `belongs_to`), automatically
  supersedes active entries in the same workspace with the same `subject` + `relation`
  but a different `object`. Multi-valued relations (`depends_on`, `calls`, `uses`, ...)
  are never auto-superseded.
- **`exclude_recent_turns`**: on `/read` `stm`, `/retrieve` `queries[]`, and `/context`,
  keeps entries with `covers_to_turn <= max_turn - N`, falling back to skipping the newest
  N items when turn metadata is absent.
- **Tolerant salvage** ("宽容容错清洗策略"): memory text is ALWAYS preserved; malformed
  LLM-extracted fields are repaired (default/`null`) and flagged with
  `metadata.format_repaired = true` + `metadata.format_notes`. Hard 422 is reserved for
  removed tiers, truly nothing to store, malformed JSON / missing scope, and invalid
  `as_of`/`valid_at` query formats.
- **Over-fetch buffer**: backends over-fetch `max(limit*5, limit+50)` (cap 500) candidates
  before post-filtering so filtered queries still return up to `limit`/`top_k` items.

### `/context`: stable prefix vs dynamic block

- `stable_prefix` = `## User Preferences` only, deterministically sorted by `key`
  ascending (upsert-only → changes only when a preference actually changes). Truly
  cache-stable across turns.
- `dynamic_context` = `## Relevant Semantic Facts` (query-ranked) then
  `## Recent Conversation Memory` (non-overlapping STM chunk summaries, oldest → newest,
  filtered by `exclude_recent_turns`).
- `content` = legacy combined `system_prompt` + `Memory Use Rules` + `stable_prefix` +
  `dynamic_context` (subject to `max_chars`).
- `prefix_stable` is `true` only when `!degraded && !truncated && include_sources == false`
  and `content` contains no query-ranked `semantic` lane and no `stm` lane.
- `include_graph`, `include_wm`, and `graph_top_k` on `ContextRequest` are legacy
  accepted-and-ignored — `/context` never fetches `wm`/`graph` lanes.
- STM summaries are chunk-frozen, non-overlapping, append-only blocks (`[1..5]`,
  `[6..10]`, `[11..15]`) written by distill, which keeps append-only history Prefix Cache
  friendly.
- The built-in Agent runtime (`crates/amf-agent`) runs a 3-phase lifecycle: `initial`
  (recall `preferences` + `semantic`) → `steady` ×N (reuse stable block; re-read only
  sorted `preferences`; no per-turn `semantic`/`stm` re-fetch) → `compact` (on sliding
  window `AGENT_GATEWAY_HISTORY_ROUNDS` trim / context rebuild: recall `preferences` +
  `semantic` + `stm` with `exclude_recent_turns` = retained verbatim turns) → `steady`.
  This policy lives in the Agent runtime, not in the public `/context` API.

### Embeddings and derived indexes

- **Simple profile (`profile=simple`)**: canonical Markdown truth + SQLite FTS index (and
  optional pgvector vectors). The legacy Python `wm/` and `graph/` storage directories
  are ignored.
- **BY_RAG profile (`profile=byrag`)**: AMF still fronts upstream `byrag-mem` but
  normalizes its responses to the same 3-tier canonical shapes (dropping non-canonical
  `wm`/`graph` hits and stats keys, never sending `wm`/`graph` upstream).
- BY_RAG document Neo4j knowledge graph (document QA) is separate and not affected.

---

## Product Boundary Notes

- The Memory Service is a data plane. It does not expose agent or external tool
  discovery endpoints.
- External MCP belongs to tenant/workspace configuration used by the reference
  runtime or by customer-owned agents. It is not core memory storage.
- Tenant/reference chat does not inherit deployment-global MCP servers or plugin
  tools by default. Operator/global fallback must be explicitly enabled for
  trusted demos.
- The built-in `DemoAgent` is a test/reference runtime. Customer agents can
  integrate via SDK, REST, or an MCP facade without subclassing it.
- Async distillation runs outside the chat request path. Chat latency should not
  wait on memory extraction.

## Removed storage paths

Multi-backend storage (Redis/Faiss/Neo4j "heavy stack") and the old
all-in-one `agent_memory_system.py` module have been removed. The supported
runtime is File-First only (Markdown truth + derived indexes).

For product usage, prefer:

- Memory service: `agent_memory_service/app.py:create_app`
- Gateway: `agent_runtime/product/agent_gateway.py`

For memory persistence/search, prefer the File-First endpoints documented in:

- `docs/API_REFERENCE.md`

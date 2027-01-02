# Configuration Reference

This document is the authoritative reference for environment variables and
runtime feature flags.

If you are just trying to run the system locally, start with:

- `docs/SERVICE_OPERATIONS.md`

---

## Conventions

- **Gateway** = `agent_runtime/product/agent_gateway.py`
- **Memory service** = `agent_memory_service/app.py`
- **SDK/framework flags** = `agent_memory_framework/feature_flags.py`

---

## Ports and default URLs

Recommended local defaults:

- Gateway: `http://127.0.0.1:8080`
- Memory service: `http://127.0.0.1:8001`
- Embedding service: `http://127.0.0.1:7999`

Notes:

- `config/constants.py` contains older constant defaults (e.g. port 8000) and is
  kept as a low-level constants module for integration tests. Prefer the service
  app defaults and docs.

---

## Portal UI

- `NEXT_PUBLIC_SHOW_TOOL_TRACE` (`1`/`0`) — defaults to `0`. Keep MCP/tool-call
  traces hidden in ordinary chat. Set to `1` only when debugging agent tool
  routing in the portal.

---

## Gateway (Product layer)

### API key (optional)

- `AGENT_GATEWAY_API_KEY`
  - If set: gateway requires `x-api-key: <value>` for protected endpoints.
  - If unset: gateway does not enforce API key.

### Portal authentication and secret storage

- `AUTH_JWT_SECRET`
  - Required in production.
  - Must be a strong random value and must not use the development default.
- `AUTH_REFRESH_TOKEN_HASH_SECRET`
  - Required in production.
  - Used to HMAC refresh tokens before storage.
- `AUTH_REFRESH_TOKEN_TTL_S` (default: `2592000`)
  - Refresh token TTL in seconds.
- `PORTAL_SECRETS_KEY`
  - Required in production.
  - Encrypts tenant/workspace MCP secrets stored through the portal.
  - Must be distinct from `AUTH_JWT_SECRET`.

### Conversation retention

- `AGENT_CONVERSATION_TTL_SECONDS` (default: `86400`)
  - TTL for gateway conversation store (Redis). Used by
    `agent_runtime/product/agent_gateway.py`.

### Memory service URL

The gateway uses `config/agent_config.py` (`MEMORY_SERVICE_URL`, default
`http://127.0.0.1:8001`).

### Customer SDK / Gateway token

- `AGENT_MEMORY_GATEWAY_ACCESS_TOKEN`
  - Optional SDK convenience variable.
  - When set, `agent_memory_lib.MemoryClient` sends
    `Authorization: Bearer <token>` and `x-workspace-id` so customer-owned
    agents can call the scoped Gateway memory proxy.
  - Prefer this for customer applications. Do not distribute the internal
    `AGENT_MEMORY_SERVICE_API_KEY` to tenant applications.

### Reference runtime tools

- `AGENT_REFERENCE_RUNTIME_GLOBAL_TOOLS_ENABLED` (`1`/`0`, default: `0`)
  - Enables deployment-global plugin/MCP discovery for the built-in reference
    chat runtime.
  - Keep disabled in multi-tenant production. Tenant/workspace MCP configured
    in the portal remains available without this flag.
- `AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S` (default: `300`)
  - Cache TTL for reference-runtime MCP tool discovery.

---

## Full-chain control plane (Gateway)

This feature exposes process-control endpoints.

### Enable/disable

- `FULL_CHAIN_CONTROL_ENABLED`
  - `1`: enable `/v1/full-chain/*`
  - otherwise: disabled

### RBAC headers (required)

For `/v1/full-chain/*` endpoints:

- `Authorization: Bearer <token>`
  - token must include a `tenant_id` claim
- `x-workspace-id: <workspace>`
- caller must be a platform admin

### Optional allowlists

- `FULL_CHAIN_CONTROL_ALLOWED_TENANTS='t1,t2'`
- `FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES='ws1,ws2'`

### Optional action allowlist

- `FULL_CHAIN_CONTROL_ALLOWED_ACTIONS='status,services,start,stop,logs,logs_stream,restart'`

### Runtime isolation (logs/pids)

When full-chain control is enabled, the gateway creates per-scope directories:

- Logs: `logs/full_chain/t_<tenant>__ws_<workspace>/`
- PIDs: `.runtime/full_chain/t_<tenant>__ws_<workspace>/`

---

## Framework feature flags

These flags exist so you can safely roll back runtime behavior without code
changes.

- `AGENT_MEMORY_ENABLE_PARALLEL` (default: `1`)
  - `1`: allow parallel multi-agent coordination.
  - `0`: force sequential.

- `AGENT_MEMORY_PARALLEL_WORKERS` (default: unset)
  - If set to a positive integer: caps ThreadPoolExecutor workers.

- `AGENT_MEMORY_ENABLE_SCOPING` (default: `1`)
  - Keep enabled for product use. Disabling scoping is only for narrow local
    tests.

FAISS is not part of the supported product runtime. Use SQLite FTS for local
keyword search and Postgres/pgvector for production semantic vector search.

---

## Memory service configuration

### Backend selection (File-First default)

- `AGENT_MEMORY_BACKEND` (default: `file_first`)
  - `file_first`: Markdown truth + SQLite FTS derived index

Note: the service only supports the File-First backend.

### Internal service key

- `AGENT_MEMORY_SERVICE_API_KEY` or `MEMORY_SERVICE_API_KEY`
  - Memory Service requires `x-agent-memory-service-key`.
  - Required in production.
  - The gateway, worker, and trusted SDK clients must use the same value.
- `AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV` (`1`/`0`, default: `0`)
  - Allows running Memory Service without an internal key only in non-production
    local development.
  - Do not set in production. `/v1/memory/status` and all `/v1/memory/*`
    endpoints use the same internal-key check.
- `AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR` (`1`/`0`, default: `0`)
  - Opt-in for explicitly configured trusted backend-to-backend sync that needs
    the server-derived `admin` actor role. Never enable in production.
  - Client-supplied `actor_user_id`, `actor_role=service|admin|system` are
    rejected on every route; gateway JWT tenant/workspace/actor fields always
    override request body values.

### File-First storage

- `AGENT_MEMORY_FILE_ROOT` (default: `~/.agent_memory_service/workspaces`)
  - Workspace data lives under `t_<tenant>__ws_<workspace>/`

### Derived index controls

- `AGENT_MEMORY_INDEX_REBUILD_ENABLED`
  - `1`: enable `POST /v1/memory/index/rebuild`
  - otherwise: rebuild endpoint is disabled

- `AGENT_MEMORY_INDEX_AUTO_REBUILD` (default: off)
  - `1`: enable optional auto-healing for the derived SQLite FTS index.
  - This does not change the source of truth (Markdown). It only rebuilds the derived index.

- `AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_FAILURE` (default: off)
  - `1`: when search detects a corrupted/uninitialized index, rebuild once and retry the query.

- `AGENT_MEMORY_INDEX_AUTO_REBUILD_ON_STALE` (default: off)
  - `1`: when index is detected as stale (typically due to manual Markdown edits), trigger a background rebuild.

- `AGENT_MEMORY_INDEX_AUTO_REBUILD_FAILURE_BACKOFF_S` (default: `60`)
  - Minimum seconds between repeated rebuild attempts on failures (prevents rebuild storms).

- `AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_COOLDOWN_S` (default: `600`)
  - Minimum seconds between stale-triggered background rebuild attempts.

- `AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_CHECK_INTERVAL_S` (default: `30`)
  - Minimum seconds between filesystem mtime scans to decide staleness.

- ~~`AGENT_MEMORY_GRAPH_ENABLED`~~ — **removed / ignored.** It used to enable best-effort
  Neo4j derived graph ingestion for `kg_relation` entries (the `graph` memory tier).
  The `graph` memory tier was removed; entity relationships now live inside `semantic` /
  `stm` records via the inline `relationship` field (`{subject, relation, object}`).
  Setting this variable has no effect. (BY_RAG's document Neo4j knowledge graph is a
  separate document-QA capability and is unaffected.)

### Removed legacy configuration keys (3-tier refactor)

These keys belonged to the removed `wm` (working memory) and `graph` (`kg_relations`)
memory tiers. They are deprecated and **ignored**; keep them out of new deployments.

| Key | Was | Now |
| --- | --- | --- |
| `AGENT_MEMORY_GRAPH_ENABLED` | Enable Neo4j derived graph ingestion for `kg_relation` (graph memory tier) | Ignored — `graph` memory tier removed; use `relationship` inside `semantic`/`stm` |
| `AGENT_MEMORY_WM_TTL_S` / `wm_ttl_s` (request field) | TTL for working-memory entries | Not supported — `wm` tier removed (HTTP 422 `Unsupported tier: wm`) |
| `MEMORY_DISTILL_GRAPH_MIN_CONFIDENCE` | Minimum confidence for distilled `kg_relations` triples | Removed — distill no longer emits `kg_relations`; relationships are extracted inside `semantic_facts[].relationship` / `stm_summary.relationship` |
| `AGENT_MEMORY_GRAPH_TOP_K` / `graph_top_k` (request field) | Number of graph-tier hits to include in `/v1/memory/context` | Legacy accepted-and-ignored on `ContextRequest` |
| `include_graph` / `include_wm` (request fields) | Include graph / working-memory lanes in `/v1/memory/context` | Legacy accepted-and-ignored — never fetch `wm`/`graph` lanes |
| `task_id` (request field) | Route working-memory reads/writes | Legacy optional metadata tag only; never routed to a `wm` tier |

### Canonical 3-tier memory configuration notes

- Supported memory tiers are **exactly** `preferences`, `semantic`, `stm`
  (`POST /v1/memory/write|read` with `tier: "wm"`/`"graph"`, or `/search` with explicit
  `tiers` containing `"wm"`/`"graph"`, return HTTP 422 `Unsupported tier: ...`).
- `stats` reports only `preferences`, `semantic`, `stm`, `ltm` (`preferences + semantic`),
  `entries` (total canonical entries), and `file_first`; the keys `wm`,
  `knowledge_graph`, and `graph_enabled` are gone.
- Optional per-request lifecycle/bitemporal params (not env vars): `as_of`, `valid_at`,
  `include_superseded`, `exclude_recent_turns`, `supersedes`, `auto_supersede`, `ttl_s`.
- Format validator script: `scripts/validate_amf_memory_format.py`
  (`AMF_BASE_URL` default `http://127.0.0.1:18080`; key from `MEMORY_SERVICE_API_KEY` /
  `AGENT_MEMORY_SERVICE_API_KEY`).

### pgvector semantic index

- `AGENT_MEMORY_VECTOR_ENABLED` (`1`/`0`)
  - Enables semantic vector indexing/search.
- `AGENT_MEMORY_VECTOR_BACKEND`
  - Set to `pgvector` for production.
- `AGENT_MEMORY_PGVECTOR_DSN`
  - Postgres DSN with pgvector extension available.
- `AGENT_MEMORY_PGVECTOR_TABLE` (default: `agent_memory_vectors`)
  - Vector table name.
- `AGENT_MEMORY_PGVECTOR_DIM`
  - Embedding dimension. Must match the embedding model output.
- `AGENT_MEMORY_VECTOR_ASYNC_INDEX` (`1`/`0`)
  - Keeps vector indexing off the write request path when enabled.

### Required per-request fields

The canonical memory service API requires these fields at the top level for
`/v1/memory/write`, `/v1/memory/search`, `/v1/memory/read`,
`/v1/memory/get`, `/v1/memory/stats`, and `/v1/memory/index/rebuild`:

- `tenant_id`
- `workspace_id`

### Embedding service

- `EMBEDDING_SERVICE_URL` (default: `http://127.0.0.1:7999/v1/embeddings`)
- `EMBEDDING_PROVIDER` (default: `local`) - `local` uses `EMBEDDING_SERVICE_URL`, `azure` uses `AZURE_EMBEDDING_*`
- `AZURE_EMBEDDING_BASE_URL` - Azure OpenAI-compatible base URL (should end with `/openai/v1/`)
- `AZURE_EMBEDDING_API_KEY` - API key for Azure embeddings endpoint
- `AZURE_EMBEDDING_DEPLOYMENT` - embedding deployment name (e.g. `text-embedding-3-small`)
- `EMBEDDING_MODEL_NAME` (default: `qwen3-embedding-0___6b`)
- `EMBEDDING_DIMENSION` (default: `1024`)

### Redis

- `REDIS_HOST` (default: `localhost`)
- `REDIS_PORT` (default: `6379`)
- `REDIS_DB` (default: `0`)

### Neo4j

- `NEO4J_URI` (default: `bolt://localhost:7687`)
- `NEO4J_USER` (default: `neo4j`)
- `NEO4J_PASSWORD`

Notes:

- When `AGENT_MEMORY_BACKEND=file_first`, Redis/embeddings/Neo4j are optional.
- Redis/embeddings/Neo4j are never required for basic File-First operation.

---

## LLM provider selection

The framework supports selecting the LLM provider via config or environment.

Supported modes:

- Azure OpenAI
- OpenAI-like (OpenAI-compatible API gateways)

API style:

- `OPENAI_API_STYLE` (`auto`/`responses`/`chat`, default: `auto`)
  - `auto`: prefer Responses API and fall back to Chat Completions only when the
    provider clearly does not support Responses.
  - `responses`: force Responses API and fail if unavailable.
  - `chat`: force Chat Completions. Use this for OpenAI-compatible gateways that
    only expose `/chat/completions`.
- `AZURE_OPENAI_API_STYLE`
  - Optional Azure-specific override. Falls back to `OPENAI_API_STYLE` or
    `LLM_API_STYLE`.
- `LLM_API_STYLE`
  - Optional fleet-wide fallback for components that do not have a more specific
    API-style override.

See `docs/USER_GUIDE.md` for wiring examples.

### Context planner LLM

The optional context planner can use a cheaper model to decide which memory
tiers should be recalled before the main LLM call.

- `CONTEXT_PLANNER_ENABLED` (`1`/`0`, default: `0`)
- `CONTEXT_PLANNER_PROVIDER` (`openai-like`/`azure`, default: `openai-like`)
- `CONTEXT_PLANNER_MODEL`
- `CONTEXT_PLANNER_OPENAI_BASE_URL`
- `CONTEXT_PLANNER_OPENAI_API_KEY`
- `CONTEXT_PLANNER_OPENAI_API_STYLE` (`auto`/`responses`/`chat`)
  - Optional planner override; falls back to `OPENAI_API_STYLE`/`LLM_API_STYLE`.
- `CONTEXT_PLANNER_AZURE_OPENAI_ENDPOINT`
- `CONTEXT_PLANNER_AZURE_OPENAI_API_KEY`
- `CONTEXT_PLANNER_AZURE_OPENAI_DEPLOYMENT`
- `CONTEXT_PLANNER_AZURE_OPENAI_API_VERSION`

### TypeSafe (Jev) decision model

The product can use TypeSafe's Jev System One model for structured decisions
instead of asking a general LLM to emit JSON and parsing it back. It is fully
opt-in: without `TYPESAFE_API_KEY` every decision point falls back to the
existing behavior (LLM planner, then static defaults; or the regex guardrails).

- `TYPESAFE_API_KEY` - enables the TypeSafe client when set
- `TYPESAFE_BASE_URL` (default: `https://api.typesafe.ai`)
- `TYPESAFE_MODEL` (default: `jev-latest`)
- `TYPESAFE_TIMEOUT` (seconds, default: `5`)

Decision points that use it:

- **Context planner** (`agent_memory_framework/memory_runtime/context_planner_typesafe.py`):
  evaluates which memory tiers to include (Choice) and how much STM/semantic to
  retrieve (Score), in one parallel call. Falls back to the LLM planner, then to
  static defaults, when unavailable or below the confidence threshold.
  - `CONTEXT_PLANNER_TYPESAFE_MIN_CONFIDENCE` (default: `0.6`)

- **Distill persistence guardrail** (`agent_memory_framework/memory_runtime/memory_safety_typesafe.py`):
  answers Noul questions (is the memory durable, is it uncertain, is it grounded
  in the user's evidence) to decide whether a distilled memory may persist.
  Falls back to the regex heuristics in `memory_safety.py`.
  - `MEMORY_SAFETY_TYPESAFE_ENABLED` (`1`/`0`, default: `0`)
  - `MEMORY_SAFETY_TYPESAFE_PERSIST_MIN` (default: `0.8`)
  - `MEMORY_SAFETY_TYPESAFE_UNCERTAIN_MIN` (default: `0.7`)
  - `MEMORY_SAFETY_TYPESAFE_GROUNDED_MIN` (default: `0.6`)

## Workspace MCP

Tenant/workspace MCP configuration is stored through portal APIs, not process
environment variables in normal multi-tenant use.

- Portal secrets are encrypted with `PORTAL_SECRETS_KEY`.
- Config should reference secrets as placeholders, for example
  `${CONTEXT7_API_KEY}`.
- Remote HTTPS MCP servers are the customer self-service path.
- Local stdio MCP is operator-only and requires explicit backend allowlists.
- Secret placeholders are allowed in env/header values. Workspace stdio args may
  not contain secret placeholders; pass secrets through env/header fields so
  they can be stored encrypted and kept out of process command lines.

Tenant/workspace MCP safety flags:

- `AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS`
  - Comma-separated allowlist for portal-configured HTTP MCP hosts.
  - Default allowlist includes Context7, Neon, and Supabase MCP hosts.
  - Supports exact hosts and wildcard/domain suffix entries such as
    `*.example.com` or `.example.com`.
- `AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE` (`1`/`0`, default: `0`)
  - Allows private or non-HTTPS MCP URLs only for trusted operator deployments.
  - Keep disabled in hosted multi-tenant production.
- `AGENT_WORKSPACE_MCP_STDIO_ENABLED` (`1`/`0`, default: `0`)
  - Allows portal-configured workspace stdio MCP only when explicitly enabled.
  - Hosted multi-tenant deployments should keep this disabled and use HTTP MCP.
- `AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS`
  - Required when workspace stdio is enabled.
  - Comma-separated command names or absolute paths. Path entries are resolved
    canonically; an attacker cannot bypass the allowlist with a different path
    that happens to share an allowed basename.
- `AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK` (`1`/`0`, default: `0`)
  - Allows a tenant workspace with no MCP config to inherit operator/global MCP
    env configuration.
  - Keep disabled in production multi-tenant SaaS unless the deployment is a
    trusted single-tenant/operator demo.

Legacy/operator MCP env variables:

- `AGENT_MEMORY_MCP_SERVERS`
- `AGENT_MEMORY_MCP_STDIO`
- `MCP_ENABLED`
- `MCP_STDIO_COMMAND`
- `MCP_STDIO_ARGS`
- `MCP_NAMESPACE`

Use these only for trusted operator-managed runtimes.



## Async Memory Distillation

The gateway does not run automatic memory distillation inside `/v1/chat`. After a successful assistant turn it only enqueues a Redis job; the Rust `amf-distill-worker` binary (and, in the frozen Python original, `scripts/memory_distill_worker.py`) consumes that job and writes durable `stm` chunk summaries, `semantic` facts, and `preferences`. This keeps user-visible latency isolated from extraction, LLM validation, and memory-store failures.

**Distill output schema (`DistillResult`)** — only three keys:

- `stm_summary`: `{summary, final_answer (= summary), covers_from_turn?, covers_to_turn?, key_points, occurred_from?, occurred_to?, relationship}` — written as one **immutable, append-only, non-overlapping chunk summary** over the current delta turn range (`[1..5]`, `[6..10]`, `[11..15]`), never an overlapping rolling summary.
- `semantic_facts[]`: `{text, category, tags, importance, occurred_at, valid_from, valid_until, relationship}` — written with `source: "distill"` and `auto_supersede: true` (single-valued relations only: `hosted_in`, `deployed_in`, `reports_to`, `belongs_to`).
- `preferences[]`: `{key, value (native JSON), confidence, valid_from?, valid_until?}` — written as `preferences` upserts.
- There is **NO** `kg_relations` list and **NO** `wm` output list. Relationships are captured inside `semantic_facts[]` / `stm_summary` via the optional nullable `relationship` field (preferring `null` over guessing).
- The job store summary's `written` and `candidate_counts` contain only `"stm"`, `"semantic"`, `"preferences"` (no `"graph"` key).

Environment variables:
- `MEMORY_DISTILL_ENABLED` (`1`/`0`) — enables gateway enqueueing and the worker. Docker compose defaults this to `1`; set it to `0` only when you intentionally want no automatic distillation.
- `MEMORY_DISTILL_EVERY_N_ROUNDS` (integer) — enqueue cadence by completed assistant turns. Defaults to `1`.
- `MEMORY_DISTILL_PROVIDER` (`openai-like`/`azure`) — optional worker override; falls back to `LLM_PROVIDER`.
- `MEMORY_DISTILL_MODEL` — optional worker model/deployment override; falls back to `OPENAI_MODEL` or `AZURE_OPENAI_DEPLOYMENT`.
- `MEMORY_DISTILL_OPENAI_API_STYLE` (`auto`/`responses`/`chat`) — optional worker override; falls back to `OPENAI_API_STYLE`/`LLM_API_STYLE`.
- `MEMORY_DISTILL_TIMEOUT_S` (seconds) — per-provider-call timeout for the background worker. Defaults to `45`.
- `MEMORY_DISTILL_SEMANTIC_MIN_IMPORTANCE` — minimum `importance` for a distilled semantic fact to be written (default `0.6`).
- `MEMORY_DISTILL_STORE_PREFERENCES` (`1`/`0`) — defaults to `1`. Preference writes are still evidence-gated and must be grounded in the user's own message.
- `MEMORY_DISTILL_PREFERENCE_REQUIRE_CONFIRMATION` (`1`/`0`) — defaults to `0`. Set to `1` only when the deployment wants a manual confirmation step for preference writes.
- `MEMORY_DISTILL_PREFERENCE_MIN_CONFIDENCE` (default `0.8`) — minimum confidence for distilled preferences.
- ~~`MEMORY_DISTILL_GRAPH_MIN_CONFIDENCE`~~ — **removed** (no `kg_relations` output anymore).

## Built-in Agent memory lifecycle and Prefix Cache

- `AGENT_GATEWAY_HISTORY_ROUNDS` (default `10`) — sliding-window size (rounds) of verbatim conversation history kept by the built-in Agent runtime (`crates/amf-agent`). When history trimming drops older turns, the runtime enters the `compact` phase and recalls `preferences` + `semantic` + `stm` with `exclude_recent_turns = AGENT_GATEWAY_HISTORY_ROUNDS`, so STM summaries replace trimmed turns without duplicating the retained verbatim turns.
- Three-phase lifecycle (inside AMF's own Agent runtime, not public `/v1/memory/context`): `initial` (first turn: recall `preferences` + query-relevant `semantic`) → `steady` ×N (re-emit only deterministic sorted `preferences`; no per-turn `semantic` search / `stm` read; STM is still distilled asynchronously in the background) → `compact` (window trim / rebuild: `preferences` + `semantic` + `stm` with `exclude_recent_turns`) → `steady` …
- `/v1/memory/context` returns `stable_prefix` (preferences only, sorted by key), `dynamic_context` (semantic + STM), `content`, `messages`, `prefix_stable`, `prompt_chars`, `backend_calls`, `degraded`, `state`. `prefix_stable` is `true` only when `!degraded && !truncated && !include_sources` and `content` contains no semantic and no STM lane.

## Preference Persistence

Automatic preference extraction is handled by async distillation rather than the chat request path. The worker may persist a preference automatically when it is grounded in the user's own message and passes safety filters. Manual confirmation is an optional deployment mode, not the product default.

Environment variable:
- `PREFERENCE_REQUIRE_CONFIRMATION` (`1`/`0`) — controls explicit pending-preference confirmation handling. Defaults to `0`; set it to `1` for deployments that require manual preference approval.

---

## BY_RAG integration (memory backend, document fanout & enterprise account sync)

All BY_RAG integration features are **opt-in**. `simple` runs standalone. Either profile can enable document search, reviewed fact publication and account sync independently. See the [agent integration guide](AGENT_EVIDENCE.zh-CN.md).

All `AGENT_MEMORY_BYRAG_*` variables are supported in `docker-compose.rust.yml` and `docker-compose.rust.prod.yml` (`memory` and `gateway` services) and documented in `env.full.example` and `.env.rust.example`.

### 1. Memory backend (`profile=byrag` → `byrag-mem`)

| Env variable | Default | Range / clamp | Behavior & security notes |
|---|---|---|---|
| `AMF_PROFILE` / `AGENT_MEMORY_BACKEND` | `simple` / `file_first` | `simple` \| `byrag` / `file_first` \| `byrag_http` | Set `byrag` + `byrag_http` to delegate memory to BY_RAG `byrag-mem`. `simple` uses local Markdown + SQLite FTS. |
| `AGENT_MEMORY_BYRAG_BASE_URL` | unset (required for `byrag`) | URL string | Base URL of **`byrag-mem`** (e.g. `http://byrag-mem:8010`), **not** `byrag-rag` `/api/query`. |
| `AGENT_MEMORY_BYRAG_SERVICE_KEY` | falls back to `AGENT_MEMORY_SERVICE_API_KEY` / `MEMORY_SERVICE_API_KEY` | secret string | Sent as `x-agent-memory-service-key` to `byrag-mem`. Never forwarded with end-user JWTs; redacted from logs. |
| `AGENT_MEMORY_BYRAG_TIMEOUT_MS` | `7500` | ms | Per-call HTTP timeout to `byrag-mem` (never below explicit `timeout_ms + 2000` network margin). |
| `AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS` | `2700` | clamped 300..=3000 | Total retrieval budget for `/v1/memory/context` fan-out/retrieve (`AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS`). |
| `AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED` | `true` | bool (`1/true/yes/on` vs `0/false/no/off`) | Set `false` to force per-tier fan-out instead of batch `/v1/memory/retrieve` (`/health` reports `retrieve: "fanout"` with HTTP 200 when upstream is healthy). |
| `AGENT_MEMORY_BYRAG_FAIL_OPEN_SEARCH` / `AGENT_MEMORY_BYRAG_FAIL_OPEN_READ` | `true` | bool | Only fail-open on network/5xx errors — **`401` and `403` (including BY_RAG tenant allow-list rejection) are always propagated fail-closed**. |

### 2. Document fanout (`AGENT_MEMORY_BYRAG_DOCS_*` — off by default)

Fanout runs **only** when `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED` is truthy **AND** `AGENT_MEMORY_BYRAG_DOCS_URL` is non-empty **AND** `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` is non-empty. Empty strings (including compose defaults `${VAR:-}`) keep fanout safely off.

| Env variable | Default | Range / clamp | Behavior & security notes |
|---|---|---|---|
| `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED` | `false` | `1/true/yes/on` | Master switch for document fanout on `/v1/memory/context` and `/v1/memory/retrieve`. |
| `AGENT_MEMORY_BYRAG_DOCS_URL` | unset (`""`) | URL (trailing `/` stripped) | Base URL of **`byrag-rag`** (e.g. `http://byrag-api:8000`). Search uses `POST /api/retrieve`. Citation checks use `POST /api/passage`. AMF does not request an answer from `/api/query`. |
| `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` | unset (`""`) | secret string | Sent as `X-Byrag-Tenant-Key`. Redacted in `Debug` formatting and never included in error responses or logs. Must match `byrag-rag` `BYRAG_TENANT_PROJECTION_KEY` (master key) or a per-tenant key in `BYRAG_TENANT_SERVICE_KEYS`. |
| `AGENT_MEMORY_BYRAG_DOCS_TIMEOUT_MS` | `2000` | clamped `100..=15000` ms | Per-request timeout budget (connect timeout capped at min(1500ms, timeout)). |
| `AGENT_MEMORY_BYRAG_DOCS_TOP_K` | `5` | clamped `1..=20` | `top_k` sent to `byrag-rag` `/api/retrieve` (request body key is `question`). |
| `AGENT_MEMORY_BYRAG_DOCS_GRAPH_ENABLED` | unset | bool | Pin graph-assisted document discovery. Memory always skips the graph. |
| `AGENT_MEMORY_BYRAG_DOCS_RERANK_ENABLED` | unset | bool | Pin document reranking. Setting either routing flag switches off the remote automatic channel selection. |
| `AGENT_MEMORY_BYRAG_GRAPH_WRITE_ENABLED` | `false` | bool | Enables the separate admin and service-only fact publication path using the tenant projection key and `AGENT_MEMORY_BYRAG_RAG_URL` with fallback to the docs URL. |
| `AMF_TRUST_DISTILLED_PROJECT_WRITES` | `false` | bool | Opt into automatic sharing of distilled facts. The default queues private candidates for confirmation. |

`source=auto` selects evidence by task. `source=memory` skips document retrieval even if configured. Store `memory-control.sqlite` in the persistent Rust runtime directory with restricted permissions. It contains review candidates, idempotency records, call metadata and outstanding cleanup jobs.

The gateway sends the following headers to BY_RAG.
- `X-Tenant-Id` ← AMF `tenant_id`
- `X-Workspace-Id` ← AMF `workspace_id`
- `X-Actor-User-Id` ← caller `actor_user_id` (for JWT callers strictly the authenticated `sub`; body overrides cannot spoof it).

### 3. User sync & deactivation bridge (`AGENT_MEMORY_BYRAG_USER_SYNC_*` — off by default)

Bridge is active **only** when `AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED` is truthy **AND** the resolved URL is non-empty **AND** `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` is non-empty.

| Env variable | Default | Range / clamp | Behavior & security notes |
|---|---|---|---|
| `AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED` | `false` | `1/true/yes/on` | Enables automatic push of `disable`/`enable` status changes to BY_RAG. **Does not** block local AMF disable when off or when BY_RAG is down (unless caller passes `"strict_byrag_sync": true`). |
| `AGENT_MEMORY_BYRAG_RAG_URL` | falls back to `AGENT_MEMORY_BYRAG_DOCS_URL` | URL (trailing `/` stripped) | Base URL of **`byrag-rag`** for `POST {URL}/api/tenant/sync/users`. |
| `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` | (shared with docs fanout) | secret string | Sent as `X-Byrag-Tenant-Key` on sync calls. BY_RAG accepts master key OR per-tenant key bound to the same `external_tenant_id`. Never logged. |
| `AGENT_MEMORY_BYRAG_USER_SYNC_TIMEOUT_MS` | `2000` | clamped `100..=15000` ms | Per-batch HTTP timeout for `/api/tenant/sync/users` (connect timeout capped at min(1500ms, timeout)). |

Bulk sync requests are chunked into batches of at most **500** users (matching BY_RAG's per-call limit) and are idempotent in BY_RAG, so retrying `/portal/v1/admin/byrag/sync-users` is safe.

### 4. Local user deactivation state (`portal_user_status`)

- Stored in a dedicated table `portal_user_status (username PRIMARY KEY, tenant_id, is_active, updated_at)` created via `CREATE TABLE IF NOT EXISTS` — **does not alter `portal_users` schema**, so existing DB files, `sdk-compat` tools and migrations remain untouched.
- Users without a row in `portal_user_status` are **active by default** (`is_active = true`).
- Disabling a user immediately (same transaction in `SqliteAuthStore`):
  - upserts `is_active = 0`;
  - sets `revoked = 1` on all `portal_refresh_tokens` for that username and revokes their `portal_refresh_families`.
- Checked on **every** protected request without a long-lived cache (direct indexed SQLite lookup in `spawn_blocking`, sub-millisecond):
  - Gateway JWT auth (`authenticate_principal_with_headers` → all `/v1/memory/*` and chat routes);
  - Portal JWT auth (`resolve_portal_identity` → `/portal/v1/me` and all `/portal/v1/*` routes);
  - Login (`/portal/v1/login`) and token refresh (`/portal/v1/token/refresh`).

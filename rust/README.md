# Agent-MemoryForge Rust Implementation

A complete Rust replacement for the Agent-MemoryForge Memory Service and Gateway, built on **Tokio + Axum**, modular crates, SQLite FTS5 + in-memory BM25/CJK index, and pooled `reqwest` clients.

The Python sources in this repository are left untouched. No tokens or passwords are stored in source files; all endpoints and credentials are read from environment variables or a TOML config file.

## Crates

| Crate | Responsibility |
|---|---|
| `crates/amf-contract` | Canonical request/response models, `{"status":"success","data":...}` envelope, `MemoryBackend` trait, tier/context constants |
| `crates/amf-index` | SQLite FTS5 (`bundled`) persistence, CJK unigram/bigram tokenizer, in-memory BM25 + trigram + pre-normalized vector search, `<!-- am:entry ... -->` parser |
| `crates/amf-memory-core` | File-first local backend (Markdown truth, O(1) cached line offsets, per-workspace async write locks, batched SQLite commits, RBAC, TTL WM, negative cache, optional vector RRF), `byrag_http` backend with batch `retrieve` + fallback, and A102 `ContextPlanner` |
| `crates/amf-clients` | Jina `/v1/embeddings` + `/v1/rerank` (Bearer auth, shared pool, SIMD NEON cosine + query vector cache), Nemotron Decision (`/decide`, single-flight semaphore, bounded 429 retry within one wall-clock budget), Muse chat/responses (`reasoning.effort="low"`), Qdrant (`/qdrant/collections/byrag_amf_memory`), Neo4j (`/neo4j/db/neo4j/tx/commit`) |
| `crates/amf-api` | Axum router, service-key + Bearer JWT (`portal` audience, `AUTH_JWT_SECRET`) auth, `x-workspace-id` enforcement, server-side tenant/workspace/actor injection, `memory_url` SSRF allowlist, bounded concurrency |
| `crates/amf-metrics` | Prometheus `/metrics`, JSON `/metrics.json`, p50/p95/p99 rolling latency and cache counters |
| `crates/amf-server` | `amf` binary (`clap` + `figment` TOML/env config), Criterion benchmark |

## Build & Test

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo bench -p amf-server --bench memory_bench
cargo run --release -p amf-server -- bench --iterations 2000
```

## Running

### Two first-class profiles: `simple` (default) and `byrag`

AMF ships as a single binary (`amf`) with two first-class deployment profiles selected by `--profile` or `AMF_PROFILE` (default: `simple`):

| Profile | Store / retrieval | External dependencies | Notes |
|---|---|---|---|
| `simple` | Local Rust file-first Markdown (`am:entry` blocks) + SQLite FTS5 (CJK unigram/bigram) + trigram/BM25; optional vector RRF when `AGENT_MEMORY_VECTOR_ENABLED=true` (default `false`) | None required. `DECISION_API_*`, Jina, and Muse env vars are all optional. | Zero BY_RAG / Qdrant / Neo4j dependency out of the box. Planner is disabled by default (`CONTEXT_PLANNER_ENABLED=false`); enable `CONTEXT_PLANNER_ENABLED=1` to opt into A102 `/decide` planning. |
| `byrag` | Remote BY_RAG memory service (`AGENT_MEMORY_BYRAG_BASE_URL`) | Requires `AGENT_MEMORY_BYRAG_BASE_URL` and `AGENT_MEMORY_BYRAG_SERVICE_KEY` (falls back to `AGENT_MEMORY_SERVICE_API_KEY` / `MEMORY_SERVICE_API_KEY`). | Startup probes `/v1/memory/status` and `/v1/memory/retrieve`. Uses 1 batch `/v1/memory/retrieve` HTTP call for `/v1/memory/context` when supported; falls back to <=4 concurrent per-tier calls on `404`/`501` or `AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED=false`. Reads/search fail open on transient/5xx/timeout errors (marking `degraded`), but propagate `401`/`403` auth errors verbatim. |

`AGENT_MEMORY_BACKEND` (`file_first` / `byrag_http`) is retained as a legacy alias. If both `AMF_PROFILE` / `--profile` and `AGENT_MEMORY_BACKEND` are set and conflict, `AMF_PROFILE` / `--profile` wins and AMF emits a warning log.

`GET /health`, `GET /readyz`, and `GET /v1/memory/status` all require authentication (`x-agent-memory-service-key` or gateway Bearer JWT; `/metrics` and `/metrics.json` remain unauthenticated for scraping). They expose `mode`, `profile`, `backend`, `degraded`, and real `checks` (`store`, `retrieve`, plus `fts`/`vector`/`decision` when applicable). `/v1/memory/status` keeps the `{"status":"success","data":...}` envelope and reports real capabilities only: `fts`, `vector`, `decision`, `vector_enabled`, `decision_model`, `storage_profile_dual_configured`, `file_root`, and `index_rebuild_required` on `simple`, and `delegated_capabilities` on `byrag` (Qdrant/Neo4j/rerank/vector are reported by upstream BY_RAG under `upstream`, not claimed by AMF). Unused `rerank*`/`llm*`/`embedding_model` (when vector is off) flags are not fabricated from env vars.

```bash
# Simple (default) - self-contained, zero external service dependencies
export MEMORY_SERVICE_API_KEY='<local-service-key>'
export AGENT_MEMORY_FILE_ROOT=/var/lib/amf/simple
./target/release/amf serve --profile simple --port 8001

# BY_RAG external store
export AGENT_MEMORY_BYRAG_BASE_URL=http://127.0.0.1:9000
export AGENT_MEMORY_BYRAG_SERVICE_KEY='<byrag-service-key>'
./target/release/amf serve --profile byrag --port 8001
```

### Migrating from `simple` to `byrag`

Both profiles use the same API contract, `<!-- am:entry ... -->` Markdown entries, and relative `path:line` coordinates.

1. Keep Markdown truth: BY_RAG stores workspace files under `<TENANT_DATA_ROOT>/<tenant_id>/<workspace_id>/`, while AMF `simple` stores them under `<AGENT_MEMORY_FILE_ROOT>/t_<tenant>__ws_<workspace>/` with identical relative paths (`preferences/<user>.md`, `stm/<user>/<conv>.md`, `memory/YYYY-MM-DD.md`, `graph/relations/YYYY-MM-DD.md`).
2. Copy workspace Markdown directories into BY_RAG's `TENANT_DATA_ROOT/<tenant_id>/<workspace_id>/` (or point/copy `file_root` contents into BY_RAG's `tenant_data` layout). Never run two writers on the same directory concurrently.
3. Start `byrag-mem` with `TENANT_DATA_ROOT` pointing to that data root and `AGENT_MEMORY_INDEX_REBUILD_ENABLED` (or BY_RAG rebuild permission) enabled.
4. Switch AMF to `AMF_PROFILE=byrag` (`--profile byrag`), set `AGENT_MEMORY_BYRAG_BASE_URL` and `AGENT_MEMORY_BYRAG_SERVICE_KEY`.
5. Call `POST /v1/memory/index/rebuild` with `{"tenant_id": "<t>", "workspace_id": "<w>"}` once per migrated workspace so the derived SQLite FTS / vector index matches the imported Markdown. (On the BY_RAG side, call BY_RAG's own `/v1/memory/index/rebuild` with the same tenant/workspace body.)

### Standalone Rust file-first Memory Service (drop-in on port 8001)

```bash
export MEMORY_SERVICE_API_KEY='<internal-service-key>'
export AGENT_MEMORY_FILE_ROOT=/var/lib/amf/workspaces
./target/release/amf serve --host 0.0.0.0 --port 8001 --auth-mode service
```

### Gateway with JWT (`AUTH_JWT_SECRET`, HS256 default, audience `portal`)

```bash
export AUTH_JWT_SECRET='<strong-jwt-secret>'
export MEMORY_SERVICE_API_KEY='<internal-service-key>'
# Serve directly over Rust local storage:
./target/release/amf serve --host 0.0.0.0 --port 8080 --auth-mode gateway
# Or authenticate in Rust and proxy gateway calls to an upstream HTTP memory service:
./target/release/amf serve --host 0.0.0.0 --port 8080 --auth-mode gateway \
  --upstream-url http://127.0.0.1:8001
```

### Full BY_RAG_V2 backend (`AGENT_MEMORY_BACKEND=byrag_http`)

Routes writes, search, read, get, delete, stats and rebuild to `<BY_RAG_URL>/v1/memory/*` over a pooled `reqwest` client:

- Authenticates with `x-agent-memory-service-key` only (`AGENT_MEMORY_BYRAG_SERVICE_KEY`, falling back to `AGENT_MEMORY_SERVICE_API_KEY`).
- Never forwards the end-user `Authorization` header.
- Bounded retries with jittered exponential backoff on `408/429/502/503/504` for idempotent requests only; writes are never retried and never fail open.
- Search and read fail open by default on transient/upstream failures (`AGENT_MEMORY_BYRAG_FAIL_OPEN_SEARCH`, `AGENT_MEMORY_BYRAG_FAIL_OPEN_READ`), except `401`/`403` authorization failures which are always propagated; `get` fails closed.
- Tolerates either `{"status":"success","data":...}` envelopes or bare JSON payloads from BY_RAG.

```bash
export AGENT_MEMORY_BACKEND=byrag_http
export AGENT_MEMORY_BYRAG_BASE_URL=http://127.0.0.1:9000
export AGENT_MEMORY_BYRAG_SERVICE_KEY='<byrag-service-key>'
export MEMORY_SERVICE_API_KEY='<internal-service-key>'
./target/release/amf serve --port 8001 --auth-mode service
```

## External HTTP Contract

Authenticated probes (`401` without credentials, `401` for bad service keys): `GET /health` -> `200 {"status":"healthy",...,"degraded":false}` when healthy; for `byrag` profile it checks upstream `/v1/memory/status` (<=500ms) and bulk retrieve support, returning `503` with `"status":"degraded"`, `degraded: true`, `checks.store: false` when BY_RAG is unreachable. `GET /readyz` -> `200 {"status":"ready"}` (or `503` `{"status":"not_ready"}` when the configured BY_RAG upstream is degraded).

Authenticated endpoints accept either:

1. **Service-key mode**: `x-agent-memory-service-key: <MEMORY_SERVICE_API_KEY>` with `tenant_id` and `workspace_id` in the JSON body (preserved for tenant scoping). Actor identity is server-derived (`actor_user_id="service"`, `actor_role="service"`, or `"admin"` only when `AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR=1` outside production). Client-supplied `actor_user_id` or privileged `actor_role` (`service`/`admin`/`system`) is rejected with `403`.
2. **Gateway JWT mode**: `Authorization: Bearer <jwt>` (HS256 with `AUTH_JWT_SECRET`, audience `portal`, required `sub` + `tenant_id` + `exp`) plus `x-workspace-id` header. Tenant, workspace and `actor_user_id`/`actor_role` are derived server-side and always override request body fields; client attempts to elevate `actor_user_id`/`actor_role` are rejected with `403`.

| Method & Path | `data` shape |
|---|---|
| `POST /v1/memory/write` | `{entry_id, path, created_at, line_start}` |
| `POST /v1/memory/search` | `{hits: [{score, snippet, path, line, entry_id, tier, scope, memory_kind, created_at, metadata}]}` |
| `POST /v1/memory/read` | `preferences`: scalar `value` when `key` given, else dict `{key: value}`; `stm`: list of `stm_summary` dicts; `wm`: dict or `null`; `graph`: `{hits: [...]}`; `semantic`: `422` (search-only) |
| `POST /v1/memory/get` | `{path, content}` with optional `start_line` / `max_lines` |
| `POST /v1/memory/stats` | `{stm, wm, ltm, knowledge_graph, file_first}` |
| `POST /v1/memory/index/rebuild` | `{status: "success", indexed_entries}` (gated by `AGENT_MEMORY_INDEX_REBUILD_ENABLED`) |
| `GET /v1/memory/status` | `{backend: "file_first" | "byrag_http", ...}` |
| `POST /v1/memory/delete` | `{deleted: true, path}` (`path` may be `""` or omitted when `entry_id` is given; `simple` resolves `entry_id` within the workspace via the index/disk lookup and applies the same owner ACL; `key` requires `path`; missing both `path` and `entry_id` returns `400`; removes stale index rows) |
| `POST /v1/memory/context` (alias `/v1/memory/build_context`) | `{messages: [{role: "system", content}], content, backend_calls, prefix_stable, prompt_chars, degraded, state}` |

All error responses use the FastAPI-compatible `{"detail": "..."}` shape with matching status codes (`401`, `403`, `404`, `422`, etc.).

## `MemoryClient.build_context` Equivalent and A102 Context Planning

`POST /v1/memory/context` (alias `/v1/memory/build_context`):

- **Batch retrieve path (`byrag` profile)**: when `AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED=true` (default), AMF sends **one** HTTP `POST <AGENT_MEMORY_BYRAG_BASE_URL>/v1/memory/retrieve` request with `{tenant_id, workspace_id, actor_user_id, actor_role, queries:[{name, kind:"read"|"search", tier?, ...}], timeout_ms}` and assembles the exact existing context payload (`backend_calls: 1`). Upstream `404`/`501` or `AGENT_MEMORY_BYRAG_RETRIEVE_ENABLED=false` transparently falls back to the concurrent per-tier fan-out (**at most 4** calls). Per-query `ok: false` results fail open for that section only.
- **Local `simple` profile**: runs preferences read, STM read, semantic search and graph search concurrently in-process (<=4 backend calls), plus WM read when `include_wm=true` and `task_id` is set (<=5 calls when WM is requested). WM is never read without an explicit `task_id`.
- **Context planner (A102 `/decide` only)**: disabled by default (`CONTEXT_PLANNER_ENABLED=false`) and never calls Muse or an LLM on context, search, or retrieve paths. When `CONTEXT_PLANNER_ENABLED=true`, `ContextPlanner` calls `DECISION_API_URL` (default `http://40.162.41.233:8031/decide`) with `DECISION_API_KEY` Bearer auth (if set), using single-flight concurrency, bounded `429` retries inside a wall-clock budget clamped to **<=150ms** (`CONTEXT_PLANNER_TIMEOUT_MS`, default **150ms**) and per-attempt timeout. Any timeout, non-429 error, exhausted 429s, or low-confidence/unparseable response produces a deterministic **no-plan** fallback (request defaults are preserved).
- **Retrieve timeout and degraded context**: context `/v1/memory/retrieve` `timeout_ms` defaults to **900ms**, is configurable via `AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS`, and is clamped to **100..1000ms**. This is also the total context retrieval budget: when `CONTEXT_PLANNER_ENABLED=true`, the planner consumes at most 150ms of it first and retrieve receives the remaining budget in `timeout_ms` (or returns a valid rules-only degraded context immediately if the planner budget already exhausted it). The budget bounds the client-side wait on batch retrieve and on 404/501 fallback fan-out, so planner + BY_RAG together stay under the <1s SLO. On timeout or transient upstream failure with `fail_open=true`, AMF returns a valid context payload (`state: "degraded"`, `degraded: true`, `prefix_stable: false`) with `SDK_MEMORY_CONTEXT_RULES` + `system_prompt` present. `401`/`403` upstream auth errors propagate verbatim even when `fail_open=true`.
- **Simple-profile query-vector cache**: when `AGENT_MEMORY_VECTOR_ENABLED=true`, the local `simple` vector path caches query embeddings by normalized query (lowercased, whitespace-collapsed) for **60s**. Only the embedding vector is cached, never private memory search results or context results.
- **Stable prefix and prompt budget**: output order is deterministic:
  1. caller `system_prompt` (if non-empty) followed immediately by `SDK_MEMORY_CONTEXT_RULES`
  2. stable preferences (keys sorted alphabetically)
  3. stable semantic facts and relation triple memory hits (`## Relation Triple Memory`, wire keys remain `graph` / `kg_relation` / `graph/relations`)
  4. volatile STM and WM sections last
  `max_chars` is strictly enforced (`content.chars().count() <= max_chars`, `0` yields empty). Under tight budgets stable sections are prioritized over volatile STM/WM and entries are deduplicated across sections. `include_sources: true` appends stable `[am:entry:<entry_id>]` citations. `state` is `"ok"`, `"degraded"`, or `"empty"`; `prefix_stable` is `true` only when retrieval is non-degraded, non-truncated, and no volatile sections or sources were requested. Counters `context_prefix_stable_total`, `context_retrieve_batch_success`, and `context_retrieve_fanout_fallback` are exported in `/metrics`.

### MCP server for Codex and Claude Code (`amf mcp`)

`amf mcp` is a first-class MCP adapter built into the `amf` binary. It speaks JSON-RPC 2.0 over stdio (`initialize`, `ping`, `tools/list`, `tools/call`, plus notifications and standard JSON-RPC error codes) and can optionally expose a minimal streamable HTTP endpoint at `POST /mcp` via `--http-addr 127.0.0.1:8010` (or `MEMORY_MCP_HTTP_ADDR`). Both transports share the exact same tool schemas and gateway handler. Stdio diagnostics go to stderr only, keeping stdout clean for JSON-RPC frames.

**HTTP MCP authentication:** streamable HTTP MCP requires credentials on every request (including `/mcp` and any other path on that listener — there is no unauthenticated HTTP health route). Set `MEMORY_SERVICE_API_KEY` / `--service-key` (service-key mode; takes precedence over JWT) or `MEMORY_JWT_TOKEN` (`Authorization: Bearer <token>`). Starting `amf mcp --http-addr ...` without credentials fails fast, and an unconfigured router returns `503` while bad/missing caller credentials return `401`.

**MCP boundary (no Muse / no final-answer LLM calls):** when AMF or BY_RAG is exposed to a coding agent over MCP, **final answer generation belongs to the client LLM (Codex, Claude Code, etc.)**, not to AMF. `amf mcp` only exposes the eight memory/context tools `memory_context`, `memory_write`, `memory_search`, `memory_read`, `memory_get`, `memory_delete`, `memory_stats`, `memory_status`, forwarding exclusively to `/v1/memory/*` routes. Neither `amf mcp` nor the AMF `/v1/memory/context` and `/v1/memory/retrieve` paths call Muse, chat completions, or `/api/query`. Optional external models on these paths are limited to A102 **Jina** (query/document embeddings and reranking when vector/rerank flags are enabled) and A102 **Decision** (`/decide` context planner, only when `CONTEXT_PLANNER_ENABLED=true`). `MUSE_*` environment variables are never read or invoked by `amf mcp` or the memory context path; `MuseClient` is only a standalone client utility in `amf-clients`.

Credentials are read from environment variables only and are never written to repository files:

- `MEMORY_SERVICE_API_KEY` is forwarded as `x-agent-memory-service-key` (takes precedence if both are set).
- Otherwise `MEMORY_JWT_TOKEN` is forwarded as `Authorization: Bearer <token>`.
- `MEMORY_WORKSPACE_ID` is also sent as the `x-workspace-id` header.

Tool input field names are forwarded verbatim to the AMF gateway; there is no camelCase/snake_case remapping. `tier` (and entries of `tiers`) are restricted to `stm | wm | preferences | semantic | graph`.

| MCP tool | Gateway route | Required fields | Optional wire fields (in addition to env-injected identity fields) |
|---|---|---|---|
| `memory_context` | `POST /v1/memory/context` | `query` | `conversation_id`, `task_id` (required for WM), `user_id`, `workspace_id`, `max_chars`, `top_k`, `tiers`, `scopes`, `memory_kinds`, `path_prefixes`, `tenant_id` |
| `memory_write` | `POST /v1/memory/write` | `tier`, `content` | `scope`, `key`, `value`, `subject`, `relation`, `obj`, `metadata`, `conversation_id`, `task_id`, `user_id`, `workspace_id`, `tenant_id` |
| `memory_search` | `POST /v1/memory/search` | `query` | `top_k`, `tiers`, `scopes`, `memory_kinds`, `path_prefixes`, `conversation_id`, `task_id`, `user_id`, `workspace_id`, `tenant_id` |
| `memory_read` | `POST /v1/memory/read` | `tier` | `query`, `key`, `scopes`, `limit`, `top_k`, `conversation_id`, `task_id`, `user_id`, `workspace_id`, `tenant_id` |
| `memory_get` | `POST /v1/memory/get` | `path` | `start_line`, `max_lines`, `user_id`, `workspace_id`, `tenant_id` |
| `memory_delete` | `POST /v1/memory/delete` | none (`path` or `entry_id` selects entries; `path` may be `""` or omitted with `entry_id`) | `path`, `key`, `entry_id`, `workspace_id`, `tenant_id` |
| `memory_stats` | `POST /v1/memory/stats` | none (`tenant_id`/`workspace_id` may come from env or gateway auth) | `tenant_id`, `workspace_id` |
| `memory_status` | `GET /v1/memory/status` | none (no arguments) | none (configured `MEMORY_WORKSPACE_ID` is sent as the `x-workspace-id` header) |

`memory_context` returns the AMF gateway response JSON unchanged (`structuredContent` and JSON text content), shaped like `{"status":"success","data":{"messages":[{"role":"system","content":"..."}],"content":"...","backend_calls":1,"prefix_stable":true,"prompt_chars":123,"degraded":false}}` (the context string lives at `data.content`, not a top-level `context` key).

**Identity auto-injection:** when a tool omits `conversation_id`, `user_id`, or `workspace_id` (or passes `null`), the adapter fills them from `MEMORY_CONVERSATION_ID`, `MEMORY_USER_ID`, and `MEMORY_WORKSPACE_ID` respectively. Explicit tool arguments are never overwritten. `MEMORY_TENANT_ID`, when set, is similarly used as a default `tenant_id`.

**Error handling:** client-side argument validation errors and unknown tools return an MCP tool result with `isError: true` and a diagnostic text message without calling the gateway. Non-2xx gateway responses return `isError: true`, with the exact upstream JSON body preserved in `content[0].text` and mirrored under `structuredContent.error` alongside `structuredContent.http_status`.

Build and run stdio:

```bash
cargo build --release -p amf-server
export MEMORY_SERVICE_URL=http://127.0.0.1:8001
export MEMORY_SERVICE_API_KEY=...        # or: export MEMORY_JWT_TOKEN=...
export MEMORY_WORKSPACE_ID=ws_123
export MEMORY_CONVERSATION_ID=conv_456   # optional default conversation_id
export MEMORY_USER_ID=user_789           # optional default user_id
./target/release/amf mcp --gateway-url http://127.0.0.1:8001
```

Codex CLI registration (secrets stay in the launching shell environment rather than in config files):

```bash
export MEMORY_SERVICE_API_KEY=... MEMORY_WORKSPACE_ID=ws_123
codex mcp add amf-memory -- /abs/path/to/target/release/amf mcp --gateway-url http://127.0.0.1:8001
```

Codex `~/.codex/config.toml` equivalent (run Codex from an environment where the variables below are exported):

```toml
[mcp_servers.amf-memory]
command = "/abs/path/to/target/release/amf"
args = ["mcp", "--gateway-url", "http://127.0.0.1:8001"]
env_vars = ["MEMORY_SERVICE_API_KEY", "MEMORY_JWT_TOKEN", "MEMORY_WORKSPACE_ID", "MEMORY_CONVERSATION_ID", "MEMORY_USER_ID"]
```

Claude Code (`claude mcp add`) or `.mcp.json` stdio configuration:

```bash
export MEMORY_SERVICE_API_KEY=... MEMORY_WORKSPACE_ID=ws_123
claude mcp add amf-memory -- /abs/path/to/target/release/amf mcp --gateway-url http://127.0.0.1:8001
```

```json
{
  "mcpServers": {
    "amf-memory": {
      "command": "/abs/path/to/target/release/amf",
      "args": ["mcp", "--gateway-url", "http://127.0.0.1:8001"],
      "env": {
        "MEMORY_SERVICE_URL": "http://127.0.0.1:8001",
        "MEMORY_WORKSPACE_ID": "ws_123"
      }
    }
  }
}
```

Optional streamable HTTP mode:

```bash
./target/release/amf mcp --gateway-url http://127.0.0.1:8001 --http-addr 127.0.0.1:8010
# MCP clients POST JSON-RPC requests to http://127.0.0.1:8010/mcp
```

#### MCP environment variables

| Variable | Purpose |
|---|---|
| `MEMORY_SERVICE_URL` | Default gateway base URL (default `http://127.0.0.1:8001`; overridable via `--gateway-url`) |
| `MEMORY_SERVICE_API_KEY` | Service key credential, sent as `x-agent-memory-service-key` |
| `MEMORY_JWT_TOKEN` | End-user JWT credential, sent as `Authorization: Bearer` when `MEMORY_SERVICE_API_KEY` is unset |
| `MEMORY_WORKSPACE_ID` | Sent as `x-workspace-id` header and injected as default `workspace_id` argument |
| `MEMORY_CONVERSATION_ID` | Default `conversation_id` when omitted by a tool call |
| `MEMORY_USER_ID` | Default `user_id` when omitted by a tool call |
| `MEMORY_TENANT_ID` | Optional default `tenant_id` when omitted by a tool call |
| `MEMORY_MCP_HTTP_ADDR` | Enables streamable HTTP listener on this address instead of stdio (or `--http-addr`) |

Note on private tiers with service-key auth: when `user_id` is set (explicitly or via `MEMORY_USER_ID`) for private `preferences`/`stm`/`wm` entries under service-key auth, pass `actor_role: "service"` (or `actor_user_id` matching `user_id` for reads) so the local backend's private-owner ACL matches; alternatively use `MEMORY_JWT_TOKEN` so the gateway principal identity matches `user_id`. This is existing gateway/backend policy, not an adapter restriction.

CLI subcommands also cover non-MCP usage: `amf serve`, `amf status --url ...`, `amf bench`.

## A102 & Memory Environment Variables

| Variable | Default / Meaning |
|---|---|
| `JINA_API_KEY`, `JINA_BASE_URL` | Bearer key; base default `https://api.jina.ai` |
| `JINA_EMBEDDING_URL` / `EMBEDDING_SERVICE_URL` | `/v1/embeddings` URL |
| `JINA_RERANK_URL` / `RERANK_BASE_URL` | `/v1/rerank` URL |
| `JINA_EMBEDDING_MODEL`, `JINA_RERANK_MODEL` | Model names |
| `AGENT_MEMORY_VECTOR_ENABLED` | `1` enables optional local vector indexing/search fusion via Jina |
| `AMF_EMBEDDING_TIMEOUT_MS` | Local `simple` query-embedding timeout budget in ms before fail-open to FTS/BM25 (default `900`, range `100..5000`; query vectors cached 60s) |
| `AGENT_MEMORY_BYRAG_RETRIEVE_TIMEOUT_MS` | Context total retrieval budget and `/v1/memory/retrieve` `timeout_ms` in ms (default `900`, clamped `100..1000`; planner<=150ms shares this budget and retrieve gets the remainder) |
| `CONTEXT_PLANNER_ENABLED`, `CONTEXT_PLANNER_TIMEOUT_MS` | Opt-in A102 Decision context planner (default `false`); wall-clock budget default `150ms`, clamped to `<=150ms` |
| `DECISION_API_URL`, `DECISION_API_KEY`, `DECISION_TIMEOUT`, `DECISION_MAX_RETRIES` | Nemotron Decision endpoint (`/decide`), default wall-clock budget for non-context callers (4.5s), bounded 429 retries (default 2) |
| `MUSE_BASE_URL`, `MUSE_API_KEY`, `MUSE_MODEL` | Muse OpenAI-compatible base URL, key and model (`reasoning.effort` is always `"low"`) |
| `QDRANT_BASE_URL` / `QDRANT_URL`, `QDRANT_API_KEY`, `QDRANT_COLLECTION` | Default collection `byrag_amf_memory`, base suffix `/qdrant/collections/<name>` |
| `NEO4J_HTTP_BASE_URL`, `NEO4J_USER`, `NEO4J_PASSWORD` | Posts to `<base>/neo4j/db/neo4j/tx/commit` with optional Basic auth |
| `PORTAL_WORKSPACE_RBAC_STRICT` / `PORTAL_CONFIG_PATH` | Optional portal workspace registry membership checks for gateway JWT requests (same layout as Python `.runtime/portal_config.json`) |

## Known Gaps / Boundaries

### Online E2E (real A102 + real BY_RAG)

`rust/e2e_online.py` (Python stdlib only) runs AMF Rust end-to-end against real services. Tokens are read from environment variables or fetched at runtime into memory (`--fetch-a102-keys-from-ssh`); nothing is written to files and the JSON report contains metrics/status only.

```bash
cargo build --release -p amf-server
python3 rust/e2e_online.py \
  --binary target/release/amf \
  --byrag-bin /path/to/byrag-mem \
  --fetch-a102-keys-from-ssh user@40.162.41.233 \
  --iterations 60 --concurrency 8 \
  --output /tmp/amf_e2e_online_report.json
```

Verified live results (M4 Mac, release build, concurrency 8, 60 measured requests after warmup):

| Scenario | p50 / p95 / p99 ms | Throughput | HTTP call verification |
|---|---|---|---|
| `simple` default FTS | 3.00 / 4.51 / 4.60 | ~2329 ops/s | 0 external model/vector calls; `vector_enabled=false`, `fts="ok"` |
| `simple` + A102 Jina + Decision planner (+ Muse monitor) | 8.04 / 611.26 / 888.25 | ~28.5 ops/s (non-blocking planner skips when busy or over 250ms budget) | Direct online Jina 1024-dim (200, ~195ms), Decision (200, ~114ms), Muse chat (200, visible content `"AMF_MUSE_OK"`, ~309ms). **0 Muse/LLM calls** on memory context/search paths (asserted via proxy). |
| `byrag` native `/v1/memory/retrieve` | 8.36 / 14.54 / 15.15 | ~830 ops/s | **1** upstream HTTP `/v1/memory/retrieve` call per context; `backend_calls=1`. |
| `byrag` forced 404 fallback | 9.83 / 14.50 / 15.63 | ~773 ops/s | Falls back to **4** concurrent read/search calls per context (upstream `404` cached per instance). |

- Qdrant and Neo4j adapters are implemented in Rust (`amf-clients`) and unit/protocol tested against mock HTTP servers; the default local backend keeps Markdown as truth and SQLite/memory as derived index, using Qdrant/Neo4j as opt-in external sinks rather than requiring live daemons in `cargo test`.
- SQLite FTS5 index tables use a dedicated schema and are rebuilt from Markdown via `/v1/memory/index/rebuild` if you point at an existing Python workspace directory. Both Python and Rust should not write the same workspace root concurrently from different processes (in-process per-workspace serialization is provided).
- The BY_RAG_V2 `/v1/memory/*` upstream implementation is developed in the BY_RAG_V2 repo; the Rust client proxies the canonical AMF contract and was verified against mock servers and the Python Memory Service.

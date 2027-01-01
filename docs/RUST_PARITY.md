# AMF Python -> Rust Full Parity Scaffold

Branch: `hellangleZ/original-amf-parity-base`
Base: `hellangleZ/original-amf-parity-base` (`f728129`, plus coordinator scaffold updates `1d12680`, `39864f0`, `d3a111b`).
Original Python reference: commit `9496a6886f540cdf664d5613d3d67e9a45519343` (`9496a68`).

Rules:
- **Do NOT modify BY_RAG_V2** and **do NOT modify original Python product sources or `portal-ui/`** (except additive parity doc/config at the root).
- Keep original Python files unchanged so parity tests and workers can read them as reference.
- Do not push the scaffold branch without coordinator authorization.

## 0. 3-tier canonical JSON memory + bitemporal lifecycle (Rust evolved beyond legacy Python)

### Python original vs Rust in this release

- **Python AMF original source** (`agent_memory_framework/`, `agent_memory_service/`, `agent_runtime/`, and
  `tests/unit`) is **preserved read-only** for reference. CI's `python-original-tests` job runs `tests/unit` against
  that untouched Python code; it does not test the Rust binaries.
- The **Rust implementation** has intentionally **evolved beyond legacy Python** in this release:
  1. **Removed `wm` and `graph` memory tiers** — the supported memory tiers are **exactly `preferences`,
     `semantic`, `stm`**.
  2. **Canonical JSON `data` + bitemporal fields** — every `data` object is strict fixed-field (11 keys for
     `preferences`, 15 for `semantic`, 15 for `stm`) with `occurred_at` / `occurred_from` / `occurred_to` /
     `valid_from` / `valid_until` / `recorded_at` / `created_at` / `updated_at` / `expires_at` and `relationship`
     (`{subject, relation, object}`) inline on `semantic` / `stm`.
  3. **Tolerant salvage** — malformed LLM-extracted fields are repaired with `metadata.format_repaired = true` and
     `metadata.format_notes`; hard 422 is reserved for removed tiers, truly empty writes, malformed JSON / missing
     scope, and invalid `as_of` / `valid_at` query formats.
- Therefore black-box parity tests (`parity-tests -m "not live"`) assert the **new 3-tier Rust contract**, not legacy
  Python behavior: explicit **422** on `wm` / `graph` (`tier`, `target`, or explicit `tiers`), canonical `data` on
  `/search` hits, 15-key STM items on `/read`, `exclude_recent_turns`, `as_of` / `valid_at`, `supersedes` /
  `superseded_by` / `auto_supersede`, TTL on all 3 tiers, and `/context` `stable_prefix` / `dynamic_context`.
- The former `wm` / `graph` parity assertions were **intentionally replaced** by removal / rejection regression
  tests (owner-directed breaking change, **zero silent fallback** — `wm`/`graph` writes are never silently stored
  into `stm` or `semantic`).

### Removed vs replaced (exact contract)

| Legacy concept | New behavior |
| --- | --- |
| `POST /v1/memory/write` `tier: "wm"` or `"graph"`, or `target: "wm"` / `"graph"` | **HTTP 422** `"Unsupported tier: wm"` / `"Unsupported tier: graph"` |
| `POST /v1/memory/read` `tier: "wm"` or `"graph"` | **HTTP 422** `"Unsupported tier: ..."` |
| `POST /v1/memory/search` explicit `tiers` containing `"wm"` or `"graph"` | **HTTP 422** `"Unsupported tier: ..."` |
| `task_id` on request bodies | Still accepted (JSON compatibility, never 422 for unknown field); optional metadata tag only — never routed to a `wm` tier |
| Legacy `wm/` / `graph/` files on disk or rows in older upstream `byrag-mem` | Never appear in `/read`, `/search`, `/retrieve`, `/context`, `/get`, `/stats` |
| `stats` keys `wm`, `knowledge_graph`, `graph_enabled` | **Gone**. `stats` reports `preferences`, `semantic`, `stm`, `ltm` (`preferences + semantic`), `entries` (total canonical entries), `file_first` |
| Working memory / task state (`wm`) | Agent runtime / skills / checkpointers. In AMF: built-in Agent step-mode state in conversation session metadata; `amf-task-graph` task artifacts/snapshots in local task-run JSON files (`AMF_TASK_ARTIFACT_DIR`) |
| `graph` memory tier (`kg_relations` triples, `subject`/`relation`/`obj` writes) | Inline nullable `relationship` field `{subject, relation, object}` inside each `semantic` / `stm` record; queryable via `entity` / `relation` search filters. No `kg_relations` list in distill output anymore |
| `include_graph`, `include_wm`, `graph_top_k` on `ContextRequest` | Legacy **accepted-and-ignored** — never fetch/return `wm` or `graph` lanes |
| `AGENT_MEMORY_GRAPH_ENABLED`, `MEMORY_DISTILL_GRAPH_MIN_CONFIDENCE`, `AGENT_MEMORY_WM_TTL_S` | Deprecated & ignored / removed |
| BY_RAG **document** Neo4j knowledge graph (`graph_context` on `/api/retrieve`) | **NOT removed** — separate document-QA capability; `AGENT_MEMORY_BYRAG_DOCS_*` document fanout unchanged |

### Canonical `data` key sets (locked)

- `preferences` (11): `key`, `value`, `type`, `user_id`, `valid_from`, `valid_until`, `recorded_at`, `created_at`, `updated_at`, `expires_at`, `entry_id`
- `semantic` (15): `text`, `category`, `tags`, `importance`, `source`, `user_id`, `occurred_at`, `valid_from`, `valid_until`, `recorded_at`, `created_at`, `expires_at`, `supersedes`, `relationship`, `entry_id`
- `stm` (15): `summary`, `content`, `covers_from_turn`, `covers_to_turn`, `round_id`, `conversation_id`, `key_points`, `occurred_at`, `occurred_from`, `occurred_to`, `recorded_at`, `created_at`, `expires_at`, `relationship`, `entry_id`

Shared contract types live in `crates/amf-contract/src/lib.rs` (`WriteRequest` accepts optional top-level `data`
(or alias `json`), `supersedes`, `auto_supersede`, `occurred_at`, `occurred_from`, `occurred_to`, `valid_from`,
`valid_until`, `expires_at`, `ttl_s`, `task_id`; `SearchRequest` adds `as_of`, `valid_at`, `include_superseded`,
`entity`, `relation`; `ReadRequest` adds `exclude_recent_turns`, `as_of`, `valid_at`, `include_superseded`;
`ContextRequest` adds `exclude_recent_turns`, `as_of`, `valid_at`, `include_superseded`). Shared canonical helpers
live in `crates/amf-memory-core/src/canonical.rs` (`PREFERENCES_DATA_KEYS`, `SEMANTIC_DATA_KEYS`, `STM_DATA_KEYS`,
`normalize_write`, `normalize_search_hit`, `stm_read_item_normalized`, `apply_exclude_recent_turns`,
`TimeFilters`, `SINGLE_VALUED_RELATIONS`).

### Wire response shapes changed by the refactor

- `/read` `tier: "preferences"`: without `key` → JSON object map `{"<key>": <native value>}`; with `key` → native JSON
  value (`null` when not found).
- `/read` `tier: "semantic"` → **422** `"semantic memories are read through search"` on both profiles.
- `/read` `tier: "stm"` → requires `conversation_id` (422 if missing); JSON array of canonical 15-key items,
  chronological oldest → newest, `limit` and `exclude_recent_turns` applied.
- `/search` `data.hits[]`: outer keys `score`, `snippet`, `path`, `line`, `entry_id`, `tier`, `scope`, `memory_kind`,
  `created_at`, `metadata` **plus `data`** (exact 11/15/15 keys); `snippet` is clean readable text.
- `/retrieve`: per-query params (`exclude_recent_turns`, `as_of`, `valid_at`, `include_superseded`, `entity`,
  `relation`) go **inside `queries[]` items**, never on the envelope; `kind: "search"` lanes return hit lists with
  `data`; `kind: "read"` lanes mirror `/read`; a read lane on `semantic` yields lane-level `ok: false` 422.
- `/write` response `data`: `entry_id`, `path`, `created_at`, `line_start` (where applicable) plus `superseded`
  (array of actually superseded `entry_id`s) and `data` (canonical tier JSON object).
- `/context` response `data`: keeps `content`, `messages`, `backend_calls`, `prefix_stable`, `prompt_chars`,
  `degraded`, `state` and adds `stable_prefix` (preferences-only, sorted by key) and `dynamic_context` (semantic
  then STM). `prefix_stable` is `true` only when `!degraded && !truncated && !include_sources` and `content`
  contains no semantic and no STM lane.
- Distill `DistillResult`: only `stm_summary`, `semantic_facts`, `preferences`; job summary `written` /
  `candidate_counts` contain only `"stm"`, `"semantic"`, `"preferences"` (no `"graph"`).
- `sdk-compat/amf-sdk`: SDK helpers target `preferences`, `semantic`, and `stm` (any `wm` helper methods are
  removed/deprecated).

Full schema tables, JSON examples, salvage vs 422 rules, and the Prefix Cache best-practice layout are in
`docs/API_REFERENCE.md` ("Memory tiers and canonical `data` schemas" through "AMF built-in Agent 3-phase memory
lifecycle"); environment variables and the removed legacy keys are in `docs/CONFIG_REFERENCE.md`.

---

## 1. Crate and ownership map (5 parallel workers, disjoint write sets)

| Worker | Owned paths (write ONLY here) | Owned HTTP routes | Reference Python source |
|---|---|---|---|
| **B1** | `crates/amf-store/**`, `crates/amf-portal/**` | All **39** `/portal/v1/*` method+path endpoints (30 distinct paths) | `agent_runtime/product/auth_store.py`, `usage_store.py`, `observability.py`, `conversation_store.py`, `gateway/portal_routes.py`, `gateway/portal_helpers.py`, `gateway/portal_shell.py` |
| **B2** | `crates/amf-agent/**`, `crates/amf-chat-http/**` | `POST /v1/chat`, `POST /v1/chat/stream` (SSE), `GET /v1/runs`, `GET /v1/runs/{trace_id}`, `GET /v1/agents` (5 routes) | `agent_runtime/product/chat_models.py`, `gateway/core_routes.py` (chat/runs/agents), `preference_extractor.py`, `step_mode.py`, `templates/{minimal_demo,code_assistant,code_team}.py`, `agent_memory_framework/{tools,mcp*,context,plugins}.py` |
| **C** | `crates/amf-distill/**`, `bins/amf-distill-worker/**` | Standalone binary `amf-distill-worker` (plus `enqueue_distill_job` library API used by B2/B1) | `agent_runtime/memory_distill/{queue,job_schema,distill_settings}.py`, `agent_memory_framework/memory_distill/{distiller,llm_provider}.py`, `agent_memory_framework/memory_runtime/memory_safety.py`, `scripts/memory_distill_worker.py` |
| **D** | `crates/amf-ops/**`, `crates/amf-fullchain/**`, `Dockerfile.rust`, `docker-compose.rust.yml`, `docker-compose.rust.prod.yml`, `.env.rust.example`, `docs/RUST_PARITY.md`, `docs/RUST_DEPLOYMENT.md` | `GET /healthz` + 8 `/v1/full-chain/*` routes (`dependencies`, `status`, `services`, `logs`, `logs/stream`, `start`, `stop`, `restart`) + outer middleware (rate limit, CORS, security headers) | `agent_runtime/product/full_chain_manager.py`, `gateway/core_routes.py` (`/v1/full-chain/*`, `/healthz`), `gateway/rate_limit.py`, `gateway/app.py` |
| **E** | `parity-tests/**` only | Black-box pytest suite (`subprocess` + `http.client` against compiled Rust binaries, no repo Python imports needed except fixture reading) | All of the above |

**Shared / coordinator-only files** (workers must not edit these without coordinator sync):
- Root `Cargo.toml` and `Cargo.lock`: prefer adding dependencies inside **your own** crate's `Cargo.toml` (use existing `[workspace.dependencies]` or explicit versions).
- `crates/amf-api/src/lib.rs` (mount lines and PR #2 `auth_middleware`).
- Existing `crates/amf-server`, `crates/amf-memory-core`, `crates/amf-contract`, `crates/amf-index`, `crates/amf-clients`, `crates/amf-metrics`.
- Note: if B2 needs distill enqueue from `POST /v1/chat`, B2 calls `amf_distill::enqueue_distill_job(&settings, &job)` (already a dependency of `amf-agent`). No edits to `amf-api` are needed.

## 2. Exact router functions and mount points in `crates/amf-api/src/lib.rs`

`build_router(state: AppState) -> axum::Router`:
1. `protected_memory_router`: all existing PR #2 routes (`/health`, `/readyz`, `/v1/memory/*`) plus `amf_metrics::metrics_router()` (`/metrics`, `/metrics.json`), with `.layer(middleware::from_fn_with_state(state.clone(), auth_middleware))`. **`/metrics` and `/metrics.json` remain unauthenticated; all other memory routes require service key or JWT.**
2. Worker B1 mount block (`if parity.enable_portal`):

   ```rust
   let portal_state = stores.portal_state.clone();
   let portal_r: Router<AppState> =
       amf_portal::router(portal_state.clone()).with_state(portal_state);
   app = app.merge(portal_r);
   ```

   - `amf_portal::portal_router() -> axum::Router<Arc<amf_portal::PortalState>>` (un-stated builder).
   - `amf_portal::router(state: Arc<PortalState>) -> Router<Arc<PortalState>>` and `amf_portal::routes(state: Arc<PortalState>) -> Router<Arc<PortalState>>` (aliases).
   - `amf_portal::PORTAL_V1_ENDPOINTS`: `&[&str; 39]` exact method+path strings.
   - Portal shell helper: `amf_portal::portal_shell_html() -> String`; optional hook `amf_portal::shell_router()` mounted at `/portal-shell` (never claims `/` or `/portal/*`, so Next.js `portal-ui` stays canonical; Python `app.py` never mounted an HTML shell).
   - Authentication model: **outside** PR #2 `auth_middleware`. Matches Python `_bearer_token_from_headers`: `Authorization: Bearer <jwt>` OR `portal_access_token` cookie (secret `AUTH_JWT_SECRET`, audience `portal` (`AUTH_JWT_AUDIENCE`), alg `AUTH_JWT_ALG`). Public endpoints: `POST /portal/v1/signup` (gated by `PORTAL_SIGNUP_ENABLED=1`), `POST /portal/v1/login`, `POST /portal/v1/token/refresh` (body `refresh_token` or `portal_refresh_token` cookie), `POST /portal/v1/logout`.
3. Worker B2 mount block (`if parity.enable_chat`):

   ```rust
   let chat_state = stores.chat_http_state.clone();
   let chat_r: Router<AppState> =
       amf_chat_http::router(chat_state.clone()).with_state(chat_state);
   app = app.merge(chat_r);
   ```

   - `amf_chat_http::router(state: Arc<ChatHttpState>) -> Router<Arc<ChatHttpState>>` (`routes` and `chat_router` also exported).
   - Authentication: Bearer JWT or `portal_access_token` cookie. `POST /v1/chat`, `POST /v1/chat/stream` require `x-workspace-id` (400 if missing); `user_id` is scoped to `me.sub` server-side.
4. Worker D mount blocks:

   ```rust
   if parity.enable_full_chain {
       let full_chain_state = stores.full_chain_state.clone();
       let fc_r: Router<AppState> = amf_fullchain::router(full_chain_state.clone())
           .with_state(full_chain_state);
       app = app.merge(fc_r);
   }
   let ops_extra: Router<AppState> = amf_ops::router().with_state(());
   app = app.merge(ops_extra);
   ```

   - `amf_fullchain::router(state: Arc<FullChainState>) -> Router<Arc<FullChainState>>`.
   - `amf_ops::router() -> Router` (extra non-conflicting ops routes; never register `/metrics`, `/health`, `/readyz`, `/v1/*` or `/portal/v1/*` here).
   - Outer middleware applied last: `amf_ops::apply_middleware(merged, &amf_ops::OpsConfig::from_env(state.config.is_production))` (CORS, security headers, login rate limit).

## 3. Fixed shared types and signatures

### `crates/amf-store` (B1)
- `AuthStore` (`#[async_trait]`, `Send + Sync`): `create_user`, `get_user`, `list_users`, `authenticate`, `update_password`, `update_user`, `delete_user`, `revoke_refresh_tokens_for_user`, `issue_refresh`, `revoke_refresh_family`, `validate_and_rotate_refresh`. Returns `Result<_, StoreError>` (`StoreError::{Conflict, NotFound, InvalidInput, Unauthorized, Forbidden, SecretPolicy, Backend}` with `.status_code()`).
- Models: `UserRecord { username, password_hash, tenant_id, role, created_at }`, `RefreshRecord { family_id, token_hash, username, tenant_id, revoked, issued_at, expires_at }`.
- Password/token helpers: `hash_password` (`pbkdf2_sha256$<iter>$<b64url>$<b64url>`, 150k iterations default, matches Python), `verify_password`, `hash_refresh_token(token, secret)` (HMAC-SHA256 hex), `generate_refresh_token`, `normalize_user_role`.
- JWT/identity helpers: `create_portal_access_token`, `decode_portal_access_token`, `bearer_or_cookie_token`, `resolve_portal_identity` -> `PortalIdentity { sub, tenant_id, role }`.
- Encryption: `FernetCompat` + `encrypt_secret_string` / `decrypt_secret_value` (`alg = "fernet-sha256"`, AES-128-CBC + HMAC-SHA256, key = `SHA256(PORTAL_SECRETS_KEY)`, Python `cryptography.fernet.Fernet` interoperable). `secrets_key_from_env` enforces non-dev key in prod.
- `UsageStore` (`SqliteUsageStore`): `record_usage`, `set_quota`, `get_quota`, `list_quotas`, `delete_quotas_for_user`, `get_month_usage`, `check_quota`, `list_usage_summary`. Models `UsageEvent`, `QuotaRecord`, `QuotaDecision`, `UsageSummary`, `UsageQuery`. Helpers `estimate_tokens` (CJK chars + `int(english_words * 1.3)`, matching `TextProcessor.estimate_tokens`), `estimate_tokens_value`, `current_usage_month`.
- `ObsStore` (`InMemoryObsStore`, `RedisObsStore`, `SqliteObsStore`): `record_audit`, `record_metric`, `query_audit`, `query_audit_all`, `query_metrics`. Models `AuditEvent`, `MetricPoint`, `AuditQuery`, `MetricQuery`, `redact_value`. Redis keys `agent_gateway:audit`, `agent_gateway:metrics`. Note Python's `query_audit` uses literal workspace equality (`workspace_id="*"` is not treated as wildcard).
- `ConfigStore` (`FileConfigStore`): `load`, `save`, `update`, `get_tool_policy`, `set_tool_policy`; secret helpers on `FileConfigStore`. `ToolPolicy { allowlist, denylist, overrides }` with `.is_enabled(name)`. Uses Python's exact `portal_config.json` keys (`workspaces`, `workspace_members`, `workspace_tool_policies`, `custom_agents`, `tenant_workspace_system_prompts`, `tenant_workspace_mcp`, `tenant_workspace_mcp_secrets`).
- `ConversationStore` (`RedisConversationStore`, `ResilientConversationStore`, `InMemoryConversationStore`, `SqliteConversationStore`): `get`, `get_for_user`, `get_recent`, `get_recent_for_user`, `put`. Model `StoredConversation { conversation_id, user_id, messages, metadata }`. Redis keys `conv:{id}` (`:messages`, `:meta`) matching Python.

### `crates/amf-agent` and `crates/amf-chat-http` (B2)
- `ChatMessage { role, content, tool_call_id, tool_name, tool_arguments }`.
- `ChatRequest { agent ("pm-minimal"), user_id, conversation_id, messages, temperature (0.2), max_tool_turns (12), stm_top_k (5), stm_max_summaries (15), stm_relevance_threshold (0.3), system_prompt }`.
- `ChatResponse { status, conversation_id, trace_id, answer, messages, error }` + `ChatResponse::error(...)`.
- `ChatStreamEvent::{Meta { conversation_id, trace_id }, Token { text }, Tool(Map), Error { detail, error }, Done}` with `.event_name()`, `.data_json()`, `.to_sse_frame()` (`event: meta|token|tool|error|done`).
- `AgentRuntime::new(AgentRuntimeDeps)`, `.with_llm(Arc<dyn LlmClient>)`, `.with_context_hook(Arc<dyn ContextAssemblyHook>)`, `chat(&self, ChatRequest, ChatCallContext) -> ChatResponse`, `chat_stream(...) -> Stream<Item = ChatStreamEvent>`.
- `LlmClient` trait (`complete`, `stream`), `AgentRuntimeDeps { memory_backend, conversation_store, auth_store, usage_store, obs_store, config_store }`, `CHAT_LLM_NOT_CONFIGURED_MESSAGE`.
- `AgentRegistry`: `builtin_agent_definitions()` (`pm-minimal`, `code-assistant`, `code_team`), `.builtin_map()` (exact 2 Python `discover_product_agents()` entries: `pm-minimal` -> `agent_runtime.product.templates.minimal_demo:MyBusinessAgent`, `code-assistant` -> `agent_runtime.product.templates.code_assistant:CodeAssistantDemoAgent`), `.load_portal_config_custom_agents(...)`, `.resolve(...)`.
- Tools/MCP: `ToolRegistry`, `ToolDefinition`, `ToolHandler`; `McpClient` trait, `StdioMcpClient`, `StreamableHttpMcpClient`, `McpServerConfig::{Stdio, StreamableHttp}`, `McpToolSpec`.
- Preferences/step mode: `extract_preferences_rule_based`, `PreferenceCandidate`, `is_yes`, `is_cancel`, `parse_numbered_steps`, `StepModeDraft`, `parse_step_mode_decider_json`, `normalize_steps`, `build_confirmation_message`, `build_wm_state_for_steps`.
- `ChatHttpState { runtime, obs, jwt_secret, jwt_alg, jwt_audience }`.

### `crates/amf-distill` (C)
- `DistillSettings` (alias `MemoryDistillSettings`) with `from_env()`, `redis_url()`, `llm_config()`, matching `MEMORY_DISTILL_*` env names and defaults (`queue_key = "am:distill:queue"`, `dedupe_set_key = "am:distill:dedupe"`, `job_result_prefix = "am:distill:job:"`, `:processing`, `:dlq`, per-worker `am:distill:queue:processing:<worker_id>`, lease `am:distill:queue:processing:lease:<job_id>`).
- `DistillJob` (`job_id`, `attempt`, `tenant_id`, `workspace_id`, `user_id`, `conversation_id`, `round_id`, `messages`, `last_user`, `assistant_answer`, `created_at_s`, `prior_stm_summaries`, `chunk_rounds`, `trace_id`, `content_hash`) with `.to_json()` (Python `json.dumps` separators) and `DistillJob::from_json(&[u8])`.
- `content_fingerprint`, `stable_job_id`, `new_job` (SHA-256 truncated to 32 hex chars, matching Python).
- `enqueue_distill_job(settings: &DistillSettings, job: &DistillJob) -> anyhow::Result<EnqueueResult>` plus `DistillQueue` trait implemented by `RedisDistillQueue` (Python Lua scripts for dedupe, ack, and owned move, plus job_id byte-lookup fallback) and `LocalDistillQueue`.
- `DistillProvider` trait / `HttpDistillProvider` / `call_distill_llm` (Responses API + Chat Completions fallback, Azure OpenAI support), `parse_distill_output`, `build_distill_messages`, `store_distilled_memories(backend: Arc<dyn MemoryBackend>, job, result)`, safety functions mirroring `memory_safety.py`.
- Binary: `target/release/amf-distill-worker` (package `amf-distill-worker` at `bins/amf-distill-worker`). CLI flags `--once` and `--memory-service-url <url>`; exits `2` when `MEMORY_DISTILL_ENABLED` is false, `0` after one job/poll under `--once`.

### `crates/amf-ops` and `crates/amf-fullchain` (D)
- `OpsConfig` (`from_env`), `apply_middleware(Router, &OpsConfig) -> Router`, `RateLimiter` (`check_key`, `client_ip`), `security_headers(is_production)`, `cors_layer`.
- `FullChainManager` (`new(FullChainConfig) -> Arc<Self>`, `start`, `start_group`, `stop`, `stop_all`, `restart_group`, `status`, `logs_path`, `known_services`), models `ManagedService`, `ProcessInfo`, `FullChainConfig`, `FullChainError`.
- `FullChainState { manager, jwt_secret, jwt_alg, jwt_audience, auth, obs }` (`FullChainState::from_env()` and `FullChainState::new(manager)` constructors).



---

# Full Python <-> Rust Parity Matrix and Deployment Reference (Worker D)

Verified against Python commit `9496a68` (AST route extraction + source reading of `full_chain_manager.py`,
`rate_limit.py`, `gateway/app.py`, `gateway/core_routes.py`, `gateway/portal_helpers.py`, `observability.py`,
`agent_memory_service/app.py`, `docker-compose.yml`, `docker-compose.prod.yml`, `deploy/Caddyfile`, `.env.template`,
`env.min.example`, `env.full.example`, `Dockerfile`).

## 4. Route Count Verification and Counting Rules

Exact route counts extracted from `9496a68` via AST decorators:

| Surface | Source file | Method+path count | Distinct path count | Notes |
|---|---|---:|---:|---|
| Portal API | `agent_runtime/product/gateway/portal_routes.py` (`APIRouter(prefix="/portal/v1")`) | **39** | **30** | Includes dual-method routes on `/agents`, `/tools/policy`, `/workspace/config`, `/workspace/secrets`, `/admin/quotas`, `/workspaces/{id}`, `/workspaces/{id}/members`, `/admin/users`, `/admin/users/{u}` |
| Core gateway | `agent_runtime/product/gateway/core_routes.py` | **20** | **20** | 3 health routes (`/health`, `/healthz`, `/readyz`) + 8 `/v1/full-chain/*` + `GET /v1/agents` + 4 memory proxies + 5 chat/runs (`POST /v1/chat`, `POST /v1/chat/stream`, `GET /v1/runs`, `GET /v1/runs/{trace_id}` — note that's 4; `20 = 3 + 8 + 1 + 4 + 4`) |
| Product Gateway `app.py` (`core_router` + `portal_router`) | `gateway/app.py` | **59** | **50** | `39 + 20 = 59` (FastAPI's 4 built-in docs endpoints `/openapi.json`, `/docs`, `/docs/oauth2-redirect`, `/redoc` excluded) |
| Memory service | `agent_memory_service/app.py` | **8** | **8** | `GET /health`, `GET /v1/memory/status`, and 6 `POST /v1/memory/*` |
| **Canonical Python API union** (`gateway` ∪ `memory service`, deduplicating the 5 shared method+paths `GET /health`, `POST /v1/memory/{write,search,read,get}`) | both | **62** | **53** | Plus `/metrics` (Rust observability endpoint; Python `9496a68` gateway/memory service do **not** mount `/metrics` — verified via git grep) and `/metrics.json` -> **64** canonical Rust mounted method+paths corresponding to Python surfaces |
| Embedding service (separate optional microservice) | `embedding_service.py` | **2** | **2** | `GET /health`, `POST /v1/embeddings` (Python service on port 7999; not an `amf` route — kept as optional `embedding` compose container) |
| **"72-route" task arithmetic** | 39 portal + 20 core + 8 memory-service (counted **without** cross-app deduplication, i.e. the 5 shared routes listed under both Python processes) + `/metrics` + `/healthz` + `/readyz` + `/health` details (+3 non-portal health/metrics summary rows = 72) | **72** (additive surface count: `39+20+8+5 = 72`; alternatively `62` unique method+paths + `/healthz` emphasis + `/metrics` + `/metrics.json` + 8 cross-cutting middleware/deployment contract rows) | — | Every distinct method+path across all three Python apps is listed once below, **plus** explicit entries for `/metrics`, `/metrics.json`, `/healthz`, `/health`, `/readyz`, and the `embedding_service.py` routes — **nothing omitted**; count reconciliation is explicit so no row is double-counted by mistake. |

> Note on counting: `39 (portal) + 20 (core) + 8 (memory service)` sums to **67** route registrations across three
> Python processes, which collapse to **62 distinct method+path endpoints** because `GET /health` and four
> `/v1/memory/*` POST routes exist on both gateway and memory service. Adding `/metrics` and `/metrics.json`
> gives **64 distinct Rust endpoints** derived from Python surfaces. The "72-route" brief figure comes from
> additive counting (`39+20+8 + /metrics + /healthz + /healthz details + /readyz details ...`); this document
> lists **all 67 Python route registrations** (sections 5.1–5.3, with explicit overlap flags) **plus** all
> additional Rust `/metrics`, `/metrics.json`, and optional `embedding_service` routes (section 5.4).

### 5.1 Portal `/portal/v1/*` — **39 method+path endpoints** (30 distinct paths)

Router: `crates/amf-portal/src/lib.rs` (`portal_router()` / `router(state)`), merged outside PR#2 service-key `auth_middleware` and authenticated inside handlers via `resolve_portal_identity` (Bearer `Authorization` takes precedence over `portal_access_token` cookie, matching Python). Outer `amf-ops` login rate limiter throttles `/signup`, `/login`, `/token/refresh`.

| # | Method | Path | Python handler (`portal_routes.py` @ `9496a68`) | Rust handler (`crates/amf-portal`) | Parity status | Notes |
|---|---|---|---|---|---|---|
| 1 | `POST` | `/portal/v1/signup` | `portal_signup` (L362) | `handlers::signup` | Full | Public when `PORTAL_SIGNUP_ENABLED=1` (exact `"1"` check matches Python), else 403; rate-limited by `amf-ops`. |
| 2 | `POST` | `/portal/v1/login` | `portal_login` (L376) | `handlers::login` | Full | Sets HttpOnly `portal_access_token` / `portal_refresh_token` cookies + JSON tokens; rate-limited by `amf-ops`. |
| 3 | `POST` | `/portal/v1/token/refresh` | `portal_refresh` (L404) | `handlers::token_refresh` | Full | Body `refresh_token` or cookie; atomic rotation; sets new cookies; rate-limited by `amf-ops`. |
| 4 | `POST` | `/portal/v1/logout` | `portal_logout` (L443) | `handlers::logout` | Full | Revokes refresh family + clears cookies. |
| 5 | `POST` | `/portal/v1/password/change` | `portal_change_password` (L467) | `handlers::password_change` | Full | Bearer/cookie JWT; verifies current password, updates hash, revokes tokens. |
| 6 | `GET` | `/portal/v1/me` | `portal_me` (L488) | `handlers::me` | Full | `{id, email, role, created_at}` (live-verified 200). |
| 7 | `GET` | `/portal/v1/tools` | `portal_list_tools` (L503) | `handlers::list_tools` | Partial | Grouped builtin + config MCP tools; dynamic Python plugin discovery is limited (see MCP gaps). |
| 8 | `GET` | `/portal/v1/agents` | `portal_list_agents` (L550) | `handlers::list_agents` | Full | Builtin + tenant custom agents (`code-assistant`, `pm-minimal` context; live-verified 200). |
| 9 | `POST` | `/portal/v1/agents` | `portal_upsert_agent` (L596) | `handlers::upsert_agent` | Full | Upserts tenant custom agent in `portal_config.json` (live-verified 200). |
| 10 | `DELETE` | `/portal/v1/agents/{agent_id}` | `portal_delete_agent` (L645) | `handlers::delete_agent` | Full | Deletes tenant custom agent (live-verified 200). |
| 11 | `GET` | `/portal/v1/tools/status` | `portal_tools_status` (L663) | `handlers::tools_status` | Full | Workspace tool status summary (live-verified 200). |
| 12 | `GET` | `/portal/v1/tools/policy` | `portal_get_tool_policy` (L725) | `handlers::get_tool_policy` | Full | Reads `workspace_tool_policies` (`allowlist`, `denylist`, `overrides`) (live-verified 200). |
| 13 | `POST` | `/portal/v1/tools/policy` | `portal_set_tool_policy` (L740) | `handlers::set_tool_policy` | Full | Writes tool policy (live-verified 200). |
| 14 | `GET` | `/portal/v1/workspace/config` | `portal_get_workspace_config` (L761) | `handlers::get_workspace_config` | Full | Reads workspace config (live-verified 200). |
| 15 | `GET` | `/portal/v1/workspace/secrets` | `portal_get_workspace_secrets` (L787) | `handlers::get_workspace_secrets` | Full | Returns configured key names without plaintext values (live-verified 200). |
| 16 | `POST` | `/portal/v1/workspace/secrets` | `portal_set_workspace_secrets` (L810) | `handlers::set_workspace_secrets` | Full | Encrypts values using Fernet-compatible `PORTAL_SECRETS_KEY` (live-verified 200). |
| 17 | `POST` | `/portal/v1/workspace/config` | `portal_set_workspace_config` (L842) | `handlers::set_workspace_config` | Partial | Saves workspace prompt/MCP config and inline secrets; strict `AGENT_WORKSPACE_MCP_*` SSRF host allowlist is not enforced on save. |
| 18 | `POST` | `/portal/v1/workspace/apply` | `portal_apply_workspace_config` (L900) | `handlers::apply_workspace_config` | Gap (B1) | `handlers.rs:1160` stub returns `200` with `namespaces: []` without MCP discovery or SSRF/private-host guard (`test_workspace_config_and_secrets` fails expecting 400 on `127.0.0.1` MCP URL with `AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE=0`). |
| 19 | `POST` | `/portal/v1/memory/read` | `portal_memory_read` (L923) | `handlers::memory_read` | Full | Proxies `/v1/memory/read` to `default_memory_service_url` forwarding user JWT/cookie and `x-workspace-id`. |
| 20 | `POST` | `/portal/v1/memory/stats` | `portal_memory_stats` (L965) | `handlers::memory_stats` | Full | Proxies `/v1/memory/stats` (live-verified 200). |
| 21 | `POST` | `/portal/v1/memory/index/rebuild` | `portal_memory_index_rebuild` (L987) | `handlers::memory_index_rebuild` | Full (env-gated) | Proxies `/v1/memory/index/rebuild`; requires `AGENT_MEMORY_INDEX_REBUILD_ENABLED=1` (403 otherwise, matching Python). |
| 22 | `GET` | `/portal/v1/monitoring/metrics` | `portal_metrics` (L1011) | `handlers::monitoring_metrics` | Full | Queries `ObsStore` metrics for tenant/workspace (live-verified 200). |
| 23 | `GET` | `/portal/v1/monitoring/audit` | `portal_audit` (L1068) | `handlers::monitoring_audit` | Full | Queries `ObsStore` audit events (live-verified 200). |
| 24 | `GET` | `/portal/v1/monitoring/metrics/export` | `portal_metrics_export` (L1115) | `handlers::monitoring_metrics_export` | Full | CSV export `Content-Disposition: attachment; filename=metrics.csv` (live-verified 200). |
| 25 | `GET` | `/portal/v1/monitoring/audit/export` | `portal_audit_export` (L1149) | `handlers::monitoring_audit_export` | Full | CSV export `audit.csv` (live-verified 200). |
| 26 | `GET` | `/portal/v1/admin/usage` | `portal_admin_usage` (L1191) | `handlers::admin_usage` | Full | Usage summary from `UsageStore` (live-verified 200). |
| 27 | `GET` | `/portal/v1/admin/quotas` | `portal_list_admin_quotas` (L1221) | `handlers::list_admin_quotas` | Full | Lists quotas from `UsageStore` (live-verified 200). |
| 28 | `POST` | `/portal/v1/admin/quotas` | `portal_set_admin_quota` (L1247) | `handlers::set_admin_quota` | Full | Sets `monthly_token_quota`/`enabled` (live-verified 200); chat enforces quota pre-LLM. |
| 29 | `GET` | `/portal/v1/workspaces` | `portal_list_workspaces` (L1290) | `handlers::list_workspaces` | Full | Lists workspaces (live-verified 200). |
| 30 | `GET` | `/portal/v1/workspaces/{workspace_id}` | `portal_get_workspace` (L1326) | `handlers::get_workspace` | Full | Workspace detail (live-verified 200). |
| 31 | `DELETE` | `/portal/v1/workspaces/{workspace_id}` | `portal_delete_workspace` (L1358) | `handlers::delete_workspace` | Full | Deletes workspace config and members (live-verified 404 for unknown workspace). |
| 32 | `GET` | `/portal/v1/workspaces/{workspace_id}/members` | `portal_list_workspace_members` (L1375) | `handlers::list_workspace_members` | Full | Lists members (live-verified 200). |
| 33 | `POST` | `/portal/v1/workspaces/{workspace_id}/members` | `portal_add_workspace_member` (L1388) | `handlers::add_workspace_member` | Full | Adds/updates member role (live-verified 200). |
| 34 | `DELETE` | `/portal/v1/workspaces/{workspace_id}/members/{user_id}` | `portal_delete_workspace_member` (L1428) | `handlers::delete_workspace_member` | Full | Removes member (live-verified 200). |
| 35 | `GET` | `/portal/v1/admin/users` | `portal_list_admin_users` (L1448) | `handlers::list_admin_users` | Full | Platform-admin user list (live-verified 200). |
| 36 | `POST` | `/portal/v1/admin/users` | `portal_create_admin_user` (L1468) | `handlers::create_admin_user` | Gap (B1) | `password` `< 8` chars returns `400` from handler instead of Pydantic `422` (`AdminUserCreateRequest.password Field(min_length=8)`). `test_admin_users_crud_and_guards` fails on this exact status. |
| 37 | `PATCH` | `/portal/v1/admin/users/{username}` | `portal_update_admin_user` (L1517) | `handlers::update_admin_user` | Full | Updates tenant/role with self/last-admin guards (live-verified 200). |
| 38 | `POST` | `/portal/v1/admin/users/{username}/password` | `portal_reset_admin_user_password` (L1587) | `handlers::reset_admin_user_password` | Full | Resets password (min 8 chars -> 400 otherwise) (live-verified 200/400). |
| 39 | `DELETE` | `/portal/v1/admin/users/{username}` | `portal_delete_admin_user` (L1639) | `handlers::delete_admin_user` | Full | Deletes user and cleans up quotas (live-verified 200). |

### 5.2 Core gateway (`core_routes.py`) — **20 method+path endpoints**

Routes mounted by `crates/amf-api` (`health`, `readyz`, 4 memory proxy paths), `crates/amf-fullchain` (`healthz` + 8 `/v1/full-chain/*`), and `crates/amf-chat-http` (`/v1/chat`, `/v1/chat/stream`, `/v1/runs`, `/v1/runs/{trace_id}`, `/v1/agents`).

| # | Method | Path | Python handler (`core_routes.py` @ `9496a68`) | Rust handler / crate | Parity status | Notes |
|---|---|---|---|---|---|---|
| 1 | `GET` | `/health` | `health` (L484) | `health_handler` (`crates/amf-api`) | Differs (auth) | Mounted inside `amf-api` `protected_memory_router` (`auth_middleware`) -> returns `401` unauthenticated instead of Python gateway's public `200 {"ok":true}` (Python memory-service `/health` is also public `{"status":"healthy","message":"Memory service is running"}`). With service key/JWT returns `200` detailed health JSON. |
| 2 | `GET` | `/healthz` | `healthz` (L489) | `healthz` (`crates/amf-fullchain/src/routes.rs`) | Full | Public `200 {"ok":true}` — exact match (owned by Worker D). |
| 3 | `GET` | `/readyz` | `readyz` (L494) | `readyz_handler` (`crates/amf-api`) | Differs (coordinator fix in `amf-api`) | Mounted inside `amf-api` `protected_memory_router` -> `401` unauthenticated (`test_health_healthz_readyz_and_fake_jobs_absent` fails on this). With auth returns `{status:'ready'|'not_ready',...}` rather than Python `{ok,dependencies}`. Coordinator is moving `/readyz` public in `amf-api` at integration. |
| 4 | `GET` | `/v1/full-chain/dependencies` | `full_chain_dependencies` (L511) | `full_chain_dependencies` (`crates/amf-fullchain/src/routes.rs`) | Full | Exact RBAC + control flag; concurrent bounded probes (`redis`, `neo4j`, `embedding`, `memory`, plus `postgres` in map when checked); `503 {"detail":"dependency <name> not ready: <detail>"}` on first failed gate dependency, else `200 {"status":"success","data":{...}}`. Never hangs (default 800 ms budget). |
| 5 | `GET` | `/v1/agents` | `list_agents` (L536) | `list_agents_handler` (`crates/amf-chat-http`) | Gap (B2) | `crates/amf-chat-http/src/lib.rs` calls `resolve_portal_identity` (requires JWT/cookie), so unauthenticated request returns `401` even when `AGENT_GATEWAY_API_KEY` is unset (`test_list_agents_endpoint` fails). Python uses `Depends(_require_api_key)`: 200 public when `AGENT_GATEWAY_API_KEY` unset, else 401 without matching `x-api-key`. |
| 6 | `GET` | `/v1/full-chain/status` | `full_chain_status` (L549) | `full_chain_status` (`crates/amf-fullchain/src/routes.rs`) | Full | Exact Python `_require_api_key` + `_require_full_chain_rbac` + action allowlist + control flag order; scoped by `(tenant_id, workspace_id)`; returns `{pid, started_at_s, log_path}`. |
| 7 | `GET` | `/v1/full-chain/services` | `full_chain_services` (L577) | `full_chain_services` (`crates/amf-fullchain/src/routes.rs`) | Full | Returns `services: ["memory_service","gateway","distill_worker"]` (exact 3 Python known services). |
| 8 | `POST` | `/v1/full-chain/stop` | `full_chain_stop` (L590) | `full_chain_stop` (`crates/amf-fullchain/src/routes.rs`) | Full | Stops all services in caller's `(tenant_id, workspace_id)` scope via process groups; `200 {"status":"success"}`. |
| 9 | `GET` | `/v1/full-chain/logs` | `full_chain_logs` (L604) | `full_chain_logs` (`crates/amf-fullchain/src/routes.rs`) | Full | Scoped `logs/full_chain/t_<tenant>__ws_<ws>/<service>.log`; `tail` clamped `[1,2000]`; `404 {"detail":"log not found"}` when missing; path-traversal safe. Verified by `610872e` `test_full_chain_logs_and_stream_with_temp_log_files`. |
| 10 | `GET` | `/v1/full-chain/logs/stream` | `full_chain_logs_stream` (L631) | `full_chain_logs_stream` (`crates/amf-fullchain/src/routes.rs`) | Full | SSE `text/event-stream`, `data: <line>` frames, sleeps `interval_s` between lines (never after `max_events`), `tail>=0`, `max_events>=1`, `404` on missing file. Verified by `610872e`. |
| 11 | `POST` | `/v1/full-chain/start` | `full_chain_start` (L671) | `full_chain_start` (`crates/amf-fullchain/src/routes.rs`) | Full (hardened) | Spawns `memory_service` (`amf serve` on `memory_port`) + `gateway` (`amf serve` on `gateway_port`) + optional `distill_worker` (`amf-distill-worker`) in new process groups with clean upstream env; port `<1024` or `>65535` -> `400`; readiness poll (`require_dependencies_healthy`) rolls back spawned processes on failure (`503`). |
| 12 | `POST` | `/v1/full-chain/restart` | `full_chain_restart` (L748) | `full_chain_restart` (`crates/amf-fullchain/src/routes.rs`) | Full (hardened) | Parses `FullChainStartRequest`, forces `restart=true` (stops target services first so new PIDs bind cleanly — Python's `full_chain_start` ignored `req.restart` and reused old PIDs, so this is an intentional leak-proof improvement; end state matches restart contract). |
| 13 | `POST` | `/v1/memory/write` | `memory_write` (L856) | `write_handler` (`crates/amf-api`) | Full (canonical PR#2) | Service key or JWT; server-derived `tenant_id`/`workspace_id`/`actor_user_id`. Note: canonical Rust `sanitize_client_actor_fields` rejects spoofed `actor_user_id`/`actor_role` with `403` (documented in `parity-tests/README.md` agreement). |
| 14 | `POST` | `/v1/memory/search` | `memory_search` (L909) | `search_handler` (`crates/amf-api`) | Full | Service key or JWT; tenant/workspace scope applied server-side. |
| 15 | `POST` | `/v1/memory/read` | `memory_read` (L945) | `read_handler` (`crates/amf-api`) | Full | Service key or JWT; per-user private tier scope. |
| 16 | `POST` | `/v1/memory/get` | `memory_get` (L991) | `get_handler` (`crates/amf-api`) | Full | Service key or JWT; path + line range read. |
| 17 | `POST` | `/v1/chat` | `chat` (L1024) | `chat_handler` (`crates/amf-chat-http`) | Full | JWT/cookie + `x-workspace-id` required; workspace RBAC, quota pre-check, context assembly, async distill enqueue (verified by parity suite). |
| 18 | `POST` | `/v1/chat/stream` | `chat_stream` (L2089) | `chat_stream_handler` (`crates/amf-chat-http`) | Full | SSE events `meta`/`token`/`tool`/`error`/`done` (`text/event-stream`); verified by parity tests (latest full run passed all stream tests). |
| 19 | `GET` | `/v1/runs` | `list_runs` (L2230) | `list_runs_handler` (`crates/amf-chat-http`) | Full | Returns `{runs: [...], total: int}` (live-verified 200). |
| 20 | `GET` | `/v1/runs/{trace_id}` | `get_run_trace` (L2313) | `get_run_trace_handler` (`crates/amf-chat-http`) | Full | Returns trace detail or `404` (live-verified 404 for unknown trace). |

### 5.3 Memory service (`agent_memory_service/app.py`) — **8 method+path endpoints** (7 `/v1/memory/*` + `GET /health`)

Python runs a separate memory service process (default port 8001) alongside the gateway (port 8080). Rust `amf serve` is a unified binary: all 8 method+paths are served by `crates/amf-api`, with 5 method+paths (`GET /health`, `POST /v1/memory/{write,search,read,get}`) shared with the gateway app and 3 additional (`POST /v1/memory/stats`, `POST /v1/memory/index/rebuild`, `GET /v1/memory/status`).

| # | Method | Path | Python handler (`app.py` @ `9496a68`) | Rust handler (`crates/amf-api`) | Parity status | Notes |
|---|---|---|---|---|---|---|
| 1 | `GET` | `/health` | `health_check` (L149) | `health_handler` (`crates/amf-api`) | Partial (auth) | Same `/health` route as gateway: currently requires service key/JWT in Rust; returns `{status:'healthy', message:'Memory service is running', profile, ...}` when authorized. |
| 2 | `POST` | `/v1/memory/stats` | `memory_stats` (L153) | `stats_handler` (`crates/amf-api`) | Full | Accepts `tenant_id`, `workspace_id` with service key (live-verified 200). |
| 3 | `POST` | `/v1/memory/write` | `file_first_write` (L171) | `write_handler` (`crates/amf-api`) | Full | Same unified route as gateway `/v1/memory/write`; service-key callers supply `tenant_id`/`workspace_id`. |
| 4 | `POST` | `/v1/memory/search` | `file_first_search` (L207) | `search_handler` (`crates/amf-api`) | Full | Same unified route as gateway `/v1/memory/search`. |
| 5 | `POST` | `/v1/memory/read` | `file_first_read` (L237) | `read_handler` (`crates/amf-api`) | Full | Same unified route as gateway `/v1/memory/read`. |
| 6 | `POST` | `/v1/memory/get` | `file_first_get` (L270) | `get_handler` (`crates/amf-api`) | Full | Same unified route as gateway `/v1/memory/get`. |
| 7 | `POST` | `/v1/memory/index/rebuild` | `file_first_rebuild` (L297) | `rebuild_handler` (`crates/amf-api`) | Full (env-gated) | Requires `AGENT_MEMORY_INDEX_REBUILD_ENABLED=1` (matches Python `file_first.py:1856`); otherwise `403 {"detail":"Index rebuild disabled"}` (live-verified). |
| 8 | `GET` | `/v1/memory/status` | `file_first_status` (L316) | `status_handler` (`crates/amf-api`) | Full | Returns `{"status":"success","data":{backend,profile,store,fts,...}}` (live-verified 200 with service key). |


### 5.4 Additional observability, health, and optional embedding endpoints

| # | Method | Path | Python equivalent | Rust handler / crate | Parity status | Notes |
|---|---|---|---|---|---|---|
| 1 | `GET` | `/metrics` | None in `9496a68` gateway/memory (Prometheus added in Rust PR #2) | `prometheus_handler` (`crates/amf-metrics`) | Rust addition (unauthenticated) | Text exposition format; verified live 200. Exempted from `auth_middleware`. |
| 2 | `GET` | `/metrics.json` | None in `9496a68` | `metrics_json_handler` (`crates/amf-metrics`) | Rust addition (unauthenticated) | JSON latency/uptime summary; verified live 200. |
| 3 | `GET` | `/openapi.json`, `/docs`, `/redoc` | FastAPI automatic routes on Python apps | Not mounted (404) | Intentionally absent (Rust Axum) | FastAPI built-in docs routes (4 routes); no Axum equivalent mounted (404 live-verified). |
| 4 | `GET` | `/portal-shell` | Helper `_portal_shell_html()` (not an HTTP route in Python `app.py`) | `portal_shell_handler` (`crates/amf-portal`) | Rust addition (toggleable) | Gated by `AMF_ENABLE_PORTAL_SHELL_ROUTE` (set `0` in `.env.rust.example` so Next.js `portal` is canonical). |
| 5 | `GET` | `/health` on `embedding` service (port 7999) | `embedding_service.py` `health_check` | Python ONNX container in profile `vector` (or external OpenAI-compatible endpoint) | External service parity | Optional local ONNX runner; probed by `/v1/full-chain/dependencies` (`embedding`). |
| 6 | `POST` | `/v1/embeddings` on `embedding` service (port 7999) | `embedding_service.py` `create_embeddings` | Python ONNX container in profile `vector` (or A102 / external OpenAI-compatible endpoint) | External service parity | Set `EMBEDDING_SERVICE_URL=http://embedding:7999/v1/embeddings` (or A102 URL). |

---

## 6. Worker D Owned Scope: Full-Chain, Rate Limit, Security Headers, CORS, Observability

### 6.1 `FullChainManager` (`crates/amf-fullchain/src/manager.rs`)

| Python behavior (`full_chain_manager.py`) | Rust implementation | Status |
|---|---|---|
| `_known_services = ["memory_service", "gateway", "distill_worker"]` | `known_services()` returns exact 3 names in exact order (task prose mentioned `embedding_service`, but Python source at `full_chain_manager.py:66` has these exact 3 — verified). | Full |
| `__init__(repo_root, logs_dir=None, pid_dir=None)` creates `logs/full_chain` and `.runtime/full_chain` | `FullChainConfig` + `FullChainManager::new`; dirs created **lazily on write** to keep read-only requests and temp-cwd tests from creating `.runtime` in checkout root. | Full (lazy-dir hardening) |
| `start(service, quiet=True)` idempotent for live child or live pid-file; merges `os.environ` + `service.env`; appends stdout/stderr to `<service>.log` when `quiet`; records `ProcessInfo(name, pid, started_at_s, cmd, log_path)` | Same semantics; merges inherited env with `service.env`; opens append log file and closes parent fd handles after spawn; records Unix epoch `started_at_s` (`f64`). | Full |
| `start_group(services, quiet, health_checks, health_timeout_s=10.0, rollback_on_failure=True)` | `start_group(services, quiet, health_urls, health_timeout_s, rollback_on_failure)` — polls each configured health URL with bounded 500 ms request timeout, rolls back already-started services in reverse order on spawn or health failure. | Full |
| `stop(service_name, timeout_s=2.0)` — SIGTERM, poll 50 ms up to timeout, then SIGKILL; returns `True`/`False`; unlinks pid file | Sends SIGTERM to **process group** and PID, polls `try_wait`, escalates to SIGKILL on process group + child and reaps; unlinks pid file. For untracked pid-file processes, signals PID and checks liveness. | Full (process-group hardening) |
| `stop_all()` stops all entries from `status()` | Stops all `status()` entries plus any tracked non-standard services. | Full |
| `status()` merges in-memory `_info` with live pid files (`started_at_s=0.0`, `cmd=[]`, `log_path=...`), unlinks dead pid files | Same, plus reaps dead child handles via `try_wait()` before reporting. | Full |
| `logs_path(service_name)` returns in-memory `log_path` or `logs_dir/<name>.log` if it exists | Checks live tracked entry path, then `t_<tenant>__ws_<ws>` scoped candidates (`FULL_CHAIN_REPO_ROOT` / `AMF_REPO_ROOT` / compile-time repo root / process cwd) with safe-character validation (blocks `../`). | Full |
| Python spawns `subprocess.Popen` without `start_new_session=True` (grandchildren can leak on rollback) | Rust spawns each child in its own Unix process group (`process_group(0)`), so rollback/stop kills the entire group — satisfies `test_full_chain_manager_rollback.py` and never leaks processes. | Full (improved safety) |

### 6.2 Rate limit, security headers, CORS, and observability

| Feature | Python `9496a68` behavior | Rust implementation (`crates/amf-ops`, `crates/amf-store/src/obs.rs`) | Status |
|---|---|---|---|
| Login rate limit paths & method | Only `POST` on `/portal/v1/login`, `/portal/v1/signup`, `/portal/v1/token/refresh` | `rate_limit_middleware` checks `Method::POST` and exact 3 paths. | Full |
| Defaults & env overrides | `LOGIN_RATE_LIMIT_MAX` (20, `max(1, ...)`), `LOGIN_RATE_LIMIT_WINDOW_S` (60, `max(1, ...)`), `LOGIN_RATE_LIMIT_DISABLED` (truthy `1/true/yes/on` case-insensitive) | Same; invalid ints fall back to defaults like Python `_int_env`; window stored as float duration. | Full |
| `DISABLE_RATE_LIMIT` | **Not used in Python** (`git grep DISABLE_RATE_LIMIT` finds 0 code references; only `LOGIN_RATE_LIMIT_DISABLED`). | `LOGIN_RATE_LIMIT_DISABLED` supported; `DISABLE_RATE_LIMIT` intentionally ignored (matches Python). | Full (exact Python behavior) |
| X-Forwarded-For & trusted proxies | Uses peer IP unless in `LOGIN_RATE_LIMIT_TRUSTED_PROXIES` (or `TRUSTED_PROXIES`); IP/CIDR/`strict=False`/`"*"` accepted; walks XFF right-to-left skipping trusted hops; non-trusted invalid candidate -> peer; all-trusted -> `chain[0]` | Implemented identically with pre-parsed IPv4/IPv6 CIDR masks (handles IPv6, CIDR host bits via mask, `*`, invalid entries skipped). | Full |
| Bounded memory & eviction | `MAX_TRACKED_IPS=10000`; evict stale `now - dq[-1] > window` and overflow oldest by last timestamp; if still full for a new IP -> 429 | Same + periodic sweep every 500 inserts (Python also has `len % 500 == 0`) and O(n) partial selection for bulk eviction (non-blocking in-memory mutex only). | Full |
| 429 body & Retry-After | `{"detail": "Too many attempts; please slow down."}` + `Retry-After: max(1, int(window - (now - dq[0])) + 1)` (int truncation + 1, not ceil) | Exact Python formula `((window_s - elapsed) as i64) + 1` clamped to `>=1`. | Full |
| Security headers | `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `Referrer-Policy: no-referrer`, `Permissions-Policy: camera=(), microphone=(), geolocation=()`; `Strict-Transport-Security: max-age=31536000; includeSubDomains` when `APP_ENV`/`ENVIRONMENT` in `{prod, production}`; `setdefault` (preserve handler headers) | `security_headers_middleware` uses `headers().contains_key` before insert (`setdefault` equivalent), runs outermost of inner ops layers so even 429 and 401 responses get headers. Verified live in dev & prod. | Full |
| CORS | **No `CORSMiddleware` in Python `app.py` @ `9496a68`** (Portal UI same-origin via Next rewrites; cross-origin browser calls not enabled by Python app). | Opt-in explicit origins via `PORTAL_CORS_ORIGINS` / `CORS_ALLOW_ORIGINS` / `AGENT_GATEWAY_CORS_ORIGINS` / `ALLOWED_ORIGINS` (defaults `*` with `credentials=false`; `*`+credentials never emitted). Configurable via `PORTAL_CORS_ALLOW_CREDENTIALS`. | Full + safe explicit CORS |
| Observability (`observability.py`) | `redact` masks keys matching `api[_-]?key\|token\|secret\|password` and Bearer/`sk-`/`password=` values; `InMemoryObservabilityStore` (5000 cap) and `RedisObservabilityStore` (`agent_gateway:audit`, `agent_gateway:metrics` lists with LTRIM); `AuditEvent`, `MetricPoint`; `log_structured_event` | `crates/amf-store/src/obs.rs` (`InMemoryObsStore`, `RedisObsStore` with same Redis keys and RPUSH+LTRIM, `redact_value`) owned by B1/store scaffold; full-chain handlers emit `full_chain.<action>` audit events when `FullChainState.obs` is provided. Structured JSON logging via `tracing` JSON subscriber. | Full (store crate) / Partial wiring of `FullChainState.obs` in `runtime_init.rs` (`obs` field left `None` by scaffold `runtime_init.rs` — noted for coordinator) |

### 6.3 Deployment parity (`Dockerfile.rust`, `docker-compose.rust.yml`, `docker-compose.rust.prod.yml`, Caddy, `.env.rust.example`)

See **[docs/RUST_DEPLOYMENT.md](RUST_DEPLOYMENT.md)** for full command and configuration details.

| Python deployment item (`docker-compose.yml`, `docker-compose.prod.yml`, `Dockerfile`, `deploy/Caddyfile`) | Rust counterpart | Status |
|---|---|---|
| Multi-stage image with server + worker | `Dockerfile.rust` builds `amf` (`amf-server`) and `amf-distill-worker` release binaries; runtime `debian:bookworm-slim` with `ca-certificates`, `curl`, `tini`; `/usr/local/bin/amf-entrypoint` runs server (`serve` / `AMF_CONTAINER_ROLE=server`) or worker (`distill_worker` / `worker` / `AMF_CONTAINER_ROLE=distill_worker`) and passes through `mcp`/`bench`/`status`. | Full |
| `redis` (`redis:7-alpine`, AOF, healthcheck) | `redis` service in both `docker-compose.rust.yml` and `docker-compose.rust.prod.yml` (`redis:7-alpine`, `--appendonly yes`, `redis_data` volume, `redis-cli ping` healthcheck). | Full |
| `memory` (`8001`, `AGENT_MEMORY_SERVICE_API_KEY`, never host-published) | `memory` service in both Rust compose files runs Rust `amf serve --port 8001` with `MEMORY_SERVICE_API_KEY` + `AGENT_MEMORY_SERVICE_API_KEY`, `expose: ["8001"]` and **no** `ports:`. | Full |
| `gateway` (`8080`) | `gateway` service runs Rust `amf serve --port 8080`; published on `${GATEWAY_PORT:-8080}` in dev, internal-only in prod. | Full |
| `distill_worker` (`scripts.memory_distill_worker`) | `distill_worker` runs `amf-distill-worker` (via `command: ["distill_worker"]` on the multi-binary image) with all `MEMORY_DISTILL_*` env mappings, Redis queue keys, LLM fallback, and `depends_on` healthy Redis and memory/gateway. | Full |
| `postgres` (`pgvector/pgvector:pg16`, `POSTGRES_DB/USER/PASSWORD`) | Present in both Rust compose files (`pgvector/pgvector:pg16`). In prod it is always enabled on internal network with `${POSTGRES_PASSWORD:?...}`; in dev it is profile `infra` (optional since default `simple` profile uses file-first SQLite FTS). `AGENT_MEMORY_PGVECTOR_DSN` wired into env; pgvector vector index is not active in Rust `local.rs` (Rust local index is SQLite FTS + optional Jina/vector clients — noted gap). | Full (service) / Partial (pgvector index backend) |
| `neo4j` (`neo4j:5`, `NEO4J_AUTH`) | Present in both Rust compose files on internal network (`neo4j_data`, `neo4j_logs` volumes); `NEO4J_URI`/`NEO4J_USER`/`NEO4J_PASSWORD` passed for probes. Rust local graph index is in-memory (not Neo4j-backed). | Full (service) / Partial (Neo4j graph backend) |
| `embedding` (local ONNX model service on 7999) | Profile `vector` service `embedding` on port 7999 (or set `EMBEDDING_SERVICE_URL` to external OpenAI-compatible endpoint like A102 without starting the Python model container). | Full (deployment options) |
| `portal` (Next.js from `portal-ui/Dockerfile`) | `portal` service builds `./portal-ui` (`portal-ui/Dockerfile` exists and runs `npm ci && npm run build`, starts `next start` on 3000). Env `NEXT_PUBLIC_API_BASE=""`, `PORTAL_API_PROXY_TARGET=http://gateway:8080`, `NEXT_PUBLIC_PORTAL_PORT`, `NEXT_PUBLIC_SHOW_TOOL_TRACE`. Calls match `/portal/v1/*` and `/v1/*` in `portal-ui/src/lib/api.ts` — no `portal-ui` code change needed. | Full |
| `caddy` TLS termination (`deploy/Caddyfile`, `{$CADDY_SITE_ADDRESS:localhost}`) | `caddy` service in `docker-compose.rust.prod.yml` publishes `80:80` and `443:443`, mounts inline config via Compose `configs.content` (`deploy/Caddyfile` and Python compose left untouched per ownership): routes API prefixes (`/portal/v1/*`, `/v1/*`, `/health`, `/healthz`, `/readyz`, `/metrics*`, `/api/*`) to `gateway:8080` and UI routes to `portal:3000`. Validated with real `caddy:2 caddy validate`. | Full |
| Secrets in compose (`${VAR:?set VAR}`) | Prod `docker-compose.rust.prod.yml` uses `${VAR:?set VAR in .env}` for `POSTGRES_PASSWORD`, `NEO4J_PASSWORD`, `AGENT_MEMORY_SERVICE_API_KEY`, `AGENT_GATEWAY_API_KEY`, `AUTH_JWT_SECRET`, `AUTH_REFRESH_TOKEN_HASH_SECRET`, `PORTAL_SECRETS_KEY`; zero hardcoded prod secrets. Dev `docker-compose.rust.yml` uses documented local-dev defaults. | Full |
| `AUTH_COOKIE_SECURE=1` in prod + HSTS + trusted proxy CIDRs | Prod sets `AUTH_COOKIE_SECURE: ${AUTH_COOKIE_SECURE:-1}`, `APP_ENV=production`, `LOGIN_RATE_LIMIT_TRUSTED_PROXIES: ${LOGIN_RATE_LIMIT_TRUSTED_PROXIES:-172.16.0.0/12,10.0.0.0/8,192.168.0.0/16}`, `FULL_CHAIN_CONTROL_ENABLED: ${FULL_CHAIN_CONTROL_ENABLED:-0}`. HSTS emitted by `amf-ops`. | Full |
| `env.min.example` / `env.full.example` / `.env.template` | `.env.rust.example` covers all core service, LLM, Redis, Postgres/pgvector, Neo4j, embedding, auth, rate limit, CORS, distill, MCP, full-chain, and portal UI vars. Full mapping table in section 7 below. | Full |

---

## 7. Environment Variable Mapping Table (Python `9496a68` -> Rust)

Status column meanings:
- **Honored in Rust**: read by Rust code (path shown), possibly with noted aliases or defaults.
- **Portal UI / Next.js**: consumed by the Next.js frontend or `next.config.js`.
- **Compose wiring only / container-consumed**: passed through in `docker-compose.rust*.yml` or used to configure backing containers (`POSTGRES_*` for the Postgres image, `NEO4J_AUTH` for Neo4j container).
- **Not read by Rust**: present in Python but not read by current Rust crates (gap or intentional scope exclusion such as TypeSafe external calls, per the agreed exclusions).

### 7.1 Worker D, ops, auth, security, full-chain, and Rust-specific env vars

| Env var | Status | Default (Rust) | Notes / aliases |
|---|---|---|---|
|
 
`
L
O
G
I
N
_
R
A
T
E
_
L
I
M
I
T
_
M
A
X
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
`
2
0
`
 
(
c
l
a
m
p
e
d
 
`
>
=
1
`
,
 
i
n
v
a
l
i
d
 
-
>
 
`
2
0
`
)
 
|
 
L
o
g
i
n
 
r
a
t
e
 
l
i
m
i
t
 
m
a
x
 
h
i
t
s
 
p
e
r
 
I
P
 
p
e
r
 
w
i
n
d
o
w
.
 
|


|
 
`
L
O
G
I
N
_
R
A
T
E
_
L
I
M
I
T
_
W
I
N
D
O
W
_
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
`
6
0
`
 
s
e
c
o
n
d
s
 
(
c
l
a
m
p
e
d
 
`
>
=
1
`
)
 
|
 
L
o
g
i
n
 
r
a
t
e
 
l
i
m
i
t
 
w
i
n
d
o
w
 
(
P
y
t
h
o
n
 
a
l
s
o
 
h
a
s
 
t
h
i
s
 
e
n
v
)
.
 
|


|
 
`
P
O
R
T
A
L
_
C
O
R
S
_
O
R
I
G
I
N
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
u
n
s
e
t
 
-
>
 
`
*
`
 
(
c
r
e
d
e
n
t
i
a
l
s
=
f
a
l
s
e
)
 
|
 
A
l
i
a
s
e
s
 
`
C
O
R
S
_
A
L
L
O
W
_
O
R
I
G
I
N
S
`
,
 
`
A
G
E
N
T
_
G
A
T
E
W
A
Y
_
C
O
R
S
_
O
R
I
G
I
N
S
`
,
 
`
A
L
L
O
W
E
D
_
O
R
I
G
I
N
S
`
.
 
P
y
t
h
o
n
 
`
a
p
p
.
p
y
`
 
h
a
s
 
n
o
 
C
O
R
S
 
m
i
d
d
l
e
w
a
r
e
.
 
|


|
 
`
C
O
R
S
_
A
L
L
O
W
_
O
R
I
G
I
N
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
a
l
i
a
s
 
o
f
 
`
P
O
R
T
A
L
_
C
O
R
S
_
O
R
I
G
I
N
S
`
 
|
 
C
o
m
m
a
-
s
e
p
a
r
a
t
e
d
 
o
r
i
g
i
n
s
.
 
|


|
 
`
A
G
E
N
T
_
G
A
T
E
W
A
Y
_
C
O
R
S
_
O
R
I
G
I
N
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
a
l
i
a
s
 
o
f
 
`
P
O
R
T
A
L
_
C
O
R
S
_
O
R
I
G
I
N
S
`
 
|
 
C
o
m
m
a
-
s
e
p
a
r
a
t
e
d
 
o
r
i
g
i
n
s
.
 
|


|
 
`
A
L
L
O
W
E
D
_
O
R
I
G
I
N
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
a
l
i
a
s
 
o
f
 
`
P
O
R
T
A
L
_
C
O
R
S
_
O
R
I
G
I
N
S
`
 
|
 
C
o
m
m
a
-
s
e
p
a
r
a
t
e
d
 
o
r
i
g
i
n
s
.
 
|


|
 
`
P
O
R
T
A
L
_
C
O
R
S
_
A
L
L
O
W
_
C
R
E
D
E
N
T
I
A
L
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
`
t
r
u
e
`
 
w
h
e
n
 
e
x
p
l
i
c
i
t
 
o
r
i
g
i
n
s
,
 
`
f
a
l
s
e
`
 
f
o
r
 
`
*
`
 
|
 
N
e
v
e
r
 
e
m
i
t
s
 
`
*
`
 
+
 
c
r
e
d
e
n
t
i
a
l
s
=
t
r
u
e
.
 
|


|
 
`
P
O
R
T
A
L
_
S
E
C
U
R
I
T
Y
_
H
E
A
D
E
R
S
_
E
N
A
B
L
E
D
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
o
p
s
`
)
 
|
 
`
t
r
u
e
`
 
|
 
S
e
t
 
t
o
 
`
0
`
/
`
f
a
l
s
e
`
 
t
o
 
d
i
s
a
b
l
e
 
s
e
c
u
r
i
t
y
 
h
e
a
d
e
r
s
.
 
|


|
 
`
A
U
T
H
_
J
W
T
_
A
U
D
I
E
N
C
E
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
,
 
`
a
m
f
-
s
t
o
r
e
`
)
 
|
 
`
p
o
r
t
a
l
`
 
|
 
M
a
t
c
h
e
s
 
P
y
t
h
o
n
 
`
d
e
c
o
d
e
_
a
c
c
e
s
s
_
t
o
k
e
n
(
a
u
d
=
'
p
o
r
t
a
l
'
)
`
.
 
|


|
 
`
A
M
F
_
R
U
N
T
I
M
E
_
D
I
R
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
)
 
 
|
 
`
.
/
.
r
u
n
t
i
m
e
`
 
|
 
D
i
r
e
c
t
o
r
y
 
f
o
r
 
`
p
o
r
t
a
l
_
a
u
t
h
.
d
b
`
,
 
`
u
s
a
g
e
.
d
b
`
,
 
`
p
o
r
t
a
l
_
c
o
n
f
i
g
.
j
s
o
n
`
.
 
|


|
 
`
P
O
R
T
A
L
_
A
U
T
H
_
D
B
 
/
 
P
O
R
T
A
L
_
A
U
T
H
_
D
B
_
P
A
T
H
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
)
 
 
|
 
`
<
A
M
F
_
R
U
N
T
I
M
E
_
D
I
R
>
/
p
o
r
t
a
l
_
a
u
t
h
.
d
b
`
 
|
 
`
P
O
R
T
A
L
_
A
U
T
H
_
D
B
`
 
t
a
k
e
s
 
p
r
e
c
e
d
e
n
c
e
.
 
|


|
 
`
U
S
A
G
E
_
D
B
 
/
 
P
O
R
T
A
L
_
U
S
A
G
E
_
D
B
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
)
 
 
|
 
`
<
A
M
F
_
R
U
N
T
I
M
E
_
D
I
R
>
/
u
s
a
g
e
.
d
b
`
 
|
 
S
Q
L
i
t
e
 
u
s
a
g
e
 
s
t
o
r
e
 
p
a
t
h
.
 
|


|
 
`
P
O
R
T
A
L
_
C
O
N
F
I
G
_
P
A
T
H
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
)
 
 
|
 
`
<
A
M
F
_
R
U
N
T
I
M
E
_
D
I
R
>
/
p
o
r
t
a
l
_
c
o
n
f
i
g
.
j
s
o
n
`
 
|
 
P
o
r
t
a
l
 
c
o
n
f
i
g
 
J
S
O
N
 
p
a
t
h
.
 
|


|
 
`
A
M
F
_
P
R
O
F
I
L
E
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
s
e
r
v
e
r
`
)
 
 
|
 
`
s
i
m
p
l
e
`
 
(
o
r
 
`
b
y
r
a
g
`
)
 
|
 
S
t
o
r
a
g
e
 
p
r
o
f
i
l
e
 
s
e
l
e
c
t
o
r
.
 
|


|
 
`
A
M
F
_
G
A
T
E
W
A
Y
_
U
P
S
T
R
E
A
M
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
s
e
r
v
e
r
`
)
 
|
 
u
n
s
e
t
 
|
 
H
T
T
P
 
m
e
m
o
r
y
 
b
a
c
k
e
n
d
 
U
R
L
 
f
o
r
 
s
p
l
i
t
 
d
e
p
l
o
y
m
e
n
t
s
 
(
`
-
-
u
p
s
t
r
e
a
m
-
u
r
l
`
 
f
a
l
l
b
a
c
k
)
.
 
|


|
 
`
A
M
F
_
E
N
A
B
L
E
_
P
O
R
T
A
L
_
R
O
U
T
E
S
 
/
 
A
M
F
_
E
N
A
B
L
E
_
C
H
A
T
_
R
O
U
T
E
S
 
/
 
A
M
F
_
E
N
A
B
L
E
_
F
U
L
L
_
C
H
A
I
N
_
R
O
U
T
E
S
 
/
 
A
M
F
_
E
N
A
B
L
E
_
P
O
R
T
A
L
_
S
H
E
L
L
_
R
O
U
T
E
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
)
 
|
 
`
1
`
 
(
e
x
c
e
p
t
 
s
h
e
l
l
 
`
1
`
 
i
n
 
c
o
d
e
;
 
c
o
m
p
o
s
e
 
s
e
t
s
 
s
h
e
l
l
 
`
0
`
)
 
|
 
T
o
g
g
l
e
 
r
o
u
t
e
 
g
r
o
u
p
 
m
o
u
n
t
s
.
 
|


|
 
`
A
M
F
_
B
O
O
T
S
T
R
A
P
_
A
D
M
I
N
_
U
S
E
R
N
A
M
E
 
/
 
A
M
F
_
B
O
O
T
S
T
R
A
P
_
A
D
M
I
N
_
P
A
S
S
W
O
R
D
 
/
 
A
M
F
_
B
O
O
T
S
T
R
A
P
_
A
D
M
I
N
_
T
E
N
A
N
T
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
a
p
i
`
)
 
 
|
 
u
n
s
e
t
;
 
c
o
m
p
o
s
e
 
d
e
v
 
s
e
t
s
 
`
a
d
m
i
n
`
 
|
 
B
o
o
t
s
t
r
a
p
 
a
d
m
i
n
 
c
r
e
a
t
i
o
n
 
o
n
 
s
t
a
r
t
u
p
.
 
|


|
 
`
F
U
L
L
_
C
H
A
I
N
_
R
E
P
O
_
R
O
O
T
 
/
 
A
M
F
_
R
E
P
O
_
R
O
O
T
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
f
u
l
l
c
h
a
i
n
`
)
 
|
 
u
n
s
e
t
 
-
>
 
c
o
m
p
i
l
e
-
t
i
m
e
 
r
e
p
o
 
r
o
o
t
 
-
>
 
c
w
d
 
|
 
O
v
e
r
r
i
d
e
s
 
P
y
t
h
o
n
 
`
_
R
E
P
O
_
R
O
O
T
`
 
f
o
r
 
`
l
o
g
s
/
f
u
l
l
_
c
h
a
i
n
/
t
_
<
t
e
n
a
n
t
>
_
_
w
s
_
<
w
s
>
`
 
l
o
o
k
u
p
.
 
|


|
 
`
F
U
L
L
_
C
H
A
I
N
_
D
E
P
_
P
R
O
B
E
_
T
I
M
E
O
U
T
_
M
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
f
u
l
l
c
h
a
i
n
`
)
 
|
 
`
8
0
0
`
 
(
5
0
.
.
5
0
0
0
 
m
s
)
 
|
 
P
e
r
-
p
r
o
b
e
 
t
i
m
e
o
u
t
 
b
u
d
g
e
t
 
f
o
r
 
`
/
v
1
/
f
u
l
l
-
c
h
a
i
n
/
d
e
p
e
n
d
e
n
c
i
e
s
`
.
 
|


|
 
`
A
M
F
_
F
U
L
L
_
C
H
A
I
N
_
A
M
F
_
B
I
N
 
/
 
A
M
F
_
F
U
L
L
_
C
H
A
I
N
_
W
O
R
K
E
R
_
B
I
N
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
(
`
c
r
a
t
e
s
/
a
m
f
-
f
u
l
l
c
h
a
i
n
`
)
 
|
 
s
i
b
l
i
n
g
 
b
i
n
a
r
y
 
o
f
 
r
u
n
n
i
n
g
 
`
a
m
f
`
 
|
 
E
x
p
l
i
c
i
t
 
b
i
n
a
r
y
 
p
a
t
h
s
 
s
p
a
w
n
e
d
 
b
y
 
`
/
v
1
/
f
u
l
l
-
c
h
a
i
n
/
s
t
a
r
t
`
.
 
|


|
 
`
C
A
D
D
Y
_
S
I
T
E
_
A
D
D
R
E
S
S
`
 
|
 
H
o
n
o
r
e
d
 
i
n
 
R
u
s
t
 
c
o
m
p
o
s
e
 
(
`
d
o
c
k
e
r
-
c
o
m
p
o
s
e
.
r
u
s
t
.
p
r
o
d
.
y
m
l
`
)
 
|
 
`
l
o
c
a
l
h
o
s
t
`
 
|
 
C
a
d
d
y
 
H
T
T
P
S
 
s
i
t
e
 
n
a
m
e
 
(
a
u
t
o
m
a
t
i
c
 
A
C
M
E
 
f
o
r
 
r
e
a
l
 
d
o
m
a
i
n
s
)
.
 
|


|
 
`
P
O
R
T
A
L
_
A
P
I
_
P
R
O
X
Y
_
T
A
R
G
E
T
`
 
|
 
P
o
r
t
a
l
 
U
I
 
/
 
N
e
x
t
.
j
s
 
(
`
n
e
x
t
.
c
o
n
f
i
g
.
j
s
`
)
 
|
 
`
h
t
t
p
:
/
/
1
2
7
.
0
.
0
.
1
:
8
0
8
0
`
 
(
c
o
m
p
o
s
e
:
 
`
h
t
t
p
:
/
/
g
a
t
e
w
a
y
:
8
0
8
0
`
)
 
|
 
T
a
r
g
e
t
 
f
o
r
 
N
e
x
t
.
j
s
 
r
e
w
r
i
t
e
s
 
o
f
 
`
/
p
o
r
t
a
l
/
v
1
/
*
`
 
a
n
d
 
`
/
v
1
/
*
`
.
 
|

### 7.2 Complete mapping of all Python env vars found in `9496a68` (config, runtime, compose, env examples)

| `ADMIN_USER` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (e2e_suite.py)` | e2e_suite.py |
| `AGENT_CONVERSATION_TTL_SECONDS` | Honored in Rust (`conv.rs:100`) | `86400` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_EXPOSE_PREFERENCE_TOOL` | Not read by Rust | `see Python source (agent_memory_framework/demo_agent.py)` | agent_memory_framework/demo_agent.py |
| `AGENT_GATEWAY_API_KEY` | Honored in Rust (`routes.rs:214`) | `unset (API-key check skipped)` | agent_runtime/product/cli.py **Required in prod.** |
| `AGENT_GATEWAY_AUTH_TOKEN` | Not read by Rust | `see Python source (agent_runtime/product/cli.py)` | agent_runtime/product/cli.py |
| `AGENT_GATEWAY_HISTORY_ROUNDS` | Honored in Rust (`turn_loop.rs:124`) | `10` | agent_runtime/product/gateway/core_routes.py |
| `AGENT_GATEWAY_LLM_STREAMING` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_GATEWAY_MEMORY_URL_ALLOWLIST` | Honored in Rust (`lib.rs:106`) | `"" (empty)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_GATEWAY_STREAM_WITH_TOOLS` | Not read by Rust | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_GATEWAY_URL` | Not read by Rust | `see Python source (agent_runtime/product/cli.py)` | agent_runtime/product/cli.py |
| `AGENT_GATEWAY_WORKSPACE_ID` | Not read by Rust | `see Python source (agent_runtime/product/cli.py)` | agent_runtime/product/cli.py |
| `AGENT_GRAPH_CONTEXT_TOP_K` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_builder.py)` | agent_memory_framework/memory_runtime/context_builder.py |
| `AGENT_ID` | Not read by Rust | `see Python source (agent_memory_framework/factory.py)` | agent_memory_framework/factory.py |
| `AGENT_MCP_TOOL_DISCOVERY_CACHE_TTL_S` | Not read by Rust | `see Python source (agent_runtime/product/gateway/core_routes.py)` | agent_runtime/product/gateway/core_routes.py |
| `AGENT_MEMORY_ACCESS_TOKEN` | Not read by Rust | `see Python source (examples/langchain_gateway_agent.py)` | examples/langchain_gateway_agent.py |
| `AGENT_MEMORY_AGENT_ID` | Not read by Rust | `see Python source (examples/langchain_gateway_agent.py)` | examples/langchain_gateway_agent.py |
| `AGENT_MEMORY_BACKEND` | Honored in Rust (`local.rs:2117`) | `see Python source (agent_memory_service/orchestrator.py)` | agent_memory_service/orchestrator.py |
| `AGENT_MEMORY_CONTEXT_BUILDER` | Not read by Rust | `see Python source (agent_memory_framework/context.py)` | agent_memory_framework/context.py |
| `AGENT_MEMORY_DISABLE_JIEBA` | Not read by Rust | `see Python source (agent_memory_lib/text_processing.py)` | agent_memory_lib/text_processing.py |
| `AGENT_MEMORY_FILE_ROOT` | Honored in Rust (`local.rs:32`) | ``~/.agent_memory_service/workspaces` (Python) / configured root` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_GATEWAY_ACCESS_TOKEN` | Not read by Rust | `see Python source (agent_memory_lib/client.py)` | agent_memory_lib/client.py |
| `AGENT_MEMORY_GATEWAY_URL` | Not read by Rust | `see Python source (examples/langchain_gateway_agent.py)` | examples/langchain_gateway_agent.py |
| `AGENT_MEMORY_GRAPH_ENABLED` | Deprecated & ignored — the `graph` memory tier (`kg_relation`) was removed in the 3-tier refactor; setting it has no effect | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_INDEX_AUTO_REBUILD_FAILURE_BACKOFF_S` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_CHECK_INTERVAL_S` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_INDEX_AUTO_REBUILD_STALE_COOLDOWN_S` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_INDEX_REBUILD_ENABLED` | Honored in Rust (`local.rs:41`) | ``0` (rebuild disabled unless truthy)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_INDEX_STALE_SCAN_MAX_FILES` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_MCP_CONFIG` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `AGENT_MEMORY_MCP_SERVERS` | Not read by Rust | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_MEMORY_MCP_STDIO` | Not read by Rust | `see Python source (agent_memory_framework/plugins.py)` | agent_memory_framework/plugins.py |
| `AGENT_MEMORY_PARALLEL_WORKERS` | Not read by Rust | `see Python source (agent_memory_framework/feature_flags.py)` | agent_memory_framework/feature_flags.py |
| `AGENT_MEMORY_PGVECTOR_CONNECT_TIMEOUT_S` | Not read by Rust | `see Python source (agent_memory_service/file_first/index_pgvector.py)` | agent_memory_service/file_first/index_pgvector.py |
| `AGENT_MEMORY_PGVECTOR_DIM` | Not read by Rust | `see Python source (agent_memory_service/file_first/index_pgvector.py)` | agent_memory_service/file_first/index_pgvector.py |
| `AGENT_MEMORY_PGVECTOR_DSN` | Honored in Rust (`dependencies.rs:339`) | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_PGVECTOR_TABLE` | Not read by Rust | `see Python source (agent_memory_service/file_first/index_pgvector.py)` | agent_memory_service/file_first/index_pgvector.py |
| `AGENT_MEMORY_POSTGRES_DSN` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV` | Honored in Rust (`lib.rs:90`) | ``0` (forbidden in prod)` | agent_memory_service/app.py |
| `AGENT_MEMORY_SERVICE_API_KEY` | Honored in Rust (`byrag.rs:38`) | `alias of `MEMORY_SERVICE_API_KEY` (memory auth accepts either)` | agent_memory_lib/client.py **Required in prod.** |
| `AGENT_MEMORY_TENANT_ID` | Not read by Rust | `see Python source (examples/langchain_gateway_agent.py)` | examples/langchain_gateway_agent.py |
| `AGENT_MEMORY_USER_ID` | Not read by Rust | `see Python source (examples/langchain_gateway_agent.py)` | examples/langchain_gateway_agent.py |
| `AGENT_MEMORY_VECTOR_ASYNC_INDEX` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_VECTOR_BACKEND` | Honored in Rust (`dependencies.rs:360`) | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_VECTOR_ENABLED` | Honored in Rust (`dependencies.rs:357`) | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_VECTOR_INDEX_WORKERS` | Not read by Rust | `see Python source (agent_memory_service/backends/file_first.py)` | agent_memory_service/backends/file_first.py |
| `AGENT_MEMORY_WORKSPACE_ID` | Not read by Rust | `see Python source (examples/langchain_gateway_agent.py)` | examples/langchain_gateway_agent.py |
| `AGENT_OBSERVABILITY_AUDIT_KEY` | Honored in Rust (`obs.rs:268`) | `agent_gateway:audit` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_OBSERVABILITY_MAX_EVENTS` | Honored in Rust (`obs.rs:258`) | `50000` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_OBSERVABILITY_MAX_METRICS` | Honored in Rust (`obs.rs:262`) | `50000` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_OBSERVABILITY_METRIC_KEY` | Honored in Rust (`obs.rs:270`) | `agent_gateway:metrics` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_OBSERVABILITY_REDIS_ENABLED` | Honored in Rust (`runtime_init.rs:80`) | ``0` (in-memory obs store by default)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_PREF_CONTEXT_MAX` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_builder.py)` | agent_memory_framework/memory_runtime/context_builder.py |
| `AGENT_PREF_VALUE_MAXLEN` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_builder.py)` | agent_memory_framework/memory_runtime/context_builder.py |
| `AGENT_REFERENCE_RUNTIME_GLOBAL_TOOLS_ENABLED` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `AGENT_STEP_MODE_ENABLED` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/core_routes.py)` | agent_runtime/product/gateway/core_routes.py |
| `AGENT_STM_CONTEXT_LAST_K` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_builder.py)` | agent_memory_framework/memory_runtime/context_builder.py |
| `AGENT_WORKSPACE_MCP_HTTP_ALLOWED_HOSTS` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_WORKSPACE_MCP_HTTP_ALLOW_PRIVATE` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_WORKSPACE_MCP_STDIO_ALLOWED_COMMANDS` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_WORKSPACE_MCP_STDIO_ENABLED` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `AGENT_WORKSPACE_MCP_USE_OPERATOR_FALLBACK` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (agent_runtime/product/gateway/portal_helpers.py)` | agent_runtime/product/gateway/portal_helpers.py |
| `APP_ENV` | Honored in Rust (`crypto.rs:34`) | ``development` / unset (prod when `prod` or `production`)` | agent_memory_service/app.py |
| `AUTH_ACCESS_TOKEN_EXPIRES_IN_S` | Honored in Rust (`lib.rs:121`) | `3600` | agent_runtime/product/gateway/portal_routes.py |
| `AUTH_COOKIE_SECURE` | Honored in Rust (`handlers.rs:193`) | `prod -> 1, else 0` | agent_runtime/product/gateway/portal_helpers.py Enable HTTPS in prod (`1` / real domain). |
| `AUTH_JWT_ALG` | Honored in Rust (`lib.rs:102`) | `HS256` | agent_runtime/product/auth_tokens.py |
| `AUTH_JWT_SECRET` | Honored in Rust (`crypto.rs:52`) | ``dev-secret` (rejected in prod by Rust `ApiConfig::validate`)` | .env.template **Required in prod.** |
| `AUTH_REFRESH_TOKEN_HASH_SECRET` | Honored in Rust (`auth.rs:217`) | ``dev-secret` in Python (prod must override; Rust reads it too)` | agent_runtime/product/auth_store.py **Required in prod.** |
| `AUTH_REFRESH_TOKEN_TTL_S` | Honored in Rust (`auth.rs:533`) | `2592000` | agent_runtime/product/auth_store.py |
| `AZURE_EMBEDDING_API_KEY` | Honored in Rust (`jina.rs`, `dependencies.rs`) | `required with EMBEDDING_PROVIDER=azure` | config/agent_config.py |
| `AZURE_EMBEDDING_BASE_URL` | Honored in Rust (`jina.rs`, `dependencies.rs`) | `posts to <base>/embeddings without task field` | config/agent_config.py |
| `AZURE_EMBEDDING_DEPLOYMENT` | Honored in Rust (`jina.rs`, `dependencies.rs`) | `used as embedding model name` | config/agent_config.py |
| `AZURE_OPENAI_API_KEY` | Honored in Rust (`settings.rs:145`) | `None` | .env.template |
| `AZURE_OPENAI_API_STYLE` | Honored in Rust (`llm.rs:45`) | `auto` | agent_runtime/product/gateway/portal_helpers.py |
| `AZURE_OPENAI_API_VERSION` | Honored in Rust (`llm.rs:50`) | `2024-02-15-preview (Rust distill default)` | agent_memory_framework/llm_clients.py |
| `AZURE_OPENAI_DEPLOYMENT` | Honored in Rust (`settings.rs:112`) | `None` | .env.template |
| `AZURE_OPENAI_ENDPOINT` | Honored in Rust (`settings.rs:153`) | `None` | .env.template |
| `AZURE_OPENAI_MODEL` | Honored in Rust (`runtime.rs:142`) | `falls back to `AZURE_OPENAI_DEPLOYMENT`` | agent_memory_framework/llm_clients.py |
| `CADDY_SITE_ADDRESS` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (deploy/.env.docker.example)` | deploy/.env.docker.example Enable HTTPS in prod (`1` / real domain). |
| `CONTEXT_PLANNER_AZURE_OPENAI_API_KEY` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_planner_settings.py)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `CONTEXT_PLANNER_AZURE_OPENAI_API_VERSION` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_planner_settings.py)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `CONTEXT_PLANNER_AZURE_OPENAI_DEPLOYMENT` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_planner_settings.py)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `CONTEXT_PLANNER_AZURE_OPENAI_ENDPOINT` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_planner_settings.py)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `CONTEXT_PLANNER_ENABLED` | Honored in Rust (`planner.rs:80`) | ``0`` | config/context_planner.env.example |
| `CONTEXT_PLANNER_MAX_ATTEMPTS` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `CONTEXT_PLANNER_MAX_OUTPUT_TOKENS` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (config/context_planner.env.example)` | config/context_planner.env.example |
| `CONTEXT_PLANNER_MODEL` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (config/context_planner.env.example)` | config/context_planner.env.example |
| `CONTEXT_PLANNER_OPENAI_API_KEY` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_planner_settings.py)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `CONTEXT_PLANNER_OPENAI_API_STYLE` | Not read by Rust | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `CONTEXT_PLANNER_OPENAI_BASE_URL` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/context_planner_settings.py)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `CONTEXT_PLANNER_PROVIDER` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (config/context_planner.env.example)` | config/context_planner.env.example |
| `CONTEXT_PLANNER_RETRY_BASE_SLEEP_S` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `CONTEXT_PLANNER_TEMPERATURE` | Compose wiring only (`docker-compose.rust.prod.yml` passes env; Python/Neo4j container consumes it) | `see Python source (config/context_planner.env.example)` | config/context_planner.env.example |
| `DOTENV_PATH` | Honored in Rust (`main.rs` dotenvy) | `loads specified .env file at startup without overriding existing process env; else loads .env` | agent_runtime/product/gateway/app.py |
| `EMBEDDING_BATCH_SIZE` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `EMBEDDING_DIMENSION` | Not read by Rust | `see Python source (e2e_suite.py)` | e2e_suite.py |
| `EMBEDDING_MODEL_NAME` | Honored in Rust (`jina.rs:60`) | `qwen3-embedding-0___6b (Rust Jina client may default differently)` | config/agent_config.py |
| `EMBEDDING_PROVIDER` | Honored in Rust (`dependencies.rs:296`) | `see Python source (config/agent_config.py)` | config/agent_config.py |
| `EMBEDDING_SERVICE_URL` | Honored in Rust (`dependencies.rs:317`) | `see Python source (config/agent_config.py)` | config/agent_config.py |
| `EMBEDDING_TIMEOUT` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `ENVIRONMENT` | Honored in Rust (`crypto.rs:35`) | `see Python source (agent_memory_service/app.py)` | agent_memory_service/app.py |
| `EXECUTION_LOOP_DEBUG` | Not read by Rust | `see Python source (agent_memory_framework/execution_loop.py)` | agent_memory_framework/execution_loop.py |
| `FULL_CHAIN_CONTROL_ALLOWED_ACTIONS` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `unset = all actions allowed` | agent_runtime/product/gateway/portal_helpers.py |
| `FULL_CHAIN_CONTROL_ALLOWED_TENANTS` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `unset = any platform-admin tenant` | agent_runtime/product/gateway/portal_helpers.py |
| `FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `unset = any workspace header` | agent_runtime/product/gateway/portal_helpers.py |
| `FULL_CHAIN_CONTROL_ENABLED` | Honored in Rust (`manager.rs:73`) | ``0` (must be exact string `"1"` to enable)` | agent_runtime/product/gateway/core_routes.py Keep `0` in prod unless explicitly required. |
| `GW_BASE` | Not read by Rust | `see Python source (e2e_suite.py)` | e2e_suite.py |
| `HOST` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `HOST_MODEL_PATH` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (deploy/.env.docker.example)` | deploy/.env.docker.example |
| `LLM_API_STYLE` | Honored in Rust (`settings.rs:138`) | `falls back to `OPENAI_API_STYLE` (`auto`)` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `LLM_PROVIDER` | Honored in Rust (`settings.rs:102`) | `azure (Python `env.min.example`); openai-like supported` | agent_memory_framework/llm_clients.py |
| `LOGIN_RATE_LIMIT_DISABLED` | Honored in Rust (`rate_limit.rs:150`) | ``0` / unset (truthy `1,true,yes,on` disables)` | agent_runtime/product/gateway/rate_limit.py |
| `LOGIN_RATE_LIMIT_TRUSTED_PROXIES` | Honored in Rust (`rate_limit.rs:140`) | `unset = trust NO proxies (XFF ignored); alias `TRUSTED_PROXIES`` | agent_runtime/product/gateway/rate_limit.py |
| `LOG_FILE` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `LOG_LEVEL` | Honored in Rust (`main.rs` EnvFilter) | ``INFO` (used when `RUST_LOG` unset/empty; `DEBUG`/`INFO`/`WARNING`/`ERROR` mapped)` | agent_runtime/product/logging_setup.py |
| `MCP_ENABLED` | Not read by Rust | `see Python source (agent_memory_framework/mcp_stdio_client.py)` | agent_memory_framework/mcp_stdio_client.py |
| `MCP_NAMESPACE` | Not read by Rust | `see Python source (agent_memory_framework/mcp_stdio_client.py)` | agent_memory_framework/mcp_stdio_client.py |
| `MCP_STDIO_ARGS` | Not read by Rust | `see Python source (agent_memory_framework/mcp_stdio_client.py)` | agent_memory_framework/mcp_stdio_client.py |
| `MCP_STDIO_COMMAND` | Not read by Rust | `see Python source (agent_memory_framework/mcp_stdio_client.py)` | agent_memory_framework/mcp_stdio_client.py |
| `MCP_TOOLS_ENABLED` | Not read by Rust | `see Python source (config/agent_config.py)` | config/agent_config.py |
| `MEMORY_CLIENT_POOL_CONNECTIONS` | Not read by Rust | `see Python source (agent_memory_lib/client.py)` | agent_memory_lib/client.py |
| `MEMORY_CLIENT_POOL_MAXSIZE` | Not read by Rust | `see Python source (agent_memory_lib/client.py)` | agent_memory_lib/client.py |
| `MEMORY_DISTILL_AZURE_OPENAI_API_KEY` | Honored in Rust (`settings.rs:141`) | `falls back to `AZURE_OPENAI_API_KEY`` | agent_runtime/memory_distill/distill_settings.py |
| `MEMORY_DISTILL_AZURE_OPENAI_API_VERSION` | Honored in Rust (`settings.rs:166`) | `2024-02-15-preview` | docker-compose.prod.yml |
| `MEMORY_DISTILL_AZURE_OPENAI_DEPLOYMENT` | Honored in Rust (`settings.rs:157`) | `falls back to `AZURE_OPENAI_DEPLOYMENT`` | agent_runtime/memory_distill/distill_settings.py |
| `MEMORY_DISTILL_AZURE_OPENAI_ENDPOINT` | Honored in Rust (`settings.rs:149`) | `falls back to `AZURE_OPENAI_ENDPOINT`` | agent_runtime/memory_distill/distill_settings.py |
| `MEMORY_DISTILL_DEDUPE_SET_KEY` | Honored in Rust (`settings.rs:80`) | `am:distill:dedupe` | env.full.example |
| `MEMORY_DISTILL_DEDUPE_TTL_S` | Honored in Rust (`settings.rs:81`) | `604800` | env.full.example |
| `MEMORY_DISTILL_ENABLED` | Honored in Rust (`settings.rs:74`) | `Python code default `False` (compose default `1`); Rust same` | config/distill_worker.env.example |
| `MEMORY_DISTILL_EVERY_N_ROUNDS` | Honored in Rust (`turn_loop.rs:517`) | `1` | agent_runtime/product/gateway/core_routes.py |
| `MEMORY_DISTILL_JOB_RESULT_PREFIX` | Honored in Rust (`settings.rs:82`) | `am:distill:job:` | env.full.example |
| `MEMORY_DISTILL_JOB_RESULT_TTL_S` | Honored in Rust (`settings.rs:83`) | `604800` | env.full.example |
| `MEMORY_DISTILL_LLM_MAX_ATTEMPTS` | Honored in Rust (`settings.rs:90`) | `8` | docker-compose.prod.yml |
| `MEMORY_DISTILL_MAX_ATTEMPTS` | Honored in Rust (`settings.rs:84`) | `5` | env.full.example |
| `MEMORY_DISTILL_MAX_OUTPUT_TOKENS` | Honored in Rust (`settings.rs:118`) | `800` | config/distill_worker.env.example |
| `MEMORY_DISTILL_MODEL` | Honored in Rust (`settings.rs:103`) | `gpt-4o-mini` | config/distill_worker.env.example |
| `MEMORY_DISTILL_OPENAI_API_KEY` | Honored in Rust (`settings.rs:119`) | `falls back to `OPENAI_API_KEY`` | agent_runtime/memory_distill/distill_settings.py |
| `MEMORY_DISTILL_OPENAI_API_STYLE` | Honored in Rust (`settings.rs:136`) | `falls back to `OPENAI_API_STYLE`/`auto`` | docker-compose.yml |
| `MEMORY_DISTILL_OPENAI_BASE_URL` | Honored in Rust (`settings.rs:127`) | `falls back to `OPENAI_BASE_URL`` | agent_runtime/memory_distill/distill_settings.py |
| `MEMORY_DISTILL_PREFERENCE_MIN_CONFIDENCE` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `MEMORY_DISTILL_PREFERENCE_REQUIRE_CONFIRMATION` | Honored in Rust (`writer.rs:269`) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `MEMORY_DISTILL_PROVIDER` | Honored in Rust (`settings.rs:99`) | `falls back to `LLM_PROVIDER` / `openai-like`` | config/distill_worker.env.example |
| `MEMORY_DISTILL_QUEUE_KEY` | Honored in Rust (`settings.rs:79`) | `am:distill:queue` | env.full.example |
| `MEMORY_DISTILL_RETRY_BASE_SLEEP_S` | Honored in Rust (`settings.rs:95`) | `0.8` | docker-compose.prod.yml |
| `MEMORY_DISTILL_STM_CHECKPOINT_ROUNDS` | Not read by Rust | `see Python source (agent_runtime/product/gateway/core_routes.py)` | agent_runtime/product/gateway/core_routes.py |
| `MEMORY_DISTILL_STORE_PREFERENCES` | Honored in Rust (`writer.rs:268`) | `1` | docker-compose.prod.yml |
| `MEMORY_DISTILL_TEMPERATURE` | Honored in Rust (`settings.rs:117`) | `0.2` | config/distill_worker.env.example |
| `MEMORY_DISTILL_TIMEOUT_S` | Honored in Rust (`settings.rs:98`) | `45` | docker-compose.prod.yml |
| `MEMORY_DISTILL_WORKER_ID` | Honored in Rust (`worker.rs:35`) | `auto-generated per process` | scripts/memory_distill_worker.py |
| `MEMORY_DISTILL_WORKER_LEASE_TTL_S` | Honored in Rust (`settings.rs:86`) | `900 (min 30)` | env.full.example |
| `MEMORY_SAFETY_TYPESAFE_ENABLED` | Not read by Rust | `see Python source (agent_memory_framework/memory_runtime/memory_safety_typesafe.py)` | agent_memory_framework/memory_runtime/memory_safety_typesafe.py |
| `MEMORY_SERVICE_API_KEY` | Honored in Rust (`byrag.rs:39`) | `None / alias `AGENT_MEMORY_SERVICE_API_KEY`` | agent_memory_lib/client.py **Required in prod.** |
| `MEMORY_SERVICE_HOST` | Honored in Rust (`main.rs` bind host fallback) | ``0.0.0.0` (after `--host` and `AMF_HOST`)` | env.full.example |
| `MEMORY_SERVICE_PORT` | Honored in Rust (`main.rs` bind port fallback) | ``8001` (after `--port` and `AMF_PORT`)` | env.full.example |
| `MEMORY_SERVICE_TIMEOUT` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `MEMORY_SERVICE_URL` | Honored in Rust (`lib.rs:105`) | `http://127.0.0.1:8001 (see proxy-loop caveat in RUST_DEPLOYMENT.md)` | agent_memory_framework/factory.py |
| `MODEL_PATH` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `NEO4J_AUTH` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `NEO4J_DATABASE` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `NEO4J_PASSWORD` | Honored in Rust (`dependencies.rs:240`) | ``password` in Python `AgentConfig`; required in compose` | .env.template |
| `NEO4J_URI` | Honored in Rust (`dependencies.rs:236`) | `unset (`bolt://neo4j:7687` in compose)` | .env.template |
| `NEO4J_USER` | Honored in Rust (`dependencies.rs:239`) | `neo4j` | .env.template |
| `NEON_API_KEY` | Not read by Rust | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `NEXT_PUBLIC_API_BASE` | Portal UI / Next.js (`ChatWindow.tsx`) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `NEXT_PUBLIC_PORTAL_PORT` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `NEXT_PUBLIC_SHOW_TOOL_TRACE` | Portal UI / Next.js (`ChatWindow.tsx`) | `see Python source (.env.template)` | .env.template |
| `OPENAI_API_KEY` | Honored in Rust (`settings.rs:123`) | `None (required for chat/distill calls)` | .env.template |
| `OPENAI_API_STYLE` | Honored in Rust (`settings.rs:137`) | `auto` | agent_memory_framework/memory_runtime/context_planner_settings.py |
| `OPENAI_API_VERSION` | Honored in Rust (`llm.rs:54`) | `2024-02-15-preview` | agent_memory_framework/llm_clients.py |
| `OPENAI_BASE_URL` | Honored in Rust (`settings.rs:131`) | `None` | agent_memory_framework/llm_clients.py |
| `OPENAI_MODEL` | Honored in Rust (`settings.rs:107`) | `gpt-4o-mini` | agent_memory_framework/llm_clients.py |
| `PLATFORM_ADMIN_TENANTS` | Honored in Rust (`routes.rs:315`) | `admin` | agent_runtime/product/gateway/portal_helpers.py |
| `PORT` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `PORTAL_API_PROXY_TARGET` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `PORTAL_AUTH_DB` | Honored in Rust (`runtime_init.rs:47`) | `<repo>/.runtime/portal_auth.db (Python); `<AMF_RUNTIME_DIR>/portal_auth.db` (Rust)` | scripts/create_portal_user.py |
| `PORTAL_PLATFORM_ADMIN_TENANTS` | Honored in Rust (`routes.rs:318`) | `alias of `PLATFORM_ADMIN_TENANTS` (both merged with `admin` in Rust)` | agent_runtime/product/gateway/portal_helpers.py |
| `PORTAL_SECRETS_KEY` | Honored in Rust (`crypto.rs:40`) | `required non-dev in prod; must differ from `AUTH_JWT_SECRET`` | agent_runtime/product/gateway/portal_helpers.py **Required in prod.** |
| `PORTAL_SIGNUP_ENABLED` | Honored in Rust (`handlers.rs:274`) | `Python code default off unless `"1"`; compose/dev sets `1`` | agent_runtime/product/gateway/portal_routes.py |
| `PORTAL_TOOLS_DISCOVERY_CACHE_TTL_S` | Not read by Rust | `see Python source (agent_runtime/product/gateway/portal_routes.py)` | agent_runtime/product/gateway/portal_routes.py |
| `PORTAL_WORKSPACE_RBAC_STRICT` | Honored in Rust (`lib.rs:130`) | ``0`` | agent_runtime/product/gateway/portal_helpers.py |
| `POSTGRES_DB` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `POSTGRES_PASSWORD` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `POSTGRES_USER` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (docker-compose.prod.yml)` | docker-compose.prod.yml |
| `PREFERENCE_REQUIRE_CONFIRMATION` | Compose wiring only (`docker-compose.rust.yml` passes env; Python/Neo4j container consumes it) | `see Python source (.env.template)` | .env.template |
| `REDIS_DB` | Honored in Rust (`conv.rs:99`) | `0` | config/agent_config.py |
| `REDIS_HOST` | Honored in Rust (`conv.rs:97`) | `localhost` | .env.template |
| `REDIS_MAX_CONNECTIONS` | Honored in Rust (`settings.rs:78`) | `20 (Python distill) / 10 (env doc); Rust parses it in distill settings` | env.full.example |
| `REDIS_PASSWORD` | Honored in Rust (`dependencies.rs:111`) | `see Python source (env.full.example)` | env.full.example |
| `REDIS_PORT` | Honored in Rust (`conv.rs:98`) | `6379` | .env.template |
| `REQUEST_ID` | Not read by Rust | `see Python source (env.full.example)` | env.full.example |
| `SUPABASE_ACCESS_TOKEN` | Not read by Rust | `see Python source (docker-compose.yml)` | docker-compose.yml |
| `TRACE_ID` | Not read by Rust | `see Python source (agent_memory_framework/factory.py)` | agent_memory_framework/factory.py |
| `TRUSTED_PROXIES` | Honored in Rust (`rate_limit.rs:143`) | `fallback alias for `LOGIN_RATE_LIMIT_TRUSTED_PROXIES`` | agent_runtime/product/gateway/rate_limit.py |
| `TYPESAFE_API_KEY` | Not read by Rust | `see Python source (agent_memory_lib/typesafe_client.py)` | agent_memory_lib/typesafe_client.py |
| `TYPESAFE_BASE_URL` | Not read by Rust | `see Python source (agent_memory_lib/typesafe_client.py)` | agent_memory_lib/typesafe_client.py |
| `TYPESAFE_MODEL` | Not read by Rust | `see Python source (agent_memory_lib/typesafe_client.py)` | agent_memory_lib/typesafe_client.py |
| `TYPESAFE_TIMEOUT` | Not read by Rust | `see Python source (agent_memory_lib/typesafe_client.py)` | agent_memory_lib/typesafe_client.py |
| `USER_ID` | Not read by Rust | `see Python source (agent_memory_framework/factory.py)` | agent_memory_framework/factory.py |

---

## 8. Build, Verification, and Known Remaining Gaps

### 8.1 Verification commands run (Worker D worktree)

```bash
cargo test --locked -p amf-ops -p amf-fullchain          # all pass (crate unit + integration tests)
cargo clippy --locked -p amf-ops -p amf-fullchain --all-targets -- -D warnings
cargo fmt -p amf-ops -p amf-fullchain -- --check
cargo build --locked --bin amf
cargo build --release --locked -p amf-server --bin amf -p amf-distill-worker --bin amf-distill-worker
docker compose -f docker-compose.rust.yml config -q      # pass (also with .env.rust.example)
docker compose -f docker-compose.rust.prod.yml config -q # pass with required env set
# Caddyfile validated inside real caddy:2 image: `caddy validate` -> "Valid configuration".
```

Black-box `parity-tests` (from coordinator commit `610872e`, copied for local run only, never git-added):
- `test_security_headers_cors_compose.py` (all 9 tests) + `test_full_chain_safe_contract_and_rbac`
  + `test_full_chain_logs_and_stream_with_temp_log_files` (11 total): **11/11 PASS**.
- Full `pytest parity-tests -m "not live"` on `610872e`: **73 passed, 4 failed, 1 deselected (live A102)**.
  All 4 failures are **outside Worker D's write scope** (in `amf-portal` or `amf-chat-http`/`amf-api`):
  1. `test_list_agents_endpoint` — `GET /v1/agents` in `amf-chat-http` requires JWT even when `AGENT_GATEWAY_API_KEY` is unset (Python returns 200 via `_require_api_key`). Owner: B2 / `amf-chat-http`.
  2. `test_health_healthz_readyz_and_fake_jobs_absent` — `/readyz` in `amf-api` sits behind service-key `auth_middleware` (401 unauthenticated instead of public 200/503). Owner: coordinator (already scheduled to move `/readyz` public in `amf-api`).
  3. `test_admin_users_crud_and_guards` — `POST /portal/v1/admin/users` returns `400` instead of Pydantic `422` for `password` < 8 chars. Owner: B1 (`crates/amf-portal`).
  4. `test_workspace_config_and_secrets` — `POST /portal/v1/workspace/apply` is a stub (`handlers.rs:1160` returns `namespaces: []` without MCP SSRF/private-host check). Owner: B1 (`crates/amf-portal`).
- End-to-end manual full-chain lifecycle test against a live `target/debug/amf` server also verified:
  `start` -> real child processes listening on `memory_port` and `gateway_port` -> `status` shows PIDs & log paths ->
  `restart` -> **new PIDs** listening cleanly -> failure readiness URL -> **503 with full rollback and zero leftover processes**
  -> `stop` -> empty status and zero surviving child PIDs.

### 8.2 Known remaining gaps / notes for integration coordinator

1. **`MEMORY_SERVICE_URL` vs `AMF_GATEWAY_UPSTREAM` in `crates/amf-server/src/main.rs`** (resolved):
   `--upstream-url` binds `AMF_GATEWAY_UPSTREAM` (never `MEMORY_SERVICE_URL`), empty strings are filtered out, and a
   post-bind self-proxy guard disables `GatewayUpstream::Http` when it points back to this process's bound address.
   `MEMORY_SERVICE_URL` is only used as the portal local proxy URL fallback / client target and never creates an HTTP
   memory upstream proxy. `--role memory` runs a pure memory role without `/portal/v1/*` or `/v1/agents`.
2. **`/readyz` and `/health` public auth and payload shape** (`crates/amf-api`, coordinator/B1):
   `/readyz` currently requires auth (401 unauthenticated); Python gateway `/readyz` is public and returns
   `{"ok": bool, "dependencies": {"redis","neo4j","embedding","memory"}}` (200 or 503 with `detail={"ok":false,"dependencies":...}`).
   Gateway `/health` is public `{"ok":true}` in Python while Rust `/health` is authenticated memory health detail.
3. **`/v1/agents` auth when `AGENT_GATEWAY_API_KEY` is unset** (`crates/amf-chat-http`, B2): should use `_require_api_key`
   (401 only when `AGENT_GATEWAY_API_KEY` configured and `x-api-key` missing/wrong), not require JWT.
4. **`amf-portal` workspace apply SSRF guard & admin user 422** (B1): implement real `apply_workspace_config` MCP discovery
   + `AGENT_WORKSPACE_MCP_*` private-host/stdio guards, and enforce `password` min_length=8 with 422 (Pydantic).
5. **`FullChainState.obs` injection in `crates/amf-api/src/runtime_init.rs`**: scaffold sets `auth` on `full_chain_inner`
   but does not set `obs` (field didn't exist on scaffold `FullChainState`). Add `full_chain_inner.obs = Some(obs_store.clone())`
   during integration to enable `full_chain.*` audit rows from `/v1/full-chain/*`.
6. **`known_services` list**: Python `FullChainManager._known_services` is exactly `["memory_service", "gateway", "distill_worker"]`
   (3 items — `embedding_service` is not a `FullChainManager` service in Python source; task prose mentioned 4). Kept exact Python 3.
7. **`full-chain` RBAC env names**: exact Python names are `FULL_CHAIN_CONTROL_ALLOWED_TENANTS`,
   `FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES`, `FULL_CHAIN_CONTROL_ALLOWED_ACTIONS` (in `portal_helpers.py:489-508`),
   not `FULL_CHAIN_ALLOWED_*` shorthand in task text. Rust uses the exact Python names.
8. **pgvector / Neo4j graph backends in Rust `simple` memory**: Rust file-first index uses SQLite FTS (and optional Jina vector
   client), not pgvector/Neo4j sessions; containers and env mappings are wired in compose, and dependency probes probe them.
9. **`portal-ui`**: inspected read-only (`portal-ui/src/lib/api.ts`, `ChatWindow.tsx`, `next.config.js`, `Dockerfile`).
   All Portal UI calls go to `/portal/v1/*` and `/v1/chat/stream`, `/v1/memory/*`, `/v1/runs*` which match Rust routes
   and Next.js rewrites (`PORTAL_API_PROXY_TARGET=http://gateway:8080`). No changes to `portal-ui` were required
   (only pre-existing unused `getMemory`/`storeMemory` helpers reference `/v1/memory/retrieve` (which Rust has) and
   `/v1/memory/store` (unused by pages)). Zero dependencies reinstalled.
10. **`Cargo.toml` and `Cargo.lock` left untouched**: Worker D added no new external crate dependencies so root
    `Cargo.lock` and root `Cargo.toml` remain byte-identical to `9753110` (after cherry-picking coordinator scaffold commits).

## Standalone CLI Entrypoints (`sdk-compat/*` — parity with `9496a68` `scripts/`)

Two original Python `scripts/` entrypoints are implemented as standalone Rust Cargo projects under `sdk-compat/`.
Each has its own `[workspace]` table and its own `Cargo.lock`, so the repository root `Cargo.toml` and `Cargo.lock`
are completely untouched. Build artifacts (`target/`) are ignored by the existing `sdk-compat/.gitignore`.

### `sdk-compat/amf-task-graph` (binary `amf-task-graph`)

Parity with `git show 9496a68:scripts/run_task_graph.py` and `agent_memory_framework/orchestrator.py` +
`multi_agent.py` + `task_graph.py`:

- **CLI flags**:
  - `--message` (**required**)
  - `--memory-url` (default `http://127.0.0.1:8001`)
  - `--tenant-id` (default `t_default`)
  - `--workspace-id` (default `ws_default`)
  - `--isolation` (choices `shared` or `per_role`, default `shared`)
  - `--no-artifacts` (boolean flag, default off)
  - `--planner-md` (default `workflows/AUTO_TASK_GRAPH.md`)
- **Team agents**: `build_team_agents` constructs the exact 7 role-agent instances from Python
  `agent_factories` (`planner`, `researcher_1`, `researcher_2`, `implementer`, `reviewer`, `tester`, `synthesizer`),
  each using Python `CodeAssistantAgent`'s exact system prompt (`"You are a helpful code assistant. Be concise,
  propose safe changes, and ask clarifying questions when needed."`), per-agent conversation history, and temperature `0.2`.
- **LLM provider resolution**: uses `amf_agent::OpenAICompatLlmClient` (reused via path dependency on `amf-agent`).
  Honors Python `resolve_llm_provider` precedence (`LLM_PROVIDER` explicit selection, otherwise `AZURE_OPENAI_*`
  when both endpoint and key are set, otherwise OpenAI-like `OPENAI_API_KEY`), supports `OPENAI_BASE_URL` /
  `OPENAI_API_KEY` / `OPENAI_MODEL` plus `LLM_BASE_URL` / `LLM_API_KEY` / `LLM_MODEL` / `LLM_API_STYLE` aliases,
  and `OPENAI_API_STYLE` (`auto` / `responses` / `chat`). LLM HTTP or provider errors fail fast (no replan on LLM
  transport errors, matching Python `LLMClientError` not being caught by `TaskGraphOrchestrator.run`).
- **Planner and replan semantics**: `LLMTaskGraphPlanner` sends `[system: <planner-md text>, user: <message>]`
  and extracts JSON with Python's exact `_extract_json_object` rules (bare `{...}`, fenced ```` ```json {...} ``` ````,
  or first `{` to last `}`). Non-object JSON (e.g. `[1,2,3]`) or parse failures raise `TaskGraphPlanError` and do
  **not** replan. Validation errors (via `amf_agent::task_graph::validate_task_graph` with Python's allowed roles
  and max_tasks=12 / max_parallel=6) and execution errors (`unknown agent_id`, `deadlock`, etc.) trigger at most
  `max_replans = 1` replan with Python's exact replan prompt (`Planner error:\n{error}\n\nReturn a corrected TaskGraph JSON only.`).
  Reuses `amf_agent::task_graph::TaskGraphOrchestrator` for DAG execution (deterministic batching by
  `(parallel_group, id)`, parallel subagent execution, upstream artifact inlining via `inputs.artifacts_from`,
  `final` fallback to `synthesize` role then last task id).
- **Artifact persistence & memory HTTP writes**:
  - `HttpMemoryBackend` posts directly to `<memory-url>/v1/memory/write` with
    `x-agent-memory-service-key` (from `MEMORY_SERVICE_API_KEY` or `AGENT_MEMORY_SERVICE_API_KEY`),
    optional `AGENT_MEMORY_GATEWAY_ACCESS_TOKEN` bearer header, `x-workspace-id`, and `status == "success"` check,
    so it works with both Python and Rust memory services and gateways.
  - `isolation=per_role` writes task artifacts to `<base_ws>__role__<agent_id>` (stripping any pre-existing
    `__role__...` suffix from base workspace id first) while snapshots stay in the base workspace.
  - Artifact metadata matches Python (`kind: "task_artifact"`, `run_id`, `task_id`, `role`, `agent_id`,
    `depends_on`, `artifact_name`, plus `user_id` in metadata), and snapshot metadata uses `kind: "task_run_snapshot"`.
  - **Intentional parity adjustments for functional reliability (3-tier refactor)**:
    1. Per owner/task requirement, `--no-artifacts` suppresses **all** artifact/snapshot persistence (in upstream
       Python `--no-artifacts` left `tracking_enabled=True`, which still wrote snapshots).
    2. Task artifacts and Task Run snapshots are **task state, not memory**. There is no `wm` memory tier and no
       `graph` memory tier anymore: the Rust `TaskGraphOrchestrator` (`crates/amf-agent/src/task_graph.rs`)
       persists artifacts/snapshots to **local task-run JSON files** under `AMF_TASK_ARTIFACT_DIR` (fallback
       `<temp_dir>/amf-task-artifacts`):
       `<root>/<safe_run_id>/artifacts/<safe_task_id>__<safe_name>.json` and
       `<root>/<safe_run_id>/snapshots/snapshot_<seq:04>.json`. Artifact `path` is the absolute file path;
       `entry_id`/`line_start`/`citation` are `null`. Zero `/v1/memory/write` calls are issued for task state, so
       orchestration never pollutes `semantic` recall. `TaskArtifactSpec.tier` is kept for JSON compatibility
       (default `"task_state"`) and ignored for routing (the old `wm`/`graph` target mapping and
       `subject`/`relation`/`obj` derivation were deleted).
- **`--planner-md` behavior**: reads and uses the file contents verbatim when present. When the default
  `workflows/AUTO_TASK_GRAPH.md` is absent (for example when running an installed binary outside a repo checkout),
  it falls back to embedded default coordinator instructions (exact contents of `workflows/AUTO_TASK_GRAPH.md`
  at `9496a68`). A non-default explicitly supplied missing `--planner-md` path fails non-zero with a clear error
  (matching Python's `FileNotFoundError` exit).
- **Stdout JSON**: pretty-printed JSON (2-space indent, non-ASCII unescaped) matching Python's `result.as_dict()`
  keys: `run_id`, `goal`, `final`, `artifacts` (sorted by `task_id`, each with `task_id`, `name`, `role`,
  `agent_id`, `entry_id`, `path`, `line_start`, `citation`, `content`), `steps` (execution order with `task_id`,
  `role`, `agent_id`, `depends_on`, `parallel_group`, `duration_s`, `artifact`), and `orchestration_trace`
  (`trace_id`, `isolation_mode`, `artifacts_enabled`, `tracking_enabled`, `task_list_snapshots`, `tasks`, `duration_s`).
  Exit code `0` on success, non-zero on failure.

### `sdk-compat/amf-portal-user` (binary `amf-portal-user`)

Parity with `git show 9496a68:scripts/create_portal_user.py` and `agent_runtime/product/auth_store.py`:

- **CLI flags**:
  - `--username` (**required**)
  - `--tenant-id` (default `admin`)
  - `--role` (choices `admin` or `user`, default `admin`)
  - `--db-path` (default: `$PORTAL_AUTH_DB` if set, else `<repo_root>/.runtime/portal_auth.db`, matching Python's
    `REPO_ROOT / ".runtime" / "portal_auth.db"`)
  - `--password-stdin` (reads one password line from stdin and strips trailing `\n`)
  - `--replace-password` (with visible alias `--update`)
  - Additional non-interactive convenience flags: `--password`, and `--url` mode flags (`--url`, `--token`
    [or `PORTAL_ACCESS_TOKEN`], `--admin-username` [or `PORTAL_ADMIN_USERNAME`], `--admin-password` [or `PORTAL_ADMIN_PASSWORD`]).
- **Password handling**: interactive mode prompts `Password: ` and `Confirm password: ` with terminal echo disabled
  on Unix TTYs (and stdin fallback for piped input, matching Python `getpass`); mismatched confirmation fails with
  `passwords do not match`. Minimum password length is **8 characters** (Python character count), enforced in both
  stdin, flag, and interactive modes.
- **Validation & normalization**: strips `username`, `tenant_id`, and lowercases/strips `role` for storage and
  validation (so whitespace-only username/tenant or invalid roles error with exact Python messages). Argparse-like
  `--role` still restricts CLI flag values to `admin` or `user` (exit code `2` on invalid CLI argument, matching Python).
- **Direct SQLite compatibility**: writes to table `portal_users(username, password_hash, tenant_id, role, created_at)`
  and creates/migrates `portal_users` (including legacy missing `role` column + admin tenant backfill),
  `portal_refresh_tokens` (including legacy missing `expires_at` column migration), and
  `portal_refresh_families`, with `PRAGMA journal_mode=WAL` and `PRAGMA synchronous=NORMAL` — byte-compatible with
  Python `SQLiteAuthStore` and Rust `amf_store::SqliteAuthStore`.
  Passwords are hashed via `amf_store::hash_password`: `pbkdf2_sha256$150000$<b64url_no_pad(salt16)>$<b64url_no_pad(dk32)>`,
  which Python `verify_password` and Rust `amf_store::verify_password` both accept and verify immediately.
- **Duplicate & update behavior**:
  - New user -> inserts with `created_at = int(time.time())` and normalized role (`normalize_user_role`), returns `created`.
  - Existing user without `--replace-password` -> exits `1` with stderr
    `create_portal_user failed: user '<username>' already exists; pass --replace-password to update it`.
  - Existing user with `--replace-password` -> updates `tenant_id` and normalized `role` then `password_hash`,
    preserving `created_at`, returns `updated`.
- **Stdout, stderr, and exit codes**:
  - Success (exit `0`): `Portal user '<raw_username>' <created|updated> (tenant_id='<raw_tenant_id>', role='<raw_role>', db=<path>)`
    where `<raw_username>`/`tenant_id`/`role` use Python `repr` formatting of the original un-stripped CLI arguments
    (matching the original script) and `<path>` uses Python `str(Path(...))` normalization.
  - Failure (exit `1`): `create_portal_user failed: <message>` on stderr, empty stdout.
  - Argument parsing errors (missing `--username`, invalid `--role`, conflicting `--password` and `--password-stdin`): exit `2`.
- **`--url` mode**: when `--url <base_url>` is supplied, provisions through the Portal admin REST endpoints
  (`POST /portal/v1/login` if token not supplied, `POST /portal/v1/admin/users`,
  `PATCH /portal/v1/admin/users/{username}` + `POST /portal/v1/admin/users/{username}/password` when replacing).

### Verification Commands

```bash
cargo test --manifest-path sdk-compat/amf-task-graph/Cargo.toml
cargo clippy --manifest-path sdk-compat/amf-task-graph/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path sdk-compat/amf-portal-user/Cargo.toml
cargo clippy --manifest-path sdk-compat/amf-portal-user/Cargo.toml --all-targets -- -D warnings
```

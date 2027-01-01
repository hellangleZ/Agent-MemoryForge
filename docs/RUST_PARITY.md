# AMF Python -> Rust Full Parity Scaffold

Branch: `hellangleZ/original-amf-parity-base`
Base: `origin/main` (`1075bf5`, includes merged PR #1 and PR #2 Rust implementation).

Rules:
- **Do NOT modify BY_RAG_V2** and **do NOT modify original Python product sources or `portal-ui/`** (except additive parity doc/config at the root).
- Keep original Python files unchanged so parity tests and workers can read them as reference.
- Do not push the scaffold branch without coordinator authorization.

## 1. Crate and ownership map (5 parallel workers, disjoint write sets)

| Worker | Owned paths (write ONLY here) | Owned HTTP routes | Reference Python source |
|---|---|---|---|
| **B1** | `crates/amf-store/**`, `crates/amf-portal/**` | All **39** `/portal/v1/*` method+path endpoints (30 distinct paths) | `agent_runtime/product/auth_store.py`, `usage_store.py`, `observability.py`, `conversation_store.py`, `gateway/portal_routes.py`, `gateway/portal_helpers.py`, `gateway/portal_shell.py` |
| **B2** | `crates/amf-agent/**`, `crates/amf-chat-http/**` | `POST /v1/chat`, `POST /v1/chat/stream` (SSE), `GET /v1/runs`, `GET /v1/runs/{trace_id}`, `GET /v1/agents` (5 routes) | `agent_runtime/product/chat_models.py`, `gateway/core_routes.py` (chat/runs/agents), `preference_extractor.py`, `step_mode.py`, `templates/{minimal_demo,code_assistant,code_team}.py`, `agent_memory_framework/{tools,mcp*,context,plugins}.py` |
| **C** | `crates/amf-distill/**`, `bins/amf-distill-worker/**` | Standalone binary `amf-distill-worker` (plus `enqueue_distill_job` library API used by B2/B1) | `agent_runtime/memory_distill/{queue,job_schema,distill_settings}.py`, `agent_memory_framework/memory_distill/{distiller,llm_provider}.py`, `agent_memory_framework/memory_runtime/memory_safety.py`, `scripts/memory_distill_worker.py` |
| **D** | `crates/amf-ops/**`, `crates/amf-fullchain/**`, `Dockerfile.rust`, `docker-compose.rust.yml`, `.env.rust.example`, `docs/RUST_PARITY.md` (ops/deployment sections) | `GET /healthz` + 8 `/v1/full-chain/*` routes (`dependencies`, `status`, `services`, `logs`, `logs/stream`, `start`, `stop`, `restart`) + outer middleware (rate limit, CORS, security headers) | `agent_runtime/product/full_chain_manager.py`, `gateway/core_routes.py` (`/v1/full-chain/*`, `/healthz`), `gateway/rate_limit.py`, `gateway/app.py` |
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
- `FullChainState { manager: Arc<FullChainManager> }`.

## 4. Binary and environment contracts (for Worker E and integration)

- Unified server: `target/release/amf serve --host 127.0.0.1 --port <p>` (built by `-p amf-server --bin amf`).
- Toggle route groups with `AMF_ENABLE_PORTAL_ROUTES=0|1`, `AMF_ENABLE_CHAT_ROUTES=0|1`, `AMF_ENABLE_FULL_CHAIN_ROUTES=0|1`, `AMF_ENABLE_PORTAL_SHELL_ROUTE=0|1` (all default `1`).
- Runtime state files:
  - `AMF_RUNTIME_DIR` (default `./.runtime`): directory for SQLite DBs and `portal_config.json`.
  - `PORTAL_AUTH_DB` (alias `PORTAL_AUTH_DB_PATH`): default `<AMF_RUNTIME_DIR>/portal_auth.db` (Python schema: `portal_users`, `portal_refresh_tokens`, `portal_refresh_families`).
  - `USAGE_DB` (alias `PORTAL_USAGE_DB`): default `<AMF_RUNTIME_DIR>/usage.db` (Python schema: `usage_events`, `usage_quotas`).
  - `PORTAL_CONFIG_PATH`: default `ApiConfig::portal_config_path` (`$PORTAL_CONFIG_PATH` or `<cwd>/.runtime/portal_config.json`). For per-test isolation pass `PORTAL_AUTH_DB`, `PORTAL_USAGE_DB`, `PORTAL_CONFIG_PATH`, `AMF_RUNTIME_DIR`, and `AGENT_MEMORY_FILE_ROOT` into a temp dir.
- Admin bootstrap:
  - `AMF_BOOTSTRAP_ADMIN_USERNAME` + `AMF_BOOTSTRAP_ADMIN_PASSWORD` (+ optional `AMF_BOOTSTRAP_ADMIN_TENANT`, default `admin`) creates a user with `role="admin"` (default tenant `admin`, matching Python `PLATFORM_ADMIN_TENANTS` default `{"admin"}`). Runs on `amf serve` startup before serving.
  - `POST /portal/v1/signup` creates tenant `t_<username>` with `role="user"` (gated by `PORTAL_SIGNUP_ENABLED=1`), matching Python `portal_signup` (`_role_for_me` returns `admin` for tenant `admin`, `admin_*`, `admin:*` or user record role `admin`).
- Full-chain authorization (Python parity): `FULL_CHAIN_CONTROL_ENABLED=1` required, `x-workspace-id` header required on all 8 `/v1/full-chain/*` routes, optional `x-api-key` must match `AGENT_GATEWAY_API_KEY` when set, plus `FULL_CHAIN_CONTROL_ALLOWED_TENANTS` / `ALLOWED_WORKSPACES` / `ALLOWED_ACTIONS` and platform admin role. `/healthz` is public `{"ok": true}`.
- CORS: `PORTAL_CORS_ORIGINS` (aliases `CORS_ALLOW_ORIGINS`, `AGENT_GATEWAY_CORS_ORIGINS`), comma-separated origins (default `*` without credentials). `LOGIN_RATE_LIMIT_*` envs control rate limiter.

## 5. Build and verification

```bash
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --release --bin amf --bin amf-distill-worker
pytest -q parity-tests/
docker compose -f docker-compose.rust.yml config
```

Baseline on this scaffold: all 60 pre-existing Rust tests from `1075bf5` pass unchanged (61 total with `scaffold_mounts.rs`).

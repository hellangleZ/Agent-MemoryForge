# Black-Box HTTP Parity Suite (`parity-tests/`)

Python 3 `pytest` + stdlib-only HTTP/process helpers (`http.client`, `urllib`, `socketserver`, `subprocess`, `sqlite3`)
black-box HTTP parity tests translated from the original Python suite at commit
`9496a6886f540cdf664d5613d3d67e9a45519343` (`tests/unit/` and `tests/integration/`).

Except for the dedicated SDK/Python-differential gates (`test_python_sdk_and_parity_gates.py` and
`test_python_original_policy_stm_ttl_alias_and_redis_helper_roundtrip` in `test_workflows_and_policies.py`),
Python application modules are not imported into the pytest process. Every suite launches the compiled Rust
binaries (`target/release/amf` or `target/debug/amf`, and `amf-distill-worker`) on ephemeral
`127.0.0.1` ports, runs them with a **temporary working directory** so `.runtime`
never lands in the repository root, uses a fresh temporary `AGENT_MEMORY_FILE_ROOT`,
and terminates children and removes temp dirs in fixture teardown. The differential gate spawns the
original Python memory service in its own separate `uvicorn` subprocess and compares HTTP/SDK responses
against Rust side by side.

## How to run

Build the Rust binaries first (or let `conftest.py` build `amf` on demand if missing):

```bash
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release --locked -p amf-server
# Optional — enables the standalone worker tests (skipped cleanly if absent):
cargo build --release --locked -p amf-distill-worker
```

Run an individual file independently:

```bash
python3 -m pytest parity-tests/test_portal_auth.py
python3 -m pytest parity-tests/test_portal_admin_members.py
python3 -m pytest parity-tests/test_portal_config_agents_tools.py
python3 -m pytest parity-tests/test_monitoring_usage_quota_audit.py
python3 -m pytest parity-tests/test_gateway_chat_and_runs.py
python3 -m pytest parity-tests/test_async_distill.py
python3 -m pytest parity-tests/test_memory_service_parity.py
python3 -m pytest parity-tests/test_memory_context_and_filters.py
python3 -m pytest parity-tests/test_workflows_and_policies.py
python3 -m pytest parity-tests/test_security_headers_cors_compose.py
```

Or run the entire suite (excluding live A102 calls by default):

```bash
python3 -m pytest parity-tests -m "not live"
```

Note: root `pytest.ini` injects `--cov=. --cov-report=html:htmlcov` and `--strict-markers`.
`parity-tests/conftest.py` unregisters repo coverage reporting and strips inherited `--cov*`
options for this directory, and registers its own markers (`parity`, `hermetic`, `live`,
`security`, `integration`, `unit`, `slow`). If running with `-p no:cov` on a minimal
Python environment that lacks `pytest-cov`, pass `-p no:cov` (no config changes needed).

## Files & source mapping

| File | Original Python sources (at `9496a68`) |
|---|---|
| `_helpers.py` | Stdlib HTTP/cookie/SSE client, `AmfServer` process manager, `MockLLMServer` (OpenAI chat/responses + SSE + tools), `FakeRedisServer` (RESP2 strings/lists/sets/hashes/zsets/TTL/`BRPOPLPUSH`/`EVAL`/`EVALSHA`), JWT HS256 helper |
| `conftest.py` | Shared fixtures (`server_factory`, `server`, `fake_redis`, `mock_llm`, `extra_cleanup`), marker registration, coverage/htmlcov isolation |
| `test_portal_auth.py` | `test_portal_auth.py`, `test_portal_auth_store_sqlite.py`, atomic refresh rotation, legacy `role` column migration |
| `test_portal_admin_members.py` | `test_portal_admin_members.py`, `test_portal_routes_extra.py` (admin user CRUD, workspaces, members, cross-tenant RBAC, self/last-admin protections) |
| `test_portal_config_agents_tools.py` | `test_portal_agents.py`, `test_portal_helpers_extra.py`, `test_portal_routes_extra.py` (workspace config/secrets/apply, agents CRUD, tools/status/policy, MCP SSRF/stdio guards) |
| `test_monitoring_usage_quota_audit.py` | `test_portal_usage_quota.py`, `test_monitoring_endpoints.py`, `test_observability.py` (metrics/audit, CSV exports, redaction, quotas/usage, 429 pre-LLM blocking) |
| `test_gateway_chat_and_runs.py` | `tests/integration/test_gateway_chat_stream_e2e.py`, `tests/integration/test_workflows.py` (chat workflows), `test_full_chain_control_endpoints.py`, `test_gateway_health_and_jobs.py` |
| `test_async_distill.py` | `test_compose_async_distill.py` (async enqueue aspects), `test_gateway_async_distill.py`, `test_memory_distill_queue.py`, `test_memory_distill_job_schema.py`, `test_scripts_memory_distill_worker.py`, `test_distill_parser.py` |
| `test_memory_service_parity.py` | `test_memory_service_app.py`, `test_memory_service_scoping.py`, `test_audit_remediation_regressions.py`, `test_file_first_memory.py`, `test_file_first_regressions.py` |
| `test_memory_context_and_filters.py` | Context assembly, search filters, `entry_id` and path deletion, `/v1/memory/build_context` alias |
| `test_workflows_and_policies.py` | HTTP-translatable contracts from `tests/integration/test_workflows.py` (nested JSON fidelity, memory/context policy overrides, log secret hygiene) |
| `test_security_headers_cors_compose.py` | `test_compose_security.py`, `test_compose_async_distill.py` (compose wiring), `test_gateway_deps_app.py`, `test_gateway_health_and_jobs.py`, login rate limiting (P1-7), HSTS/secure cookies in prod |

## 3-tier canonical JSON contract (`wm`/`graph` tiers removed)

The Rust memory service implements only the three canonical tiers — `preferences`, `semantic`,
and `stm`:
- Requests targeting the removed `wm` or `graph` tiers (`tier`, `target`, or explicit `search`
  `tiers`) are rejected with HTTP 422 (`detail` contains `"Unsupported tier"`). `task_id`,
  `include_wm`, `include_graph`, `graph_top_k` remain accepted on request bodies for source
  compatibility but are ignored / never routed to a `wm`/`graph` lane.
- Search hits carry a canonical `data` object with exact key sets (11 keys for `preferences`,
  15 keys for `semantic` and `stm`); `stats` reports `preferences`, `semantic`, `stm`, `ltm`,
  `entries`, `file_first` and NO `wm`/`knowledge_graph` keys.
- Bitemporal filters `as_of` (record time) and `valid_at` (valid/event time), TTL (`ttl_s` /
  `expires_at`) on all three tiers, `supersedes` / `auto_supersede`, `entity`/`relation` search
  filters, `exclude_recent_turns` for STM, and the context `stable_prefix` + `dynamic_context`
  output split are covered by `test_three_tier_canonical.py`.
- Task-orchestration artifacts/snapshots (`sdk-compat/amf-task-graph`) are local JSON files under
  `AMF_TASK_ARTIFACT_DIR`, never memory writes.

**Intentional divergence from the legacy Python reference**: the untouched Python memory service
(`agent_memory_service/`) still implements the old 5-tier behavior (`wm`, `graph`,
`knowledge_graph`). Therefore the `wm`/`graph`/stats differential cases in
`test_python_sdk_and_parity_gates.py` were converted from Python-vs-Rust differential comparisons
into **Rust-only 3-tier contract assertions** (`_rust_only_three_tier_contract` +
`test_original_memory_client_roundtrip_against_rust`). The differential gate now compares only
shared behavior (preferences/stm/semantic basics, RBAC, bounds, traversal) and asserts Rust-only
422 responses for `wm`/`graph` calls made through the unchanged Python `MemoryClient`.

## Hermetic vs. live mode

- **Hermetic by default**: all tests run without external network access or real API keys.
  - LLM calls go to `MockLLMServer`, a local `http.server.ThreadingHTTPServer` speaking
    `/v1/chat/completions` and `/v1/responses` (JSON and `text/event-stream`, tool calls,
    embeddings, scriptable failures).
  - Redis-dependent flows point `REDIS_HOST`/`REDIS_PORT` at `FakeRedisServer`, a stdlib
    `socketserver` RESP2 implementation supporting strings, hashes, lists (including
    blocking `BRPOPLPUSH`/`BLPOP`), sets, sorted sets, TTLs, `SMEMBERS`, `EVAL`/`EVALSHA`
    (with `SCRIPT LOAD` caching and the exact distill Lua scripts), verified against
    both `redis-py` and `redis-rs`.
  - Portal JWTs use `AUTH_JWT_SECRET` HS256 and `aud="portal"` via stdlib `hmac`/`hashlib`.
  - Admin bootstrap uses `AMF_BOOTSTRAP_ADMIN_USERNAME=admin`,
    `AMF_BOOTSTRAP_ADMIN_PASSWORD=AdminPass123!`, `AMF_BOOTSTRAP_ADMIN_TENANT=admin`
    (falling back to signed JWT where portal routes are not mounted, e.g. memory-only builds).
- **`target/release/amf-distill-worker` skipif**: worker-process tests use
  `pytest.mark.skipif(WORKER_BIN is None, ...)` and automatically activate once
  `target/release/amf-distill-worker` is built. Override binary paths with env
  `AMF_BIN` (for `amf`) and `AMF_DISTILL_WORKER_BIN` (or `AMF_AMF_DISTILL_WORKER_BIN`) for
  `amf-distill-worker`. `ensure_amf_binary()` auto-builds `amf` via `cargo build --release --locked -p amf-server`
  only when no `amf` binary exists and `AMF_PARITY_SKIP_BUILD=1` is not set.

There are **78 tests** across 11 test files (exact counts by file):

| Test file | Tests |
|---|---:|
| `test_portal_auth.py` | 12 |
| `test_portal_admin_members.py` | 2 |
| `test_portal_config_agents_tools.py` | 5 |
| `test_monitoring_usage_quota_audit.py` | 5 |
| `test_gateway_chat_and_runs.py` | 14 (1 live, 13 hermetic) |
| `test_async_distill.py` | 13 (3 chat-enqueue, 1 helper self-test, 9 worker tests) |
| `test_memory_service_parity.py` | 12 |
| `test_three_tier_canonical.py` | 10 |
| `test_memory_context_and_filters.py` | 3 |
| `test_workflows_and_policies.py` | 3 |
| `test_security_headers_cors_compose.py` | 9 (3 compose static checks, 6 HTTP checks) |
- **Optional A102 live mode**: `test_gateway_chat_and_runs.py::test_live_a102_chat_smoke`
  is marked `@pytest.mark.live` and skipped unless `A102_LIVE=1` (or `AMF_LIVE=1`) is set.
  Then provide real `OPENAI_BASE_URL`, `OPENAI_API_KEY`, `OPENAI_MODEL` (and optionally
  `OPENAI_API_STYLE`, `LLM_PROVIDER`):

  ```bash
  A102_LIVE=1 OPENAI_BASE_URL=https://... OPENAI_API_KEY=... OPENAI_MODEL=... \
    python3 -m pytest parity-tests/test_gateway_chat_and_runs.py -m live
  ```

## Explicitly excluded behaviors (per task agreement)

1. TypeSafe external forced calls.
2. Muse calls inside MCP memory tools.
3. Synchronous blocking distill on the chat response path (tests assert **async enqueue**
   into Redis and exercise `amf-distill-worker` directly via `--once` / loop mode).
4. Porter FTS Chinese single-token behavior (semantic/graph searches use ASCII tokens).
5. 50 serial preference GET fan-out.

## Original Python behaviors that are ambiguous or in tension with canonical Rust rules

1. **Actor identity on `/v1/memory/*` (restored to Python `file_first.py` least-privilege rules)**:
   - Python `agent_memory_service/app.py` accepts `actor_user_id`/`actor_role` in service-key
     JSON bodies (`MemoryClient.with_actor`). Omitted `actor_role` fails closed to `"user"`
     (`file_first.py:115-121`, `test_audit_remediation_regressions.py:832-876`):
     bare service key (no `actor_user_id`) gets `403` on private write/owner `read` and `0` private
     search hits; `actor_user_id="u"` (with or without `actor_role="user"`) reads/writes user `u`'s
     private entries; explicit `actor_role="admin"` on the service-key path is privileged.
   - JWT callers cannot spoof `actor_user_id != JWT sub` or privileged `actor_role` (agreed exclusion #5).
   - `AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR` is forbidden in production.
2. **Cross-user same `conversation_id` in chat**:
   - Python `core_routes.py` namespaces the conversation store key as
     `tenant:workspace:user_id:conversation_id` (so Bob gets isolated history), while
     `_load_owned_conversation` raises `403` for foreign-owned store records. Which one fires
     depends on whether keys are user-namespaced or caller-supplied.
   - `test_chat_conversations_isolated_between_users_same_tenant` asserts the **security
     invariant** (Bob must never see Alice's content; 403 or isolated empty context are both
     accepted), and asserts Alice's own history remains intact.
3. **Full-chain error code details** (asserted strictly to original Python):
   - Python `_require_api_key` (`portal_helpers.py:158-163`) returns `401` when
     `AGENT_GATEWAY_API_KEY` is configured and `x-api-key` is missing/wrong; tests assert `401`.
   - Python `_require_full_chain_rbac` (`portal_helpers.py:480-486`) returns `403` for
     non-platform-admin callers and `_require_full_chain_control_enabled`
     (`core_routes.py:442-444`) returns `403` when `FULL_CHAIN_CONTROL_ENABLED != "1"`;
     tests assert exact `403`.
   - `test_full_chain_control_endpoints.py` includes a test with enabled control spawning
     subprocesses; per safe contract we test enabled `status`/`services`/`logs`/`logs/stream`,
     disabled-action `403` on `start`/`restart`, unknown-log `404` (`core_routes.py:616-618`),
     and port validation `400` (`core_routes.py:447-449`) without spawning uncontrolled child servers.
4. **Login rate limiting (`test_p1_7_spoofed_xff_ignored_by_default`)** (restored exact Python count):
   - Python allows 5 requests then returns 429 for 15 when `LOGIN_RATE_LIMIT_MAX=5`
     (`rate_limit.py:128-141`). Our test asserts exact counts `codes.count(429) == 15` and
     zero `200` responses (all 20 login attempts used wrong passwords), with spoofed `X-Forwarded-For`.
5. **Preference `metadata.key` vs `key` and `metadata.value` vs `value` priority**:
   - Python `file_first.py:1238-1264` reads `metadata.get("key") or payload.get("key")` on memory-service
     `write` and `metadata.get("value", payload.get("value", content))` (`payload` top-level fields are not
     forwarded by `FileFirstWriteRequest` on standalone memory service; the gateway's `_write_metadata_for_gateway`
     merges non-None top-level fields into metadata before proxying). Tests pass consistent `key`/`value` in
     `metadata` (and top-level for gateway JWT callers) and verify roundtrip.

# Agent-MemoryForge Rust Deployment Guide

This guide covers running the Rust implementation (`amf` and `amf-distill-worker`) in Docker Compose,
as a local multi-process stack (`FullChainManager` / `/v1/full-chain/*`), or behind Caddy with HTTPS.
The original Python deployment files (`Dockerfile`, `docker-compose.yml`, `docker-compose.prod.yml`,
`deploy/Caddyfile`) are unchanged.

## 1. Artifacts and Binaries

`Dockerfile.rust` is a two-stage build:

1. **Builder (`rust:1-bookworm`)**: runs `cargo build --release --locked -p amf-server --bin amf`
   and `cargo build --release --locked -p amf-distill-worker --bin amf-distill-worker`.
2. **Runtime (`debian:bookworm-slim`)**: installs `ca-certificates`, `curl` (for container healthchecks),
   and `tini` (PID 1 signal forwarding), and copies `/usr/local/bin/amf` and
   `/usr/local/bin/amf-distill-worker` plus `/usr/local/bin/amf-entrypoint`.

### Entrypoint contract

| Command / mode | Effect |
|---|---|
| No args (with `CMD ["serve"]` default) | `exec amf serve` (binds `0.0.0.0:8001` unless `--host/--port`, `AMF_HOST/AMF_PORT`, or `MEMORY_SERVICE_HOST/MEMORY_SERVICE_PORT` override it) |
| `serve --host 0.0.0.0 --port 8080` | `exec amf serve --host 0.0.0.0 --port 8080` |
| `distill_worker` / `worker` / `distill` | `exec amf-distill-worker` (extra args such as `--once` are forwarded) |
| `AMF_CONTAINER_ROLE=distill_worker` with no args | `exec amf-distill-worker` |
| `mcp`, `bench`, `status`, `full-chain-*` | Forwarded to `amf <subcommand>` |
| `amf ...` or `amf-distill-worker ...` | Direct binary invocation |
| Shell/binary path (`/bin/sh`, `./script.sh`, ...) | Executed directly |

Default runtime env in the image: `AMF_HOST=0.0.0.0`, `AMF_PORT=8001`, `AGENT_MEMORY_FILE_ROOT=/data/workspaces`,
`AMF_RUNTIME_DIR=/app/.runtime`, `AGENT_MEMORY_BACKEND=file_first`. Persistent volumes:
`/data` (Markdown + SQLite memory files) and `/app/.runtime` (portal auth DB, usage DB, portal config JSON).

## 2. Compose Topologies

Two Rust compose files are provided; neither modifies Python compose files.

### A. Local development: `docker-compose.rust.yml`

Default topology (starts with no profiles):

| Service | Binary / Image | Host port | Container port | Notes |
|---|---|---|---|---|
| `gateway` | `Dockerfile.rust` (`amf serve`) | `${GATEWAY_PORT:-8080}` | `8080` | Unified Rust server: memory, `/portal/v1/*`, chat/runs/agents, full-chain, `/healthz`, `/metrics` |
| `distill_worker` | `Dockerfile.rust` (`distill_worker` -> `amf-distill-worker`) | none | none | Consumes Redis `am:distill:queue`, writes via `MEMORY_SERVICE_URL` (default `http://gateway:8080`) |
| `redis` | `redis:7-alpine` | none (`expose: 6379`) | `6379` | AOF persistence, distill queue + conversation store |
| `portal` | `./portal-ui/Dockerfile` (Next.js 15) | `${PORTAL_PORT:-3000}` | `3000` | Next.js rewrites proxy `/portal/v1/*`, `/v1/*`, `/api/*` to `PORTAL_API_PROXY_TARGET=http://gateway:8080` |

Optional services and profiles:

- `memory` (`amf serve --role memory` on internal port `8001`, never published on the host, with its own file-first volume):
  `docker compose -f docker-compose.rust.yml up -d memory`. By default the unified `gateway` runs its own local
  memory backend (`gateway_data`); `memory` is a separate node and is not automatically proxied by `gateway` unless
  you explicitly pass `--upstream-url http://memory:8001` (or set `AMF_GATEWAY_UPSTREAM=http://memory:8001` on `gateway`).
- `vector` — local Python ONNX `embedding` container on `${EMBEDDING_PORT:-7999}` (mounts `HOST_MODEL_PATH`, default `./models`).
  Alternatively skip the local model container and set `EMBEDDING_SERVICE_URL` to an external OpenAI-compatible
  endpoint (for example A102 or vLLM).
- `infra` — `postgres` (`pgvector/pgvector:pg16`) and `neo4j:5` on the internal bridge network (not published on host).

Quick start (development):

```bash
cp .env.rust.example .env.rust
# Optional: edit LLM keys (OPENAI_API_KEY / OPENAI_BASE_URL / OPENAI_MODEL) for real chat answers.
docker compose --env-file .env.rust -f docker-compose.rust.yml up -d --build
curl -fsS http://127.0.0.1:8080/healthz
# Portal UI: http://localhost:3000  (default dev admin: admin / AdminPass123!)
```

### B. Production: `docker-compose.rust.prod.yml`

Mirrors the standalone service topology of `docker-compose.prod.yml` using Rust binaries:

```
internet ──> caddy (80/443, TLS termination, Let's Encrypt via CADDY_SITE_ADDRESS)
               ├── /portal/v1/*, /v1/*, /health, /healthz, /readyz, /metrics, /api/* ──> gateway:8080 (Rust amf)
               └── everything else (UI pages, static assets)                       ──> portal:3000 (Next.js)
gateway:8080 ──(AMF_GATEWAY_UPSTREAM=http://memory:8001)──> memory:8001 (Rust amf memory service)
gateway:8080 ──> redis:6379 (conversations, Redis observability)
distill_worker ──> redis:6379 (queue) and memory:8001 (memory writes)
```

Security properties of `docker-compose.rust.prod.yml`:

- **Only Caddy publishes host ports** (`80` and `443`). `memory` (`8001`), `gateway` (`8080`), `portal` (`3000`),
  `redis` (`6379`), `postgres` (`5432`), and `neo4j` (`7687`/`7474`) are only on the internal bridge network.
  `memory` also uses `expose: ["8001"]`, never `ports:`.
- **Required secrets** (`${VAR:?set VAR in .env}` interpolation, checked by Compose before starting):
  `POSTGRES_PASSWORD`, `NEO4J_PASSWORD`, `AGENT_MEMORY_SERVICE_API_KEY`, `AGENT_GATEWAY_API_KEY`,
  `AUTH_JWT_SECRET`, `AUTH_REFRESH_TOKEN_HASH_SECRET`, `PORTAL_SECRETS_KEY`.
- **Startup fail-closed checks** (`ApiConfig::validate`, `secrets_key_from_env`):
  `APP_ENV=production` rejects `AUTH_JWT_SECRET=dev-secret`, missing `MEMORY_SERVICE_API_KEY`,
  `AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR=1`, and `PORTAL_SECRETS_KEY` equal to `dev-secret`
  or equal to `AUTH_JWT_SECRET`.
- **HTTPS cookies**: `AUTH_COOKIE_SECURE=${AUTH_COOKIE_SECURE:-1}` and HSTS header
  `Strict-Transport-Security: max-age=31536000; includeSubDomains` on all responses.
- **Rate limiting**: `LOGIN_RATE_LIMIT_TRUSTED_PROXIES` defaults to private Docker/LAN ranges
  (`172.16.0.0/12,10.0.0.0/8,192.168.0.0/16`) so `X-Forwarded-For` is honored only from Caddy/proxy peers.
- **Control plane**: `FULL_CHAIN_CONTROL_ENABLED=${FULL_CHAIN_CONTROL_ENABLED:-0}` (disabled by default).

Run in production:

```bash
cp .env.rust.example .env.rust
# Set strong random secrets (generate each separately):
#   python3 -c 'import secrets; print(secrets.token_urlsafe(48))'
# Set CADDY_SITE_ADDRESS=memory.example.com and AUTH_COOKIE_SECURE=1 (HTTPS).
# Set PORTAL_SIGNUP_ENABLED=0 unless public signup is desired; create initial users via bootstrap admin.
# Set LLM env (LLM_PROVIDER=openai-like + OPENAI_BASE_URL / OPENAI_API_KEY / OPENAI_MODEL, or Azure OpenAI).
docker compose --env-file .env.rust -f docker-compose.rust.prod.yml up -d --build
docker compose --env-file .env.rust -f docker-compose.rust.prod.yml ps
curl -fsS https://memory.example.com/healthz
```

### Portal UI and backend URL consistency

`portal-ui/src/lib/api.ts` and `portal-ui/src/components/ChatWindow.tsx` use:

- `NEXT_PUBLIC_API_BASE` (default `""`, i.e. same-origin relative requests), calling `/portal/v1/*`
  (`/portal/v1/login`, `/portal/v1/token/refresh`, `/portal/v1/logout`, `/portal/v1/me`, etc.) and `/v1/*`
  (`/v1/chat/stream`, `/v1/memory/search`, `/v1/memory/get`, `/v1/runs`, `/v1/runs/{trace_id}`).
- Auth is cookie-based (`portal_access_token` and `portal_refresh_token`, HttpOnly). `api.ts` sends
  `credentials: 'include'` and automatically retries once through `POST /portal/v1/token/refresh`
  on `401` for non-auth endpoints.
- `portal-ui/next.config.js` rewrites `/portal/v1/:path*` and `/v1/:path*` to `${PORTAL_API_PROXY_TARGET}`.
  Both compose files set `PORTAL_API_PROXY_TARGET=http://gateway:8080` and `NEXT_PUBLIC_API_BASE=""`,
  so browser requests stay same-origin and no CORS preflight is needed for the Portal UI.
- In `docker-compose.rust.prod.yml`, Caddy also routes API prefixes directly to `gateway:8080` and all UI
  routes to `portal:3000`, so both direct-origin and Next-rewrite paths work.

## 3. Server Roles, Memory Upstream, and Process Env (`--role`, `AMF_GATEWAY_UPSTREAM`, `DOTENV_PATH`)

`amf serve` accepts `--role` (or env `AMF_SERVER_ROLE`, values `all` | `gateway` | `memory`):

- `all` (default when omitted): unified server with `/v1/memory/*`, `/portal/v1/*`, `/v1/chat*`, `/v1/agents`,
  and `/v1/full-chain/*` (subject to `AMF_ENABLE_*_ROUTES` toggles).
- `memory`: pure memory data-plane role matching Python `agent_memory_service/app.py` — only `/health`
  and `/v1/memory/*` routes are exposed; `/v1/agents`, `/v1/chat*`, `/portal/v1/*`, and `/healthz` return `404`.
- `gateway`: gateway role with portal/chat/full-chain routers enabled. When proxying memory calls to a separate
  memory service, set `--upstream-url http://memory:8001` (or env `AMF_GATEWAY_UPSTREAM=http://memory:8001`).

**Upstream binding and self-proxy safety** (`crates/amf-server/src/main.rs`):

- `--upstream-url` binds **`AMF_GATEWAY_UPSTREAM` only** (plus explicit `--upstream-url` CLI flag), never `MEMORY_SERVICE_URL`.
  Empty/whitespace values are ignored (`state.upstream = None`). When `state.upstream` is `None`, memory writes,
  reads, searches, stats, and context calls execute against this process's local/in-process backend.
- `MEMORY_SERVICE_URL` is used only as a client/proxy target fallback (portal local proxy URL fallback and the
  `amf status` / `amf mcp` client URL); it never sets `state.upstream` to `GatewayUpstream::Http`.
- When `AMF_GATEWAY_UPSTREAM` is set to this same server's bound address (`127.0.0.1`/`localhost`/`0.0.0.0` and
  matching port), a post-bind self-proxy guard disables `state.upstream` and logs a warning instead of recursing.
- `default_memory_service_url` is synchronized with an explicit `AMF_GATEWAY_UPSTREAM` when set; otherwise in
  non-memory roles it falls back to this server's bound `http://<actual_addr>` for portal local proxy calls only.

**Process environment loading, ports, and logs**:

- **`.env` loading (`DOTENV_PATH`)**: at the very start of `amf` (before clap `env` parsing or any env read),
  `dotenvy` loads `DOTENV_PATH` when set and non-empty, otherwise `.env` from the current working directory.
  Existing process environment variables are **never overridden** by `.env` values.
- **Bind host/port precedence**: `--host`/`--port` CLI flags > `AMF_HOST`/`AMF_PORT` > `MEMORY_SERVICE_HOST`/`MEMORY_SERVICE_PORT`
  > TOML config `host`/`port` (via `--config` / `AMF_CONFIG` or `AMF__HOST`/`AMF__PORT`) > `0.0.0.0` / `8001`.
- **Logging**: `RUST_LOG` controls `EnvFilter` when set and non-empty. Otherwise `LOG_LEVEL` is used
  (`DEBUG` -> `debug`, `INFO` -> `info`, `WARNING`/`WARN` -> `warn`, `ERROR` -> `error`, default `info`), emitted as
  JSON logs on stderr. Default level is `info` so server startup/info events remain visible.
- **Decision-based context planning (`DECISION_API_URL`)**: disabled unless `CONTEXT_PLANNER_ENABLED` is truthy
  AND `DECISION_API_URL` is explicitly set to an operator-controlled endpoint URL (`DECISION_API_KEY` optional).
  Do not set a public or third-party default URL; when `DECISION_API_URL` is unset/empty the context planner
  stays off (`ContextPlanner::enabled() == false`). Non-Jina embedding URLs never receive a Jina `task` field
  (override or force via `JINA_EMBEDDING_TASK` when needed); `EMBEDDING_PROVIDER=azure` posts to
  `<AZURE_EMBEDDING_BASE_URL>/embeddings` with `Authorization: Bearer $AZURE_EMBEDDING_API_KEY` and no `task`.
- **Unauthenticated local dev**: `AGENT_MEMORY_SERVICE_ALLOW_UNAUTHENTICATED_LOCAL_DEV` is honored **only** when
  explicitly truthy (`1`/`true`/`yes`/`on`, case-insensitive) AND not in production (`APP_ENV`/`ENVIRONMENT` not
  `production`/`prod`). It is never auto-enabled by default just because the process runs in development.

### Service-key actor rules (least privilege)

With `x-agent-memory-service-key` matching the configured service key and **no `actor_user_id`/`actor_role`**
supplied, the caller is **not** privileged: omitted `actor_role` fails closed to `"user"` (Python `file_first.py:115-121`,
`test_audit_remediation_regressions.py:832`). Consequences:

- Service key **without** actor identity can read/write the workspace-shared tier (`semantic`) and `stats`, but
  private `preferences`/`stm` reads/writes for a specific owner are denied (`403`) and private search hits are
  filtered out (`0` private hits). The legacy `wm` and `graph` memory tiers were removed: `tier: "wm"`/`"graph"`
  (or `target: "wm"`/`"graph"`, or explicit `/search` `tiers` containing them) returns HTTP **422**
  `"Unsupported tier: ..."` — never a 403/500, and never silent storage into `stm`/`semantic`.
- To act for a specific end user (as Python's distill worker and gateway do): pass
  `actor_user_id="<user>"` together with `actor_role="user"` (or omit `actor_role`, which defaults to `"user"`).
- Trusted internal privileged access (cross-user read/list/search/rebuild): pass `actor_role="admin"` (or `"service"`/`"system"`)
  explicitly in the request body, with `actor_user_id`/`user_id` selecting the owner where required.
- Do not rely on `AGENT_MEMORY_SERVICE_ALLOW_PRIVILEGED_SERVICE_ACTOR=1`: it is rejected at startup in production.

## 4. Optional pgvector, Neo4j, and Embedding Endpoints

- **`simple` profile (default)**: uses file-first Markdown + SQLite FTS indexes under
  `AGENT_MEMORY_FILE_ROOT` (defaults to `/data/workspaces` in containers). Redis is only needed for
  async distill queues, cross-process conversation store, and optional Redis observability. pgvector and
  Neo4j are not required.
- **pgvector**: set `AGENT_MEMORY_VECTOR_ENABLED=1`, `AGENT_MEMORY_VECTOR_BACKEND=pgvector`, and
  `AGENT_MEMORY_PGVECTOR_DSN=postgresql://<user>:<pass>@postgres:5432/<db>`. `postgres` service is
  pre-configured in both Rust compose files (`pgvector/pgvector:pg16`). Start dev compose with
  `docker compose --profile infra -f docker-compose.rust.yml up -d`.
- **Neo4j**: set `NEO4J_URI` (e.g. `bolt://neo4j:7687`), `NEO4J_USER`, `NEO4J_PASSWORD`. Neo4j is **not** an AMF
  memory tier: the `graph` memory tier (`kg_relations`, `AGENT_MEMORY_GRAPH_ENABLED`) was removed. Entity
  relationships live inside `semantic`/`stm` records via the inline `relationship` field
  (`{subject, relation, object}`) and are searched with the `entity` / `relation` filters. `NEO4J_*` remains for
  dependency probes, `amf-clients` HTTP helpers, and BY_RAG's separate document knowledge graph (document QA).
- **Embeddings**:
  - External OpenAI-compatible endpoint (e.g. A102): set `EMBEDDING_PROVIDER=local`,
    `EMBEDDING_SERVICE_URL=http://<host>:<port>/v1/embeddings` (or `https://...`). The local ONNX container
    is only needed if you want to self-host the ONNX model from `MODEL_PATH` (`HOST_MODEL_PATH`).
  - Local ONNX service: enable profile `vector` (`docker compose --profile vector ... up -d`) with
    `HOST_MODEL_PATH` pointing to a folder containing model subdirectories. Exposes `GET /health` and
    `POST /v1/embeddings` on port `7999`. (This optional model-runner container uses the Python `Dockerfile`
    solely for `embedding_service.py`, since Rust does not bundle the ONNX runtime; all AMF services run Rust.)

## 5. Full-Chain Process Management (`/v1/full-chain/*`)

Matches Python `agent_runtime/product/full_chain_manager.py` and `core_routes.py` / `portal_helpers.py`.

### Authorization chain (exact evaluation order)

1. `Depends(_require_api_key)`: if `AGENT_GATEWAY_API_KEY` is non-empty, require header `x-api-key`
   to match exactly, else `401 {"detail":"Unauthorized"}`.
2. `Depends(_bearer_token_from_headers)`: `Authorization: Bearer <jwt>` or `portal_access_token` cookie;
   missing or malformed header returns `401`.
3. `Depends(_require_workspace_id)`: `x-workspace-id` header required; missing/empty returns `400 {"detail":"Missing x-workspace-id"}`.
4. JWT validation (`AUTH_JWT_SECRET`, `AUTH_JWT_ALG`, `AUTH_JWT_AUDIENCE`, default `portal`): invalid/expired or missing
   `sub`/`tenant_id` returns `401 {"detail":"Invalid access token"}`.
5. `_require_full_chain_rbac`: caller must have `role == "admin"` (looked up in `AuthStore` if user exists,
   else derived from tenant `admin` / `admin_*` / `admin:`) AND `tenant_id` in
   `{"admin"} ∪ PLATFORM_ADMIN_TENANTS ∪ PORTAL_PLATFORM_ADMIN_TENANTS`; otherwise `403 {"detail":"platform admin required"}`.
6. Optional allowlists (exact env names from Python `portal_helpers.py` — note `FULL_CHAIN_CONTROL_ALLOWED_*`,
   **not** `FULL_CHAIN_ALLOWED_*`):
   - `FULL_CHAIN_CONTROL_ALLOWED_TENANTS` (comma-separated) -> `403 {"detail":"tenant not allowed"}`.
   - `FULL_CHAIN_CONTROL_ALLOWED_WORKSPACES` -> `403 {"detail":"workspace not allowed"}`.
   - `FULL_CHAIN_CONTROL_ALLOWED_ACTIONS` (`dependencies` uses `services`, plus `status`, `services`,
     `stop`, `logs`, `logs_stream`, `start`, `restart`) -> `403 {"detail":"action not allowed"}`.
7. `_require_full_chain_control_enabled`: `FULL_CHAIN_CONTROL_ENABLED` must be the exact string `"1"`,
   otherwise `403 {"detail":"Full-chain control disabled"}`.
8. Audit events (`action = "full_chain.<action>"`, resource `full_chain` or `full_chain:<service>`) are
   recorded to `state.obs` when an `ObsStore` is attached to `FullChainState` (`FullChainState::from_env`
   leaves `obs` as `None` unless injected by the server; RBAC and route behavior are unaffected).

### Routes and responses

| Method & path | Action | Behavior |
|---|---|---|
| `GET /healthz` | public | `200 {"ok": true}` |
| `GET /v1/full-chain/services` | `services` | `200 {"status":"success","data":{"services":["memory_service","gateway","distill_worker"]}}` (exact 3 Python services in `FullChainManager._known_services`) |
| `GET /v1/full-chain/status` | `status` | `200 {"status":"success","data":{<name>:{"pid":int,"started_at_s":float,"log_path":str|null}}}` for running tracked processes (and live PID-file processes with `started_at_s=0.0`, `log_path` set) |
| `GET /v1/full-chain/dependencies` | `services` | Concurrent bounded probes of `redis` (RESP `PING` with `AUTH`/`SELECT`), `neo4j` (HTTP tx or Bolt handshake), `embedding` (`GET /health` / URL), `memory` (`GET /health` with fallback `/healthz`), and `postgres` (TCP check when configured). Default timeout `800ms` per probe (`FULL_CHAIN_DEP_PROBE_TIMEOUT_MS`, 50..5000 ms). Python parity: returns `503 {"detail":"dependency <first_failed> not ready: <detail>"}` if `redis`/`neo4j`/`embedding`/`memory` (or configured `postgres`) is down; otherwise `200 {"status":"success","data":{...}}`. |
| `POST /v1/full-chain/stop` | `stop` | Stops all running services in the caller's `(tenant_id, workspace_id)` scope; `200 {"status":"success"}` |
| `GET /v1/full-chain/logs?service=<name>&tail=200` | `logs` | `tail` clamped to `[1, 2000]` (Python parity: `tail<1` becomes `1`). Reads `logs/full_chain/t_<tenant>__ws_<ws>/<service>.log` (resolved in Python `_REPO_ROOT`, env `FULL_CHAIN_REPO_ROOT`/`AMF_REPO_ROOT`, then process cwd); `200 {"status":"success","data":{"service":...,"logs":[...]}}` or `404 {"detail":"log not found"}`. Service names are restricted to safe alphanumeric/`._-` segments (no path traversal). |
| `GET /v1/full-chain/logs/stream?service=<name>&tail=200&interval_s=1.0&max_events=200` | `logs_stream` | `text/event-stream`; `tail` clamped to `>=0`, `max_events` to `>=1`. Emits `data: <line>\n\n` and sleeps `interval_s` **between** lines (never after reaching `max_events`, matching Python). `404` if log file missing. |
| `POST /v1/full-chain/start` | `start` | Body `FullChainStartRequest` (`memory_port=8001`, `gateway_port=8080`, `memory_url="http://127.0.0.1:8001"`, `verbose=false`, `start_distill_worker=false`, `restart=false`, `require_dependencies_healthy=true`). Ports outside `1024..=65535` return `400 {"detail":"invalid memory/gateway port"}`. Spawns `memory_service` (`amf serve --port <memory_port>`), `gateway` (`amf serve --port <gateway_port>`), and optionally `distill_worker` (`amf-distill-worker`) in their own process groups. When `require_dependencies_healthy=true`, polls `<memory_url>/health` and `http://127.0.0.1:<gateway_port>/health` and **rolls back** spawned processes on failure (`503`). Returns `{"status":"success","data":{"memory_service":{"pid":...,"log_path":...},"gateway":...}}`. |
| `POST /v1/full-chain/restart` | `restart` | Parses the same `FullChainStartRequest`, forces `restart=true` (stops existing target services first, then starts the group, with the same readiness check and rollback). Returns same shape as `start`. |

### Full-chain management CLI (`amf full-chain-*`)

`amf` provides the Rust equivalent of `agent_runtime/product/cli.py`. Global connection options may be
passed either before or after the subcommand (or via environment):

| Option | Env | Default | Header sent |
|---|---|---|---|
| `--gateway-url <url>` | `AGENT_GATEWAY_URL` | `http://127.0.0.1:8080` | — (base URL) |
| `--api-key <key>` | `AGENT_GATEWAY_API_KEY` | unset | `x-api-key: <key>` |
| `--auth-token <token>` | `AGENT_GATEWAY_AUTH_TOKEN` | unset | `Authorization: Bearer <token>` |
| `--workspace-id <ws>` | `AGENT_GATEWAY_WORKSPACE_ID` | unset | `x-workspace-id: <ws>` |

Subcommands (matching `cli.py` names, flags, and stdout format):

- `full-chain-status [--local]` — remote: `GET /v1/full-chain/status`, prints `<name>\tpid=<pid>\tlog=<log_path or '-'>` or `no running services`.
- `full-chain-stop [--local]` — remote: `POST /v1/full-chain/stop`, prints `stopped`.
- `full-chain-logs <service> [--tail 200] [--local]` — remote: `GET /v1/full-chain/logs?service=...&tail=...`
  (reads `data.lines` or Rust's `data.logs`); local: reads `<repo>/logs/full_chain/<service>.log` tail.
- `full-chain-logs-stream <service> [--tail 50] [--interval-s 0.25] [--max-events 0] [--local]` — remote:
  `GET /v1/full-chain/logs/stream?...`, prints SSE `data:` payloads (and `event: error` lines) and stops after
  `max_events` when `max_events > 0`; local: prints the last `--tail` lines of the log file.
- `full-chain-deps` — `GET /v1/full-chain/dependencies`, prints `<name>\tok=<true|false>[(detail)]`.
- `full-chain-services [--local]` — remote: `GET /v1/full-chain/services`; local prints the three known service names.
- `full-chain-start [--memory-port 8001] [--gateway-port 8080] [--memory-url http://127.0.0.1:8001] [--start-distill-worker] [--verbose] [--restart] [--no-deps]`
  — `POST /v1/full-chain/start` with the exact Python payload (`require_dependencies_healthy = !--no-deps`).

HTTP requests use `reqwest` with redirect policy `none` (5s timeout for JSON, 10s for start, 30s for streams).
Non-2xx responses exit non-zero with a concise stderr message that never prints API keys or tokens.
For `--local`, status/stop read `<cwd>/.runtime/full_chain/<service>.pid` and `logs/full_chain/` directly
(or `FULL_CHAIN_REPO_ROOT`/`AMF_REPO_ROOT` when set); `--local stop` only sends `SIGTERM` to validated positive
PIDs greater than 1.

### Process lifecycle and leak prevention (`FullChainManager`)

- **Known services**: `known_services()` returns `["memory_service", "gateway", "distill_worker"]`,
  matching Python `full_chain_manager.py` (`_known_services` is a 3-item list; `embedding_service` is a
  separate compose service, not a `FullChainManager` known service).
- **Idempotent `start`**: an already-running tracked child (or a live PID recorded in `<service>.pid`) is returned
  as-is without spawning a duplicate.
- **Process groups**: on Unix each child is spawned in a new process group (`process_group(0)`).
  `stop` sends `SIGTERM` to the process group (and PID), waits up to `timeout_s` (default `2.0s`), then sends
  `SIGKILL` to the group and reaps the child. Grandchildren are killed with the parent, so test runs never leak
  processes.
- **Pid files and scoping**: pid files live under `<cwd>/.runtime/full_chain/t_<tenant>__ws_<ws>/<service>.pid`
  (or `<cwd>/.runtime/full_chain/` for an unscoped manager). Directories are created lazily on write, never on
  read-only status/log requests, so `.runtime` is never created in the repo checkout root by temp-cwd servers.
  `status()` unlinks stale pid files for dead PIDs and reports live external PID-file processes with `started_at_s=0.0`.
- **Rollback (`start_group`)**: if a spawn fails or `health_urls` check for a service fails, all services started
  during that `start_group` call (and the failing service) are stopped in reverse order and their pid files removed.

## 6. Security Middleware, CORS, and Login Rate Limiting

`amf-ops` applies three outer layers in `apply_middleware` (outermost first: CORS -> security headers -> login rate limit -> routes):

1. **Security headers** (enabled unless `PORTAL_SECURITY_HEADERS_ENABLED` is false, and present on every response
   including `401`/`429`/SSE responses, matching Python `response.headers.setdefault`):
   - `X-Content-Type-Options: nosniff`
   - `X-Frame-Options: DENY`
   - `Referrer-Policy: no-referrer`
   - `Permissions-Policy: camera=(), microphone=(), geolocation=()`
   - `Strict-Transport-Security: max-age=31536000; includeSubDomains` **only** when `APP_ENV` or `ENVIRONMENT` is
     `prod` or `production` (case-insensitive). Handler-provided headers are never overwritten.
2. **CORS**:
   - Python `app.py` at `9496a68` installs **no** `CORSMiddleware` (Portal UI uses same-origin Next.js rewrites).
   - In Rust, `PORTAL_CORS_ORIGINS` (aliases `CORS_ALLOW_ORIGINS`, `AGENT_GATEWAY_CORS_ORIGINS`, `ALLOWED_ORIGINS`)
     configures explicit allowed origins when non-empty; unset/empty origins default to `*`.
   - Credentials: `PORTAL_CORS_ALLOW_CREDENTIALS` defaults to `true` only when origins are explicit (non-`*`);
     wildcard `*` **always** disables `Access-Control-Allow-Credentials` so `*`+credentials can never be emitted.
   - Allowed methods: `GET, POST, PUT, PATCH, DELETE, OPTIONS, HEAD`. Allowed headers include `Authorization`,
     `Content-Type`, `Accept`, `Origin`, `x-workspace-id`, `x-tenant-id`, `x-trace-id`, `x-request-id`, `x-api-key`,
     `x-agent-memory-service-key`. Exposed headers: `Content-Type`, `Content-Disposition`, `Retry-After`.
3. **Login rate limiting** (per-process in-memory sliding window, non-blocking — lock is only held for in-memory
   map updates, never across `await`):
   - Applies **only** to `POST /portal/v1/login`, `POST /portal/v1/signup`, `POST /portal/v1/token/refresh`.
   - Defaults: `LOGIN_RATE_LIMIT_MAX=20`, `LOGIN_RATE_LIMIT_WINDOW_S=60` (both clamped to `>=1`; invalid strings fall back to defaults).
   - Disable via `LOGIN_RATE_LIMIT_DISABLED=1` (also `true`/`yes`/`on`, case-insensitive). Note Python uses
     `LOGIN_RATE_LIMIT_DISABLED`, **not** `DISABLE_RATE_LIMIT` (the latter is ignored, as in Python).
   - Throttled response: `429 {"detail":"Too many attempts; please slow down."}` with `Retry-After: <seconds>`
     (`max(1, int(window - elapsed) + 1)`).
   - **Trusted proxies & X-Forwarded-For**: `LOGIN_RATE_LIMIT_TRUSTED_PROXIES` (or fallback `TRUSTED_PROXIES`)
     accepts comma-separated IPs, CIDRs (`strict=False`), or `*`. By default no proxies are trusted and
     `X-Forwarded-For` is **ignored** (spoofing cannot bypass limits). When the peer IP is trusted, XFF is
     walked right-to-left skipping trusted hops; the first non-trusted valid IP is used, an invalid non-trusted
     candidate returns the peer IP, and an all-trusted chain returns `chain[0]`.
   - **Bounded memory**: `_MAX_TRACKED_IPS = 10_000`. Expired entries are cleaned every 500 inserts or once per
     window, and overflow evicts the oldest entries by last-seen timestamp; when all 10,000 slots are active
     inside the window, new unknown IPs are throttled with `429` rather than growing the map without bound.

## 7. Healthchecks and Operational Notes

- Original Python `Dockerfile` installs `curl` for container healthchecks and leaves `HEALTHCHECK` definitions to Compose.
- `Dockerfile.rust` built-in `HEALTHCHECK` calls `curl -fsS http://127.0.0.1:${AMF_PORT:-8001}/healthz`
  (`/healthz` returns static `200 {"ok":true}` — it proves the HTTP listener is alive, not dependency readiness).
- `docker-compose.rust.prod.yml` overrides healthchecks per service:
  `memory` calls `GET /v1/memory/status` with header `x-agent-memory-service-key` (authenticated service probe),
  `gateway` calls `GET /healthz` (public, returns `{"ok":true}`), `redis` calls `redis-cli ping`, `postgres` calls
  `pg_isready`, and `portal` uses Node `http.get` on `/`.
- `docker-compose.rust.yml` `memory` healthcheck also calls `/v1/memory/status` with container env
  `x-agent-memory-service-key: $${MEMORY_SERVICE_API_KEY}` (defaults to `dev-local-memory-key` for all services
  when unset, matching `AGENT_MEMORY_SERVICE_API_KEY`). `/v1/memory/status` returning 200 proves service-key auth and
  status serialization work; it does not write memory. For readiness gating that checks external dependencies
  (`redis`, `neo4j`, `embedding`, `memory`), use `/readyz`: `200 {"ok": true, "dependencies": ...}` only when all
  dependencies are `ok`, else `503 {"detail": {"ok": false, "dependencies": ...}}`.
- `/health`, `/healthz`, and `/readyz` are public (`/health` returns the server health document; `/healthz` returns `{"ok":true}`).
- Logs from spawned full-chain children go to `logs/full_chain/t_<tenant>__ws_<ws>/<service>.log` (appended, closed
  in the parent immediately after spawn so fds do not leak). Container stdout/stderr is JSON-formatted via `tracing-subscriber`.

## Standalone CLI Tools: `amf-task-graph` and `amf-portal-user`

Both tools are standalone Cargo workspaces under `sdk-compat/` (no changes to root `Cargo.toml`/`Cargo.lock`).
They are separate binaries from `amf` and can be built once and run from scripts or containers.

### Building

```bash
# Debug build (standalone workspace: binary lands in sdk-compat/amf-task-graph/target/debug/amf-task-graph):
cargo build --manifest-path sdk-compat/amf-task-graph/Cargo.toml
# Or with shared CARGO_TARGET_DIR: `CARGO_TARGET_DIR=target cargo build --manifest-path ...` -> target/debug/amf-task-graph.

# Release builds:
cargo build --release --manifest-path sdk-compat/amf-task-graph/Cargo.toml
cargo build --release --manifest-path sdk-compat/amf-portal-user/Cargo.toml
# Binaries:
#   sdk-compat/amf-task-graph/target/release/amf-task-graph
#   sdk-compat/amf-portal-user/target/release/amf-portal-user
```

### Provisioning Portal Users (`amf-portal-user`)

Direct SQLite mode (default) writes to the exact same `portal_users` SQLite database used by both Python
`agent_runtime/product/auth_store.py` (`SQLiteAuthStore`) and Rust `amf_store::SqliteAuthStore`. A user created by
this CLI authenticates immediately on both Python and Rust gateways (verify `portal_users` is on a shared
persistent volume and `REDIS_URL` auth mirroring is consistent if Redis auth mirroring is enabled).

```bash
# Password piped via stdin (recommended for automation; avoids shell history):
printf '%s\n' "$ADMIN_PASSWORD" | ./sdk-compat/amf-portal-user/target/release/amf-portal-user \
  --username admin \
  --tenant-id admin \
  --role admin \
  --db-path /data/.runtime/portal_auth.db \
  --password-stdin

# Or rely on PORTAL_AUTH_DB (matches Python scripts/create_portal_user.py):
export PORTAL_AUTH_DB=/data/.runtime/portal_auth.db
printf '%s\n' "$ADMIN_PASSWORD" | ./sdk-compat/amf-portal-user/target/release/amf-portal-user \
  --username employee --tenant-id tenant_acme --role user --password-stdin

# Rotate an existing user's tenant, role, and password (preserves created_at):
printf '%s\n' "$NEW_PASSWORD" | ./sdk-compat/amf-portal-user/target/release/amf-portal-user \
  --username employee --tenant-id tenant_acme --role admin \
  --replace-password --password-stdin
```

- Default DB path: `$PORTAL_AUTH_DB` when set; otherwise `<repo_root>/.runtime/portal_auth.db` (same default as
  `scripts/create_portal_user.py`). Pass `--db-path` explicitly when deploying outside the checkout.
- Passwords must be **at least 8 characters**. Omitting `--password-stdin` and `--password` prompts interactively
  (`Password: ` / `Confirm password: `) without echoing on TTYs.
- Optional `--url <gateway_url>` mode uses the admin HTTP API (`/portal/v1/admin/users*`) instead of direct SQLite;
  supply `--token` (or `PORTAL_ACCESS_TOKEN`) or `--admin-username` / `--admin-password` (or env equivalents).
- Exit codes: `0` on success, `1` on validation/duplicate/store errors (message prefixed with
  `create_portal_user failed:` on stderr), `2` on invalid CLI flags.

### Running TaskGraph Orchestration (`amf-task-graph`)

Requires an OpenAI-compatible LLM endpoint (A102, vLLM, OpenAI, or Azure OpenAI) and a reachable memory service
or unified Rust gateway exposing `/v1/memory/write`.

```bash
export OPENAI_BASE_URL="https://<a102-or-openai-compatible-endpoint>/v1"
export OPENAI_API_KEY="<llm-api-key>"
export OPENAI_MODEL="<model-name>"
# Optional if provider only supports chat completions (otherwise default auto tries Responses first):
export OPENAI_API_STYLE="chat"

export MEMORY_SERVICE_API_KEY="<memory-service-key>"

./sdk-compat/amf-task-graph/target/release/amf-task-graph \
  --message "Design and review a cache invalidation fix" \
  --memory-url "http://127.0.0.1:8001" \
  --tenant-id "t_default" \
  --workspace-id "ws_default" \
  --isolation "per_role"
```

- Task artifacts and Task Run snapshots are **task state, not memory**: the orchestrator persists them as local
  JSON files (never to memory tiers — there is no `wm` memory tier anymore, and task artifacts never pollute
  `semantic` recall). Layout under `AMF_TASK_ARTIFACT_DIR` (fallback: `<temp_dir>/amf-task-artifacts`):
  - artifacts: `<root>/<safe_run_id>/artifacts/<safe_task_id>__<safe_name>.json`
  - snapshots: `<root>/<safe_run_id>/snapshots/snapshot_<seq:04>.json`
  The printed artifact `path` is the absolute path of the written JSON file; `entry_id`/`line_start`/`citation`
  are `null`. No `/v1/memory/write` request is issued for task artifacts or snapshots.
- `--isolation per_role` namespaces the run under the role workspace id (`<workspace_id>__role__<agent_id>`);
  `--isolation shared` (default) uses `--workspace-id` as-is. `TaskArtifactSpec.tier` is kept only for JSON
  compatibility (default `"task_state"`) and is ignored for routing.
- `--no-artifacts` disables all artifact/snapshot persistence (zero writes) and still returns the complete
  final result, artifacts (with `entry_id`/`path`/`citation` as `null`), steps, and trace JSON on stdout.
- Memory tiers are exactly `preferences`, `semantic`, `stm`: `tier: "wm"` / `"graph"`, `target: "wm"` / `"graph"`,
  and `/search` `tiers` containing `"wm"`/`"graph"` return HTTP 422 `"Unsupported tier: ..."` on both
  `profile=simple` and `profile=byrag`.
- `--planner-md` defaults to `workflows/AUTO_TASK_GRAPH.md`. Run from the repository root to use the repo's file;
  if the default relative path is missing, built-in default coordinator instructions are used automatically.
  Pass an explicit `--planner-md /path/to/instructions.md` to customize coordinator instructions.
- **LLM planner (`LLMTaskGraphPlanner`)**: `amf-task-graph` uses a real LLM coordinator planner (`planner-md`
  system prompt + user task, JSON graph extraction, one replan on validation/DAG errors via
  `TaskGraphOrchestrator` with `max_replans=1`). This is distinct from memory context planning
  (`CONTEXT_PLANNER_ENABLED`, which is off by default for `amf serve` and unrelated to `amf-task-graph`).
- Stdout is the orchestration result JSON (`run_id`, `goal`, `final`, `artifacts`, `steps`, `orchestration_trace`),
  suitable for piping to `jq`. Exit code is non-zero on planner, validation, LLM, or task execution failure.

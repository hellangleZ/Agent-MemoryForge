# AMF + BY_RAG 全栈部署入口（Rust）

AMF 有两种后端模式：

1. **`simple` / `file_first`（本地记忆存储）**：直接用本仓库自带的 `docker-compose.rust.yml` 或 `docker-compose.rust.prod.yml` 即可，启动 `memory` + `gateway` + `distill_worker`，不依赖 `byrag-mem`。
2. **`byrag`（接 BY_RAG 的 `byrag-mem` 可选向量与重排，图谱仅辅助文档发现）**：使用 BY_RAG 仓库里维护的**全家桶编排**（包含 `byrag-api` + `byrag-worker` + **`byrag-mem`** + AMF `gateway` + `distill_worker` + Redis + Qdrant + Neo4j）。

## 方式 2 一键部署（把两个仓库克隆到同一父目录）

```bash
git clone https://github.com/hellangleZ/BY_RAG_V2.git
git clone https://github.com/hellangleZ/Agent-MemoryForge.git
cd BY_RAG_V2

./scripts/init-full-stack-env.sh      # 自动生成 .env.full-stack 和所有随机密码
# 编辑 .env.full-stack，填入 LLM_BASE_URL / LLM_API_KEY / LLM_MODEL / EMBEDDING_BASE_URL / EMBEDDING_API_KEY 等模型参数
./scripts/deploy-full-stack.sh up     # 构建并启动全部服务 + 自动跑跨服务冒烟测试
```

AMF 侧关键连接参数（编排已默认配好）：
- `AMF_PROFILE=byrag`、`AGENT_MEMORY_BACKEND=byrag_http`
- `AGENT_MEMORY_BYRAG_BASE_URL` 默认指向 `http://byrag-mem:8010`（跨机部署时在 `.env.full-stack` 里把 `BYRAG_MEM_URL` 改成 `byrag-mem` 所在机器的内网 IP）
- `AGENT_MEMORY_BYRAG_SERVICE_KEY` 与 `byrag-mem` 的 `BYRAG_MEMORY_SERVICE_API_KEY` 共用 `MEMORY_SERVICE_API_KEY`（由初始化脚本自动生成一致）
- 异步蒸馏：`gateway` 与 `distill_worker` 统一使用 `MEMORY_DISTILL_ENABLED=1`、`REDIS_DB=3`、同一 `MEMORY_DISTILL_QUEUE_KEY`，避免入队和消费不在同一个 Redis 库导致任务无人消费。

完整说明、跨机分角色启动步骤和常见坑见 BY_RAG 仓库的 `docs/FULL_STACK_DEPLOYMENT.md`。

---

网关运行后，可在 BY_RAG_V2 目录单独启动控制台。默认访问 http://127.0.0.1:18085 。企业身份映射和停用验收见[中文指南](../README.zh-CN.md)。

```sh
docker compose --env-file .env.full-stack -f docker-compose.full-stack.yml --profile portal up -d --build --no-deps amf-portal
```

## Integrating with BY_RAG (Multi-tenant Account Projection & Document Retrieval)

AMF supports connecting to BY_RAG for both **memory storage** (`profile=byrag` → `byrag-mem`) and **enterprise document retrieval & account lifecycle** (`byrag-rag` `/api/retrieve` + `/api/tenant/sync/users`).

### Enabling via `.env` / Docker Compose (env passthrough now included)

`docker-compose.rust.yml` and `docker-compose.rust.prod.yml` now pass all BY_RAG integration env vars into the `memory` and `gateway` services with safe defaults (all features **off** by default). Add to your compose `.env`:

```bash
AMF_PROFILE=byrag
AGENT_MEMORY_BACKEND=byrag_http
AGENT_MEMORY_BYRAG_BASE_URL=http://byrag-mem:8010
# AGENT_MEMORY_BYRAG_SERVICE_KEY defaults to MEMORY_SERVICE_API_KEY when unset

# Document fanout into /v1/memory/context and /v1/memory/retrieve (`data.documents`):
AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED=true
AGENT_MEMORY_BYRAG_DOCS_URL=http://byrag-api:8000
AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY=<same secret as byrag-rag BYRAG_TENANT_PROJECTION_KEY>

# Account sync bridge:
AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true
AGENT_MEMORY_BYRAG_RAG_URL=http://byrag-api:8000
AGENT_MEMORY_BYRAG_USER_SYNC_TIMEOUT_MS=2000
```

Then run `docker compose -f docker-compose.rust.prod.yml up -d --build`.
For cross-machine deployments set `AGENT_MEMORY_BYRAG_BASE_URL` and `AGENT_MEMORY_BYRAG_RAG_URL` to the private LAN IP/hostname of the BY_RAG host. Default timeouts are already sized for cross-machine links (`AGENT_MEMORY_BYRAG_TIMEOUT_MS=7500`, context retrieve budget `2700ms`, LLM `1200s`).

### Identity header & field mapping

| AMF identity / field | BY_RAG field / header | Where it is used |
|---|---|---|
| `tenant_id` (JWT `tenant_id` claim, or service-key body `tenant_id`) | `external_tenant_id` / `X-Tenant-Id` | Docs fanout header & user sync body `external_tenant_id` (and `X-Tenant-Id` header) |
| `workspace_id` (validated `x-workspace-id` header or claim) | `X-Workspace-Id` / `workspace_id` | Docs fanout header; user sync body `workspace_id` (only forwarded when explicitly provided to admin sync endpoints) |
| `username` (equals JWT `sub`) | `external_user_id` / `X-Actor-User-Id` | Docs fanout `X-Actor-User-Id`; user sync `users[].external_user_id` — **exactly AMF `username`/`sub`**, never a derived email alias unless `username` is an email |
| `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` | `X-Byrag-Tenant-Key` | Must match BY_RAG `BYRAG_TENANT_PROJECTION_KEY` (master key) or a bound per-tenant key from `BYRAG_TENANT_SERVICE_KEYS` — on `/api/tenant/sync/users` a per-tenant key only works when `external_tenant_id` matches its bound tenant (mismatch → 403). |

**Important on `workspace_id` in bulk user sync**: bulk sync `/portal/v1/admin/byrag/sync-users` forwards `workspace_id` only if you include it in the request body (otherwise it is omitted from the JSON body). `byrag-rag` resolves the projected internal tenant from `(external_tenant_id, workspace_id)` using its `BYRAG_TENANT_WORKSPACE_ISOLATION` setting — so use the **same** `workspace_id` convention for user sync and docs fanout:
- If BY_RAG runs with `BYRAG_TENANT_WORKSPACE_ISOLATION=shared` (one corpus per tenant): omit `workspace_id` in sync bodies (AMF docs fanout always sends `X-Workspace-Id` for context scoping — check BY_RAG's docs isolation setting when `workspace_id` varies).
- If BY_RAG runs with `BYRAG_TENANT_WORKSPACE_ISOLATION=separate` (default): pass `"workspace_id": "<ws>"` to `disable`/`enable`/`sync-users` so deactivations land on the same per-workspace corpus user mapping that docs fanout queries.

### Where documents live: BY_RAG corpus mapping & explicit binding

- By default on BY_RAG (`BYRAG_TENANT_WORKSPACE_ISOLATION=separate`), each `(external_tenant_id, workspace_id)` pair maps deterministically to its own internal projected BY_RAG tenant (≤64 chars `[A-Za-z0-9_-]`) and gets an isolated document corpus. With `BYRAG_TENANT_WORKSPACE_ISOLATION=shared`, all workspaces of a tenant share one projected corpus.
- Auto-mapping **never** auto-claims an existing native BY_RAG account's `tenant_id` (BY_RAG guards against colliding with existing `tenants` rows).
- **Attaching AMF's `tenant_id` to an already-populated native BY_RAG document corpus**: use BY_RAG's explicit binding APIs on `byrag-rag` (documented in BY_RAG's `docs/TENANT_PROJECTION_AND_SYNC.md` and `docs/ENTERPRISE_ACCOUNT_INTEGRATION.md`):
  - Platform admin (master key in `X-Byrag-Tenant-Key`): `POST {BY_RAG_URL}/api/tenant/bindings` with body `{"external_tenant_id": "<AMF tenant_id>", "internal_tenant_id": "<existing BY_RAG tenant_id>"}` (unbind: `POST /api/tenant/bindings/unbind` with the same body).
  - Native BY_RAG tenant owner invite flow: owner calls `POST {BY_RAG_URL}/api/tenant/bindings/invites` to generate a one-time invite code, then the IAM admin redeems it via `POST {BY_RAG_URL}/api/tenant/bindings/redeem`.
  These are **BY_RAG-side endpoints** on `byrag-rag` (not AMF endpoints); consult BY_RAG's `docs/TENANT_PROJECTION_AND_SYNC.md` and `docs/ENTERPRISE_ACCOUNT_INTEGRATION.md` for full reference.

### Deactivation & account lifecycle semantics (honest tradeoffs)

- **Inside AMF**: disabling a user via `POST /portal/v1/admin/users/disable` blocks them immediately — existing access JWTs fail (`401`) on all `/v1/memory/*` and `/portal/v1/*` routes, login fails, and refresh-token revocation runs as a separate best-effort step. `enable` restores local active status for subsequent logins.
- **Inside BY_RAG (via sync bridge)**: when `AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED=true` and the sync call succeeds (`byrag_sync.ok == true`), `byrag-rag` sets the projected user mapping `is_active = false`, so that user's BY_RAG projection requests (`X-Tenant-Id` + `X-Actor-User-Id`, including `byrag-mcp` `context_pack` doc fanout) return **403**.
- **What is NOT automatically guaranteed**: if a user hits BY_RAG **directly without AMF**, they are protected against AMF offboarding **only if** the BY_RAG sync bridge successfully ran (check `byrag_sync.ok` in the admin response or periodically call `POST /portal/v1/admin/byrag/sync-users` — or use `"strict_byrag_sync": true` to make local offboarding conditional on BY_RAG acknowledging). Users authenticating directly to BY_RAG through an external OIDC IdP that BY_RAG trusts are governed by that IdP unless BY_RAG's OIDC mapping also checks synced `is_active` mappings. Local `byrag-mem` service-key access is governed by `byrag-mem`'s `actor_user_id`/`actor_role` and tenant allow-list, which are per-request body fields from internal callers — never hand `byrag-mem`'s service key to untrusted external users.

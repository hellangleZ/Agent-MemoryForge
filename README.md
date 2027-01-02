# Agent-MemoryForge

**Agent-MemoryForge helps agents carry decisions and personal preferences across conversations.** It resolves whose memory applies, which version is effective and what the caller actually received. The console lets you connect an agent, inspect a call, correct its source and retry the question.

Start standalone with the Rust `simple` profile. Select `byrag` to use `byrag-mem` with optional vector retrieval and reranking. Either profile can independently enable document evidence or publish explicitly approved relationships against a BY_RAG tenant ontology. Memory retrieval never traverses a graph. A graph match can help locate a document passage.

Use `POST /v1/memory/context` with one question. The service separates actionable memory from citable document passages and reports each route’s status. [中文产品定义、接入和示例](docs/AGENT_EVIDENCE.zh-CN.md) · [API](docs/API_REFERENCE.md) · [Deployment](rust/README.md)

Build with `cargo build --release -p amf-server` and run `./target/release/amf serve`. The gateway works with customer-owned agents, the included runtime and MCP.

| Goal | Start with | What to verify |
|---|---|---|
| Carry preferences and decisions into a new conversation | AMF `simple` or `byrag` | Identity, effective version, scope and selected entries |
| Check a rule in the original text | BY_RAG `/api/retrieve` | Passage, revision, applicable source and channel status |
| Compare a prior decision with a current rule | AMF `/v1/memory/context` with document lookup enabled | Separate sources and a clear explanation of any conflict |

For an existing BY_RAG MCP client, `context_pack` remains available. Choose one context entry point per turn to avoid duplicate retrieval.

**Try it in the console.** In the isolated example, Lin and a colleague share a 15-minute rollback window. Only Lin sees a personal response preference. Correct the window to 30 minutes and compare the same question in both versions. Then connect your own agent.

## At a glance

- tenant/workspace/actor isolation
- three memory tiers only: `preferences`, `semantic`, `stm`
- short-term conversation summary chunks (`stm`)
- durable user preferences (`preferences`, key → native JSON value)
- semantic facts and business decisions (`semantic`) with inline entity relationships (`relationship: {subject, relation, object}`)
- canonical JSON records with bitemporal fields (event time vs record time), TTL, `supersedes` / `superseded_by`, and `as_of` / `valid_at` point-in-time queries
- async memory distillation
- authenticated REST API and official Python SDK integration
- admin/operator portal
- quota and usage accounting
- workspace MCP configuration and encrypted workspace secrets
- structured logs for recall, tool intent, distillation, and usage

The Python package name is still `agent-memory` for compatibility. The product
name is **Agent-MemoryForge**.

---

## Contents

- [Why This Exists](#why-this-exists)
- [What Agent-MemoryForge Is](#what-agent-memoryforge-is)
- [Product Architecture](#product-architecture)
- [Memory Logic](#memory-logic)
- [Integration Modes](#integration-modes)
- [LLM Provider Support](#llm-provider-support)
- [Quick Start](#quick-start)
- [Portal](#portal)
- [External MCP](#external-mcp)
- [Security Model](#security-model)
- [Verification](#verification)

---

## Why This Exists

Most agent prototypes treat memory as a prompt appendix, a vector store, or a
chat history table. That works for a demo, but it breaks down when the system
has real customers, multiple workspaces, operational quotas, private user state,
shared project facts, memory update rules, and debugging requirements.

Agent-MemoryForge is designed around a simple product belief:

> The customer's agent should own reasoning and tool orchestration. The memory
> product should own scoped memory storage, retrieval, indexing, distillation,
> auditability, and tenant controls.

This separation keeps your agent architecture flexible. A customer can build
with LangChain today, migrate to LangGraph later, use an internal orchestration
runtime next quarter, and still keep the same memory API.

---

## What Agent-MemoryForge Is

Agent-MemoryForge is a memory infrastructure product with five main surfaces:

| Surface | Role | Customer contract |
| --- | --- | --- |
| Official Python SDK | Customer integration client | Build memory context and write memory from external agents |
| Product Gateway | Public API/control plane | Auth, workspace routing, memory proxy, portal APIs, reference chat, quotas |
| Memory Service | Internal data plane | File-first memory storage, search, read/write, derived index rebuilds |
| Portal | Admin/operator console | Users, quotas, workspaces, MCP secrets, memory inspection, monitoring |
| Reference Runtime | Validation agent | Demo and smoke-test runtime, not required for production customers |

The preferred enterprise mode is the **Memory Layer** mode:

1. Customer agent receives a user request.
2. Customer agent calls the official Python SDK or Gateway memory APIs.
3. Agent-MemoryForge returns scoped memory context.
4. Customer agent sends memory context plus the request to its own LLM stack.
5. Customer agent writes useful facts, preferences, or relationship-bearing
   semantic facts back to Agent-MemoryForge.

---

## What Agent-MemoryForge Is Not

Agent-MemoryForge is intentionally not:

- a replacement for LangChain, LangGraph, OpenAI Agents SDK, AutoGen, or CrewAI
- a generic hosted MCP marketplace
- a vector database wrapper only
- a stateless chatbot
- a system that asks tenants to provide arbitrary local stdio processes in a
  hosted SaaS environment
- a product where Redis, pgvector, or Neo4j become the source of truth

Those boundaries matter. They keep the memory product predictable, auditable,
and deployable in multi-tenant environments.

---

## Core Capabilities

### Multi-Tenant Memory

Every memory operation is scoped by:

- `tenant_id`
- `workspace_id`
- actor identity for private tiers

`semantic` memories are workspace-shared knowledge.
`preferences` and `stm` are actor-private unless accessed by an admin, owner,
system, or service actor.

That gives the product three primary isolation levels:

1. **Tenant**: the enterprise/customer account boundary. Auth tokens carry a
   tenant claim, and portal/admin operations are tenant-scoped.
2. **Workspace**: the operational boundary inside a tenant. Gateway calls require
   `x-workspace-id`; memory, MCP config, tool policy, secrets, prompts, quotas,
   and traces are attached to explicit workspaces.
3. **Actor/user**: the private memory boundary inside a workspace. Preferences
   and STM are filtered by `actor_user_id`/`user_id` for normal users.

RBAC, quotas, token usage accounting, encrypted workspace secrets, and MCP tool
policy are governance controls layered on top of those isolation boundaries.

### File-First Source Of Truth

Markdown files are the canonical memory record. Derived stores can be rebuilt.

This makes the system inspectable:

- humans can review memory artifacts
- entries can include source metadata
- corrupted derived indexes are recoverable
- operational audits do not depend on opaque vector-only state

### Derived Search Indexes

Agent-MemoryForge can use multiple derived stores:

- SQLite FTS for local keyword/BM25 search
- Postgres/pgvector for production semantic vector search
- Neo4j for BY_RAG's document knowledge graph (a separate document-QA capability; it is **not** an AMF memory tier)
- Redis for queues, conversation windows, metrics, runtime cache, and audit

The derived stores accelerate recall. They do not replace the Markdown truth.

### Async Distillation

Chat requests do not run heavy memory extraction inline. The Gateway enqueues a
distillation job. The worker decides what should become STM summary chunks,
semantic facts (optionally carrying an inline `relationship`), or preferences.

That keeps user-visible latency isolated from:

- LLM extraction latency
- retries and rate limits
- memory store failures
- derived index writes

### Context Selection

`/v1/memory/context` (and the official Python SDK / reference runtime) assemble
memory context from the three canonical tiers:

- `preferences` — deterministic, sorted-by-key `## User Preferences` block, returned separately as `stable_prefix` so it can be placed in a cache-stable prefix
- `semantic` — query-ranked `## Relevant Semantic Facts` (each fact may carry an inline `relationship`)
- `stm` — non-overlapping conversation summary chunks, oldest → newest, in `## Recent Conversation Memory`

The Rust evidence route uses deterministic rules. Use `source=memory` for continuity, `documents` for a primary source, `both` to compare, or `auto` to select by task. `messages` contains the budgeted memory. Check `documents.items` separately and require `require_documents=true` when a missing reference must stop the operation.

### Workspace MCP Configuration

Workspace MCP configuration is tenant/workspace data. Users configure remote
HTTPS MCP servers and workspace secrets through the portal. Secrets are stored
encrypted and referenced by placeholder names such as `${CONTEXT7_API_KEY}`.

Local stdio MCP is operator-only. Hosted multi-tenant deployments should not
start arbitrary tenant-defined local processes.

### Reference Agent Runtime

The included runtime is a validation surface:

- prove memory recall
- prove memory write-back
- test async distillation
- test workspace MCP configuration
- inspect traces and quota behavior

Production customers can use their own agent runtime instead.

---

## Product Architecture

```mermaid
flowchart LR
    subgraph Customer["Customer Agent Stack"]
        LC["LangChain / LangGraph"]
        OA["OpenAI Agents SDK"]
        Custom["Custom Agent Loop"]
        Tools["Customer Business Tools"]
        LLM["Customer LLM"]
    end

    subgraph Forge["Agent-MemoryForge"]
        SDK["Python SDK"]
        GW["Product Gateway"]
        Portal["Admin Portal"]
        Runtime["Reference Runtime"]
        Worker["Async Distill Worker"]
        MS["Memory Service"]
    end

    subgraph Stores["Storage and Indexes"]
        MD["Markdown Truth"]
        FTS["SQLite FTS"]
        PG["Postgres + pgvector"]
        Neo["Neo4j"]
        Redis["Redis"]
    end

    subgraph MCP["Workspace MCP"]
        Context7["Context7"]
        Neon["Neon"]
        Supabase["Supabase"]
        CustomMCP["Custom HTTPS MCP"]
    end

    LC --> SDK
    OA --> SDK
    Custom --> SDK
    SDK --> GW
    Portal --> GW
    Runtime --> GW
    GW --> MS
    GW --> Worker
    Worker --> MS
    MS --> MD
    MS --> FTS
    MS --> PG
    MS --> Neo
    GW --> Redis
    Worker --> Redis
    GW --> MCP
    LC --> LLM
    OA --> LLM
    Custom --> LLM
    LC --> Tools
    OA --> Tools
    Custom --> Tools
```

---

## Code Architecture

```mermaid
flowchart TB
    Root["Repository"]

    Root --> SDKLib["agent_memory_lib"]
    SDKLib --> Client["client.py - MemoryClient"]
    SDKLib --> Text["text_processing.py"]
    SDKLib --> EmbClient["embedding_client.py"]

    Root --> Framework["agent_memory_framework"]
    Framework --> Agent["agent.py / runtime.py"]
    Framework --> Loop["execution_loop.py"]
    Framework --> Tools["tools.py"]
    Framework --> MCPClient["mcp_http_client.py / mcp_stdio_client.py"]
    Framework --> MemoryRuntime["memory_runtime"]
    MemoryRuntime --> ContextBuilder["context_builder.py"]
    MemoryRuntime --> Planner["context_planner.py"]
    MemoryRuntime --> Safety["memory_safety.py"]
    Framework --> DistillCore["memory_distill"]

    Root --> MemoryService["agent_memory_service"]
    MemoryService --> App["app.py - FastAPI"]
    MemoryService --> Orchestrator["orchestrator.py"]
    MemoryService --> Backends["backends/file_first.py"]
    Backends --> Entries["file_first/entries.py"]
    Backends --> SQLite["file_first/index_sqlite.py"]
    Backends --> Pgvector["file_first/index_pgvector.py"]
    MemoryService -. legacy Python only .-> Graph["derived/graph_neo4j.py (kg_relation, removed memory tier)"]

    Root --> Product["agent_runtime/product"]
    Product --> Gateway["gateway/core_routes.py"]
    Product --> PortalRoutes["gateway/portal_routes.py"]
    Product --> PortalHelpers["gateway/portal_helpers.py"]
    Product --> Auth["auth_store.py / auth_tokens.py"]
    Product --> Usage["usage_store.py"]
    Product --> Obs["observability.py"]
    Product --> DistillQueue["memory_distill/queue.py"]

    Root --> Scripts["scripts"]
    Scripts --> Worker["memory_distill_worker.py"]
    Scripts --> Services["services.sh"]
    Scripts --> ProviderCheck["check_providers.py"]

    Root --> PortalUI["portal-ui"]
    PortalUI --> Next["Next.js control plane"]
```

---

## Memory Logic

```mermaid
sequenceDiagram
    participant User
    participant Agent as Customer Agent
    participant SDK as Official Python SDK
    participant GW as Product Gateway
    participant MS as Memory Service
    participant Store as Markdown + Derived Indexes
    participant LLM as Customer LLM
    participant Worker as Distill Worker

    User->>Agent: Ask a question or start a task
    Agent->>SDK: build_context(query, user_id, conversation_id)
    SDK->>GW: Authenticated memory search/read
    GW->>MS: Scoped memory proxy
    MS->>Store: Retrieve preferences, semantic, STM summaries
    Store-->>MS: Hits with canonical data
    MS-->>GW: Scoped memory response
    GW-->>SDK: Memory context (stable_prefix + dynamic_context)
    SDK-->>Agent: System/context messages
    Agent->>LLM: User request + memory context
    LLM-->>Agent: Answer and actions
    Agent->>SDK: write useful memory
    SDK->>GW: /v1/memory/write
    GW->>MS: Persist scoped memory
    MS->>Store: Write canonical JSON record and update indexes
    GW->>Worker: Enqueue async distillation after reference chat turns
    Worker->>MS: Write distilled STM chunk summary, semantic facts, preferences
```

---

## Memory Tiers

Agent-MemoryForge supports **exactly three memory tiers: `preferences`, `semantic`, `stm`**.

| Tier | Scope | Purpose | Example |
| --- | --- | --- | --- |
| `preferences` | Actor-private | Durable user preferences (upsert by `(user_id, key)`, native JSON value) | `output_language` → `"zh-CN"` |
| `semantic` | Workspace-shared | Long-term facts, decisions, constraints, contracts; optional inline `relationship` | "finance_mrr refresh SLA is T+1 by 09:00." |
| `stm` | Actor-private | Non-overlapping conversation summary chunks (`covers_from_turn`..`covers_to_turn`) | "今晚只对灰度集群发布 Helios-Release-V9，不动主生产库。" |

Entity-to-entity relationships are **not** a separate tier: they live inside each
`semantic` (or `stm`) record as an optional `relationship` JSON field
`{"subject": "billing-service", "relation": "depends_on", "object": "auth-gateway"}`
and are queryable with the `entity` / `relation` search filters.

> **Breaking change (3-tier refactor):** the old `wm` (working memory) and `graph`
> (`kg_relations` text-triple) memory tiers were **removed**. `POST /v1/memory/write`
> or `/read` with `tier: "wm"` / `"graph"`, or `/search` with explicit `tiers`
> containing `"wm"` / `"graph"`, now return **HTTP 422 `Unsupported tier: ...`**.
> Task state belongs to the agent runtime. Approved `semantic.relationship` values can be published separately to BY_RAG under a pinned tenant ontology. The document search can use graph neighbors to find actual passages.

Every tier returns a strict fixed-key canonical JSON `data` object (11 keys for
`preferences`, 15 for `semantic`, 15 for `stm`) with bitemporal fields
(`occurred_at` / `recorded_at` / `valid_from` / `valid_until` / `created_at` /
`expires_at`) and lifecycle controls (`as_of`, `valid_at`, `exclude_recent_turns`,
`supersedes` / `superseded_by`, `auto_supersede`, `ttl_s`). See
[API Reference](docs/API_REFERENCE.md#memory-tiers-and-canonical-data-schemas) for the
exact schemas.

```mermaid
flowchart LR
    Query["Incoming Query"]
    Policy["Recall Policy"]
    Private["Private Tiers: preferences, stm"]
    Shared["Shared Tier: semantic"]
    Rank["Rank, dedupe, budget"]
    Context["LLM Context"]

    Query --> Policy
    Policy --> Private
    Policy --> Shared
    Private --> Rank
    Shared --> Rank
    Rank --> Context
```

---

## Integration Modes

### 1. Memory Layer Mode

This is the recommended product path.

Your agent keeps its own:

- LLM provider
- prompt strategy
- tool loop
- business tools
- planner and orchestration framework

Agent-MemoryForge owns:

- scoped memory storage
- search and recall
- embedding and derived indexes
- async distillation
- audit and metrics
- workspace controls
- portal administration

### 2. Gateway-as-Tool Mode

You can wrap `/v1/chat` as a tool when you want the hosted reference runtime to
answer. This is useful for demos, validation, and product smoke tests.

It is not the main enterprise integration contract because the customer is then
delegating the agent loop to the reference runtime.

### 3. MCP Facade Mode

If your agent platform prefers MCP, expose the memory APIs as MCP tools and let
your platform decide when to call them.

The memory product remains the scoped memory backend.

### What Your Agent Owns vs What Forge Owns

In production, Agent-MemoryForge is usually not the component that decides the
final answer. Your LangChain, LangGraph, OpenAI Agents SDK, CrewAI, AutoGen, or
custom runtime can keep doing that.

| Responsibility | Customer agent stack | Agent-MemoryForge |
| --- | --- | --- |
| User-facing reasoning | Yes | Reference runtime only |
| Business tool orchestration | Yes | No |
| LLM choice for final answer | Yes | Only for reference runtime |
| Memory recall API | Calls Forge | Serves scoped context |
| Memory write API | Calls Forge | Persists and indexes |
| Embeddings and index space | Usually no | Yes, enterprise-controlled |
| Async distillation LLM | Usually no | Yes, enterprise-controlled |
| Tenant, user, workspace controls | Integrates | Enforces |
| Audit, quota, trace data | Consumes | Records |

This split is intentional. It lets an enterprise standardize memory quality,
quota accounting, indexing, and retention without forcing every application
team to rebuild its agent stack.

---

## Python SDK Example

```python
from agent_memory_lib import MemoryClient

memory = MemoryClient(
    "https://gateway.example.com",
    tenant_id="tenant_acme",
    workspace_id="dw_ops",
    access_token="<gateway_access_token>",
)

query = "What is the freshness SLA for finance_mrr?"

memory_context = memory.build_context(
    query=query,
    user_id="user_123",
    conversation_id="conv_123",
)

messages = [
    *memory_context,
    {"role": "user", "content": query},
]

# Send messages to LangChain, LangGraph, OpenAI Agents SDK, or your own LLM
# caller. After the useful turn, write memory back:

memory.memory_write(
    tier="semantic",
    scope="project",
    content="finance_mrr freshness SLA is T+1 by 09:00 Asia/Shanghai.",
    metadata={
        "source": "customer_agent",
        # Optional inline relationship (replaces the removed `graph` memory tier):
        "relationship": {"subject": "finance_mrr", "relation": "owned_by", "object": "Alice"},
    },
)
```

---

## LangChain Example

The included memory-layer example keeps LangChain as the agent owner and uses
Agent-MemoryForge only for recall and write-back.

```bash
python examples/langchain_memory_layer_agent.py \
  --gateway-url http://127.0.0.1:8080 \
  --tenant-id t_zhouboyang \
  --workspace-id ws_default \
  --user-id zhouboyang \
  --mint-dev-token \
  --load-requests 20 \
  --concurrency 5
```

A passing run proves:

- the official Python SDK can authenticate through the Gateway
- `/v1/memory/write` stores private and shared memory
- `build_context()` recalls expected memory tiers
- LangChain can own the LLM step
- concurrent recall returns expected facts and latency metrics

---

## REST API Example

Production integrations should call the Product Gateway or official Python SDK.
The Memory Service should stay private.

```bash
curl -X POST https://gateway.example.com/v1/memory/search \
  -H 'authorization: Bearer <gateway_access_token>' \
  -H 'x-workspace-id: dw_ops' \
  -H 'content-type: application/json' \
  -d '{
    "query": "finance_mrr freshness SLA",
    "top_k": 5,
    "tiers": ["semantic"]
  }'
```

Write memory:

```bash
curl -X POST https://gateway.example.com/v1/memory/write \
  -H 'authorization: Bearer <gateway_access_token>' \
  -H 'x-workspace-id: dw_ops' \
  -H 'content-type: application/json' \
  -d '{
    "tier": "semantic",
    "scope": "project",
    "content": "finance_mrr owner is Alice and refresh SLA is 09:00.",
    "data": {
      "text": "finance_mrr owner is Alice and refresh SLA is 09:00.",
      "category": "fact",
      "tags": ["dw", "sla"],
      "source": "customer_agent",
      "relationship": {"subject": "finance_mrr", "relation": "owned_by", "object": "Alice"}
    }
  }'
```

The response `data` carries the canonical tier JSON object under `data` plus
`superseded` (entry ids that this write replaced):

```json
{
  "status": "success",
  "data": {
    "entry_id": "a41e...",
    "path": "memory/2027-01-02.md",
    "created_at": "2027-01-02T10:00:00Z",
    "line_start": 1,
    "superseded": [],
    "data": {
      "text": "finance_mrr owner is Alice and refresh SLA is 09:00.",
      "category": "fact",
      "tags": ["dw", "sla"],
      "importance": 0.7,
      "source": "customer_agent",
      "user_id": null,
      "occurred_at": null,
      "valid_from": null,
      "valid_until": null,
      "recorded_at": "2027-01-02T10:00:00Z",
      "created_at": "2027-01-02T10:00:00Z",
      "expires_at": null,
      "supersedes": [],
      "relationship": {"subject": "finance_mrr", "relation": "owned_by", "object": "Alice"},
      "entry_id": "a41e..."
    }
  }
}
```

> Writing `"tier": "wm"`, `"tier": "graph"`, `"target": "wm"` or `"target": "graph"`
> returns **HTTP 422** (`"Unsupported tier: wm"` / `"Unsupported tier: graph"`); these
> values are never silently stored into `stm` or `semantic`.

---

## LLM Provider Support

Agent-MemoryForge supports OpenAI-compatible providers for:

- the reference runtime
- async memory distillation
- optional context planning

It supports both API styles:

| Mode | Value | Behavior |
| --- | --- | --- |
| Auto | `OPENAI_API_STYLE=auto` | Prefer Responses API, fall back to Chat Completions when Responses is clearly unavailable |
| Responses | `OPENAI_API_STYLE=responses` | Force Responses API |
| Chat | `OPENAI_API_STYLE=chat` | Force Chat Completions |

Agent-MemoryForge is **not** Responses-API-only. Use `OPENAI_API_STYLE=chat`
when your provider implements `/v1/chat/completions` but does not implement the
OpenAI Responses API.

Recommended defaults:

- Use `auto` with OpenAI and Azure OpenAI-compatible endpoints.
- Use `chat` for OpenAI-compatible gateways that only implement
  `/chat/completions`.
- Use component-specific overrides for distillation or context planning when
  those run on different models or providers.

Example:

```bash
LLM_PROVIDER=openai-like
OPENAI_BASE_URL=https://api.openai.com/v1
OPENAI_API_KEY=<openai_api_key>
OPENAI_MODEL=gpt-4o-mini
OPENAI_API_STYLE=auto
```

Chat Completions-only provider:

```bash
LLM_PROVIDER=openai-like
OPENAI_BASE_URL=https://openai-compatible.example.com/v1
OPENAI_API_KEY=<provider_api_key>
OPENAI_MODEL=<model_or_deployment_name>
OPENAI_API_STYLE=chat
```

Separate distillation override:

```bash
MEMORY_DISTILL_PROVIDER=openai-like
MEMORY_DISTILL_OPENAI_BASE_URL=https://openai-compatible.example.com/v1
MEMORY_DISTILL_OPENAI_API_KEY=<provider_api_key>
MEMORY_DISTILL_MODEL=<small_extraction_model>
MEMORY_DISTILL_OPENAI_API_STYLE=chat
```

Separate context planner override:

```bash
CONTEXT_PLANNER_ENABLED=1
CONTEXT_PLANNER_PROVIDER=openai-like
CONTEXT_PLANNER_OPENAI_BASE_URL=https://openai-compatible.example.com/v1
CONTEXT_PLANNER_OPENAI_API_KEY=<provider_api_key>
CONTEXT_PLANNER_MODEL=<small_planner_model>
CONTEXT_PLANNER_OPENAI_API_STYLE=chat
```

---

## Quick Start

There are two common local paths:

- **Docker stack**: fastest way to run the product locally, including Portal,
  Gateway, Memory Service, Redis, Postgres/pgvector, Neo4j, and the async
  distillation worker.
- **Python development install**: useful when you want to run tests, work on the
  SDK/framework, or start individual services manually.

`pip install -e ".[all]"` only installs the Python package and optional Python
dependencies. It does **not** start Docker, pull database images, create
containers, or download embedding models.

### Requirements

- Python 3.11+
- Docker and Docker Compose v2
- Node.js 20+ if developing the portal outside Docker

### Option A: Run The Docker Stack

Use this path when you want the full product running locally: Portal, Gateway,
Memory Service, Redis, Postgres/pgvector, Neo4j, and the async distillation
worker.

#### 1. Clone the repository

```bash
git clone https://github.com/hellangleZ/Agent-MemoryForge.git
cd Agent-MemoryForge
```

#### 2. Create a local environment file

```bash
cp env.min.example .env
```

Edit `.env` and set the LLM provider values.

For OpenAI or an OpenAI-compatible endpoint that supports Responses API:

```bash
LLM_PROVIDER=openai-like
OPENAI_API_KEY=<openai_api_key>
OPENAI_MODEL=gpt-4o-mini
OPENAI_API_STYLE=auto
```

For a Chat Completions-only OpenAI-compatible endpoint:

```bash
LLM_PROVIDER=openai-like
OPENAI_BASE_URL=https://openai-compatible.example.com/v1
OPENAI_API_KEY=<provider_api_key>
OPENAI_MODEL=<model_or_deployment_name>
OPENAI_API_STYLE=chat
```

If your machine already uses the default ports, override them in `.env` before
starting:

```bash
PORTAL_PORT=3300
GATEWAY_PORT=18080
POSTGRES_PORT=25432
REDIS_PORT=26379
NEO4J_HTTP_PORT=27474
NEO4J_BOLT_PORT=27687
```

The service script reads `.env` directly. One-off shell variables still win:

```bash
PORTAL_PORT=3300 scripts/services.sh start
```

#### 3. Start the stack

```bash
scripts/services.sh start
```

On first run, Docker Compose pulls public images such as Redis, Neo4j, and
Postgres/pgvector, then builds the local Gateway, Memory Service, distillation
worker, embedding image, and Portal image as needed.

Later `start` and `restart` commands reuse existing images. Use `--build` after
source or dependency changes:

```bash
scripts/services.sh --build restart
```

Local development secrets are generated under `.runtime/` when they are missing.
Do not use those generated values for production.

Vector search is stored in Postgres/pgvector. The optional local embedding
service is disabled by default for fast startup. To run local ONNX embeddings,
provide a real model folder and enable the vector profile:

```bash
AGENT_MEMORY_VECTOR_ENABLED=1 HOST_MODEL_PATH=/absolute/path/to/onnx-model-folder scripts/services.sh --build start
```

Agent-MemoryForge does not download ONNX embedding model files automatically.
For production, prefer a managed embedding provider or a controlled internal
model artifact pipeline.

#### 4. Check health

Default local URLs:

- Portal: `http://127.0.0.1:3000`
- Gateway: `http://127.0.0.1:8080`
- Gateway health: `http://127.0.0.1:8080/health`
- Memory Service: internal Docker service `memory:8001`
- Redis: `127.0.0.1:16379`
- Postgres: `127.0.0.1:15432`
- Neo4j: `http://127.0.0.1:17474`

Health check:

```bash
curl -fsS http://127.0.0.1:8080/health
```

Expected response:

```json
{"ok":true}
```

If you changed `GATEWAY_PORT`, use that port in the health-check URL.

#### 5. Create the first Portal admin

There is no default admin account, and public signup is disabled by default.
Create a local admin after cloning. The script prompts for the password so it is
not written into shell history:

```bash
python scripts/create_portal_user.py \
  --username admin \
  --tenant-id admin \
  --role admin
```

Then open:

```text
http://127.0.0.1:3000/admin/login
```

If you changed `PORTAL_PORT`, use that port instead.

For local-only development you can enable browser signup with:

```bash
PORTAL_SIGNUP_ENABLED=1
scripts/services.sh restart
```

Do not enable public signup in production unless it is protected by your own
identity and tenant-provisioning flow.

#### 6. Useful service commands

Useful commands:

```bash
scripts/services.sh status
scripts/services.sh logs gateway
scripts/services.sh logs distill_worker
scripts/services.sh stop
scripts/services.sh --build restart
```

`stop` stops containers and removes orphan containers for the selected Compose
project. It does not remove named data volumes. Use `destroy` only when you want
to delete local Redis/Postgres/Neo4j/memory volumes for that Compose project:

```bash
scripts/services.sh destroy
```

#### 7. Write and recall a memory from the SDK

Install the SDK locally, then use the Gateway URL from your stack:

```bash
python -m venv .venv
source .venv/bin/activate
python -m pip install -U pip
python -m pip install -e ".[all]"
```

Production apps should use real workspace-scoped tokens. For local development,
you can mint a dev token in the example runner:

```bash
python examples/langchain_memory_layer_agent.py \
  --gateway-url http://127.0.0.1:8080 \
  --tenant-id admin \
  --workspace-id ws_default \
  --user-id admin \
  --mint-dev-token \
  --load-requests 5 \
  --concurrency 1
```

That example writes sample memory, recalls it through `build_context()`, and
prints latency metrics.

If you changed `GATEWAY_PORT`, pass the updated Gateway URL.

### Option B: Python Development Install

Use this when you want the Python package in editable mode for tests or local
service development:

```bash
git clone https://github.com/hellangleZ/Agent-MemoryForge.git
cd Agent-MemoryForge

python -m venv .venv
source .venv/bin/activate
python -m pip install -U pip
python -m pip install -e ".[all]"
```

This path does not start Redis, Postgres, Neo4j, Gateway, Portal, or the
distillation worker. Start those with Docker Compose or run individual services
manually according to the deployment guides.

### Common Startup Problems

| Symptom | Cause | Fix |
| --- | --- | --- |
| `bind: address already in use` | Another service is using a default port | Set `PORTAL_PORT`, `GATEWAY_PORT`, `POSTGRES_PORT`, `REDIS_PORT`, `NEO4J_HTTP_PORT`, or `NEO4J_BOLT_PORT` in `.env` |
| Portal opens but login fails | No Portal user exists yet | Run `python scripts/create_portal_user.py --username admin --tenant-id admin --role admin` |
| Chat works slowly | Distillation or provider calls are enabled against a slow LLM | Keep `MEMORY_DISTILL_ENABLED=0` for quick local UI tests, then enable it when testing memory extraction |
| Local embedding service fails | `HOST_MODEL_PATH` does not contain a real ONNX model | Keep `AGENT_MEMORY_VECTOR_ENABLED=0`, or mount a real model folder |
| Changes do not appear in Docker | Existing images were reused | Run `scripts/services.sh --build restart` |

---

## Production Deployment Notes

Minimum production posture:

- set `APP_ENV=production`
- keep Memory Service private on an internal network
- expose the Product Gateway and Portal through HTTPS
- set `AGENT_MEMORY_SERVICE_API_KEY`
- set strong, distinct values for:
  - `AUTH_JWT_SECRET`
  - `AUTH_REFRESH_TOKEN_HASH_SECRET`
  - `PORTAL_SECRETS_KEY`
  - `AGENT_GATEWAY_API_KEY` if using gateway API-key enforcement
- use Postgres/pgvector for production vector search
- keep async distillation in the worker
- keep local stdio MCP disabled for tenant self-service
- keep `/v1/full-chain/*` disabled unless you are operating a trusted internal
  environment
- monitor Redis, Postgres, disk usage for Markdown truth, and distill queue lag

Production compose:

```bash
scripts/services.sh --prod start
```

See:

- [Configuration Reference](docs/CONFIG_REFERENCE.md)
- [Docker Deployment](docs/DEPLOYMENT_DOCKER.md)
- [Standard Deployment](docs/DEPLOYMENT_STANDARD.md)

---

## Portal

The portal is an admin/developer control plane. It is not the primary customer
agent runtime.

Use it to:

- manage users and workspace membership
- inspect quotas and usage
- configure workspace MCP servers and secrets
- manage workspace tool policy
- inspect memory and traces
- validate reference chat behavior
- debug distillation and recall

The portal frontend lives in `portal-ui/` and is built with Next.js.

### What The Portal Is For

| Area | Purpose |
| --- | --- |
| Admin Overview | Tenant-level accounts, usage, quota, and operational shortcuts |
| Users | Create employees, reset passwords, update roles, delete accounts, and inspect tenant scope |
| Workspaces | Manage workspace records and membership |
| Tools | Configure HTTPS MCP servers, workspace secrets, allowlists, denylists, and discovery |
| Memory | Inspect memory counts, rebuild derived indexes, and search memory tiers |
| Runs | Inspect reference-runtime traces |
| Monitoring | Review audit events, token usage, quota enforcement, and operational metrics |
| Profile | Change the current user's password and inspect session identity |
| Debug Chat | Validate the reference runtime; not the primary production integration surface |

### Portal Screenshots

The screenshots below use local demo data only.

Admin overview:

![Agent-MemoryForge admin overview](docs/assets/portal-admin-overview.png)

Workspace MCP configuration and redacted secrets:

![Agent-MemoryForge workspace MCP configuration](docs/assets/portal-tools-mcp.png)

Memory inspection and search:

![Agent-MemoryForge memory search](docs/assets/portal-memory-search.png)

### Portal Development

```bash
cd portal-ui
npm install
npm run lint
npm run build
```

The Docker image uses `npm ci`, so `portal-ui/package-lock.json` is committed for
reproducible open-source builds.

---

## External MCP

Remote HTTPS MCP servers are tenant/workspace configuration. Configure them in
the portal and store secrets as encrypted workspace secrets.

Common presets include:

- Context7 for library and documentation lookup
- Neon for database/project operations
- Supabase for database/project operations
- custom HTTPS MCP servers

Tool exposure is policy-driven. The reference runtime should only expose MCP
tools when intent matches the user query and the workspace policy allows them.

Local stdio MCP should remain an operator-controlled feature in hosted
multi-tenant deployments.

---

## Observability

The product emits structured events for:

- chat requests and success/failure
- tool intent and visible tools
- tool start/end
- memory search
- distill enqueue, skip, and worker result
- token usage and quota enforcement

The goal is operational explainability. When a user asks "why did this answer
include that memory?" or "why did it call this tool?", the system should have a
traceable answer.

---

## Security Model

### Tenant And Workspace Isolation

All product APIs should be scoped to an explicit tenant and workspace.

Private tiers require actor checks:

- ordinary users can access their own `preferences` and `stm`
- `admin`, `owner`, `system`, and `service` actors can access private tiers for operational flows
- `semantic` is shared workspace knowledge
- callers that omit `actor_role` are treated as least-privilege `user`, never `system`
- gateway chat history and STM paths are scoped per `user_id`; legacy unscoped
  records are only readable when their `user_id` metadata matches the caller
- superseding another user's private `preferences`/`stm` entry as a non-privileged
  caller is rejected atomically with HTTP 403 before any write happens
- workspace configuration, secrets, MCP apply, tool policy, agents, and index
  rebuild writes require workspace owner/admin or platform admin, including on
  `ws_default`

### Authentication And Rate Limiting

`LoginRateLimitMiddleware` keys limits by `request.client.host` by default and
ignores client-supplied `X-Forwarded-For`. Behind a reverse proxy, set
`LOGIN_RATE_LIMIT_TRUSTED_PROXIES` to the proxy's IP/CIDR list so XFF from trusted
proxies is honored (walking the XFF chain from right to left past trusted hops).
`docker-compose.prod.yml` sets this for private Docker networks.

### Secrets

Do not commit real secrets.

Ignored by default:

- `.env`
- `.env.*.bak`
- `.runtime/`
- logs
- local databases
- backup files

Workspace MCP secrets are encrypted with `PORTAL_SECRETS_KEY`.

### Internal Service Key

The Memory Service requires `x-agent-memory-service-key` by default. Customer
agents should not receive this key. They should call the Product Gateway with a
workspace-scoped bearer token.

### Pre-Open-Source Secret Scan

Before publishing or pushing a release branch, run:

```bash
git status -sb
git diff --check
git grep -n -I -E 'sk-[A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9_]{20,}|xox[baprs]-|-----BEGIN [A-Z ]*PRIVATE KEY-----|postgres(ql)?://[^[:space:]"]+:[^[:space:]"]+@|mongodb(\\+srv)?://[^[:space:]"]+:[^[:space:]"]+@' -- .
git grep -n -I -E 'password[[:space:]]*[:=]|api[_-]?key[[:space:]]*[:=]|token[[:space:]]*[:=]|secret[[:space:]]*[:=]' -- .
```

For staged changes:

```bash
git diff --cached --check
git diff --cached | rg -n 'sk-[A-Za-z0-9_-]{8,}|gh[pousr]_[A-Za-z0-9_]{20,}|xox[baprs]-|-----BEGIN [A-Z ]*PRIVATE KEY-----|postgres(ql)?://[^[:space:]"]+:[^[:space:]"]+@|mongodb(\\+srv)?://[^[:space:]"]+:[^[:space:]"]+@|password[:=]|api[_-]?key[:=]|token[:=]|secret[:=]' || true
```

Expect placeholders in example files. Do not accept real credentials in source.

---

## Verification

Backend:

```bash
# 1) Original Python codebase tests (run Python source under tests/ — 554 passing here does NOT test Rust binaries):
python -m pytest tests/unit -q
python -m pytest tests/integration -q
python -m pytest tests -q
```

Rust binaries and crates (the Rust implementation):

```bash
export PATH="$HOME/.cargo/bin:$PATH"
# Workspace crates (does NOT include sdk-compat/* which are separate workspaces):
cargo test --workspace --no-fail-fast

# Standalone SDK / CLI crates under sdk-compat/ (each has its own [workspace] and Cargo.lock,
# so adding them to root Cargo.toml `members` would cause a nested-workspace error — test explicitly):
cargo test --manifest-path sdk-compat/amf-sdk/Cargo.toml --locked
cargo test --manifest-path sdk-compat/amf-task-graph/Cargo.toml --locked
cargo test --manifest-path sdk-compat/amf-portal-user/Cargo.toml --locked

# Black-box Rust parity tests (spawns compiled Rust binaries, not Python app code):
cargo build -p amf-server --bin amf -p amf-distill-worker --bin amf-distill-worker
AMF_BIN="$PWD/target/debug/amf" \
AMF_AMF_BIN="$PWD/target/debug/amf" \
AMF_DISTILL_WORKER_BIN="$PWD/target/debug/amf-distill-worker" \
python -m pytest -c /dev/null -o addopts="" -p no:cacheprovider -m "not live" parity-tests -q

# Or run all gates in one script (adds fmt/clippy + Python original tests in a separate step):
bash scripts/run_rust_parity_checks.sh

# Python original `MemoryClient` smoke gate against a real spawned Rust `amf` (exits non-zero on any mismatch):
python sdk-compat/python_client_smoke.py --no-build  # or with default build
```

Portal:

```bash
cd portal-ui
npm run lint
npm run build
```

Provider smoke checks:

```bash
python scripts/check_providers.py
```

Canonical 3-tier memory format validator (stdlib only; writes to a random
`fmtcheck_<hex>` tenant and cleans up in `finally`):

```bash
AMF_BASE_URL=http://127.0.0.1:18080 MEMORY_SERVICE_API_KEY="$MEMORY_SERVICE_API_KEY" \
  python3 scripts/validate_amf_memory_format.py
```

LangChain memory-layer E2E:

```bash
python examples/langchain_memory_layer_agent.py \
  --mint-dev-token \
  --load-requests 20 \
  --concurrency 5
```

---

## Development Workflow

Recommended loop:

1. Make the change.
2. Add focused tests for the changed behavior.
3. Run the focused test file.
4. Run the full backend suite before release.
5. Run portal lint/build for UI or portal API changes.
6. Run secret scans before staging and after staging.
7. Commit only source, docs, tests, and required lockfiles.

Do not commit:

- `.env`
- `.runtime/`
- generated logs
- local SQLite databases
- coverage output
- temporary screenshots
- local backup files

---

## Repository Map

| Path | Purpose |
| --- | --- |
| `agent_memory_lib/` | Public Python SDK and client helpers |
| `agent_memory_framework/` | Agent runtime primitives, tool loop, MCP clients, memory context assembly |
| `agent_memory_service/` | Internal memory service and file-first backend |
| `agent_runtime/product/` | Product Gateway, portal APIs, auth, usage, observability |
| `agent_runtime/memory_distill/` | Distillation queue and settings |
| `scripts/memory_distill_worker.py` | Async memory distillation worker |
| `scripts/services.sh` | Local Docker stack lifecycle |
| `portal-ui/` | Next.js admin/operator portal |
| `examples/` | Integration examples and smoke tests |
| `docs/` | Detailed architecture, API, config, deployment, and integration docs |
| `scripts/validate_amf_memory_format.py` | Standalone stdlib validator for the 3-tier canonical JSON / bitemporal format |
| `tests/` | Unit and integration tests (Python original code is frozen; Rust parity lives in `parity-tests/`) |

---

## Documentation

- [Product Overview](docs/PRODUCT_OVERVIEW.md)
- [Architecture](docs/ARCHITECTURE.md)
- [API Reference](docs/API_REFERENCE.md)
- [Configuration Reference](docs/CONFIG_REFERENCE.md)
- [LangChain Integration](docs/LANGCHAIN_INTEGRATION.md)
- [Service Operations](docs/SERVICE_OPERATIONS.md)
- [Docker Deployment](docs/DEPLOYMENT_DOCKER.md)
- [Standard Deployment](docs/DEPLOYMENT_STANDARD.md)
- [User Guide](docs/USER_GUIDE.md)

---

## License

MIT. See [LICENSE](LICENSE).

---

## Project Status

Agent-MemoryForge is designed as a memory layer that can be embedded into real
agent platforms, not as a toy chat demo. The reference runtime and portal exist
to validate and operate the memory product. The stable integration contract is
the Gateway memory API plus the official Python SDK.

## Multi-Tenant Isolation & BY_RAG Field Interoperability

- **Isolation model**: AMF scopes memory by `(tenant_id, workspace_id)` and isolates private tiers (`preferences`, `stm`) per `actor_user_id` (with `metadata.user_id` as the stored owner). JWT callers always derive `tenant_id`, `workspace_id` (`x-workspace-id` header or claim), `actor_user_id` (`sub`), and `actor_role` (DB role: `admin` or `user`) server-side — client body fields cannot spoof them. Tenant/workspace/group boundaries are `tenant_id` (workspaces are sub-spaces); `group_id` is not a separate storage key.
- **Service-key callers** (internal trusted services, e.g. `amf-distill-worker`): `actor_user_id` and `actor_role` are passed explicitly in the body; omitting `actor_user_id` stays fail-closed (`actor_role` defaults to `"user"`), and `byrag` profile forwards explicit tenant allow-list `403` responses without fail-open fallback.
- **BY_RAG `byrag-mem` backend (`profile=byrag`)**:
  - Sends `x-agent-memory-service-key` header only (never end-user JWTs) and `actor_user_id`/`actor_role` in JSON bodies to `/v1/memory/{write,search,read,get,delete,stats,retrieve,index/rebuild}` plus `/v1/memory/status`. Document RAG (`byrag-rag` `/api/query` or `/api/retrieve`) is **not** called by the memory backend.
  - Caller-supplied `metadata.id` is never forwarded as upstream `entry_id` (preventing cross-user row overwrite and cross-tenant Qdrant vector point ID collisions); a fresh UUID is assigned upstream and the original value is preserved in `metadata.client_id`.
  - Responses are normalized for cross-profile compatibility so both profiles (`simple` and `byrag`) emit byte-identical canonical `data` (11/15/15 fixed keys). `stats` reports normalized `preferences` / `semantic` / `stm` / `ltm` / `entries` / `file_first` only (the legacy `wm`, `knowledge_graph`, and `graph_enabled` keys are gone), `delete` returns boolean `deleted` (plus `deleted_count`), `retrieve` reports `backend_calls: 1` for the single batch HTTP call, and upstream `message` error envelopes surface as readable `detail` strings. Private `read` by `key` with no match returns `null` (unkeyed returns `{}`). Legacy `wm`/`graph` rows in an older upstream `byrag-mem` are never returned or counted.
  - Current `byrag-mem` (`validate_path_part`) rejects `.` in `actor_user_id` / `tenant_id` / `workspace_id` (e.g. email IDs) with `422 Invalid actor_user_id`; AMF surfaces this cleanly (`422`) rather than silently dropping data.

### BY_RAG Integration: Memory Backend, Document Fanout & Enterprise Account Sync

AMF integrates with BY_RAG in three opt-in layers (each disabled by default, so default `simple` deployments are 100% unchanged):

1. **Memory backend (`profile=byrag`)**: delegates memory storage/recall to BY_RAG's `byrag-mem` (`AGENT_MEMORY_BYRAG_BASE_URL` + `AGENT_MEMORY_BYRAG_SERVICE_KEY`), keeping `tenant_id`/`workspace_id`/`actor_user_id` isolation end-to-end.
2. **Document-RAG fanout (`AGENT_MEMORY_BYRAG_DOCS_*`)**: optionally fuses `byrag-rag` document evidence (`/api/retrieve` with optional `/api/passage` verification) into `/v1/memory/context` and `/v1/memory/retrieve` under a separate `data.documents` field.
3. **Enterprise account sync bridge (`AGENT_MEMORY_BYRAG_USER_SYNC_*`)**: propagates AMF admin user disable/enable (`is_active: false/true`) and bulk user sync to `byrag-rag` `/api/tenant/sync/users`, so offboarded users are also blocked from BY_RAG projected access (provided the bridge ran successfully).

```
Enterprise users / IAM scripts
        │  (JWT Bearer or x-agent-memory-service-key)
        ▼
┌─────────────────── AMF gateway (amf serve) ───────────────────┐
│  Auth + tenant/user scoping + user active-status enforcement  │
│  /portal/v1/admin/users/{disable,enable} · /byrag/sync-users  │
└──────────┬───────────────────────────┬────────────────────────┘
           │ /v1/memory/*              │ opt-in:
           │ (service key +            │ X-Byrag-Tenant-Key + X-Tenant-Id
           │  actor_user_id/role)      │ + X-Workspace-Id + X-Actor-User-Id
           ▼                           ▼
   ┌──────────────┐          ┌──────────────────────────────┐
   │  byrag-mem   │          │           byrag-rag          │
   │ (memory API) │          │ /api/retrieve (docs fanout)  │
   └──────────────┘          │ /api/tenant/sync/users (sync)│
                             └──────────────────────────────┘
```

- Full configuration reference: `docs/CONFIG_REFERENCE.md` ("BY_RAG integration")
- HTTP request/response schemas: `docs/API_REFERENCE.md` ("BY_RAG document fanout & account sync")
- Compose/env setup & BY_RAG corpus binding: `docs/FULL_STACK_DEPLOYMENT.md` and `docs/DEPLOYMENT_DOCKER.md`
- Prefer an MCP-native integration instead? Use BY_RAG's `byrag-mcp` `context_pack` MCP tool, which fuses `byrag-mem` + `byrag-rag` in BY_RAG itself.

#### Quick-start env table (all opt-in, off by default)

| Variable | Default | Purpose |
|---|---|---|
| `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED` | `false` | Enable doc fanout into `/context` and `/retrieve` |
| `AGENT_MEMORY_BYRAG_DOCS_URL` | unset | `byrag-rag` base URL (not `byrag-mem`) |
| `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` | unset | Shared key (`X-Byrag-Tenant-Key`) — matches `byrag-rag` `BYRAG_TENANT_PROJECTION_KEY` or a per-tenant key |
| `AGENT_MEMORY_BYRAG_DOCS_TIMEOUT_MS` | `2000` | Doc fanout timeout (clamped 100–15000 ms) |
| `AGENT_MEMORY_BYRAG_DOCS_TOP_K` | `5` | Doc fanout `top_k` (1–20) |
| `AGENT_MEMORY_BYRAG_DOCS_GRAPH_ENABLED` / `AGENT_MEMORY_BYRAG_DOCS_RERANK_ENABLED` | unset | Pin document graph expansion or reranking |
| `AGENT_MEMORY_BYRAG_GRAPH_WRITE_ENABLED` | `false` | Allow explicitly approved project facts to be published to the BY_RAG tenant graph |
| `AGENT_MEMORY_BYRAG_USER_SYNC_ENABLED` | `false` | Enable user status push to BY_RAG `/api/tenant/sync/users` |
| `AGENT_MEMORY_BYRAG_RAG_URL` | falls back to `AGENT_MEMORY_BYRAG_DOCS_URL` | `byrag-rag` base URL for account sync |
| `AGENT_MEMORY_BYRAG_USER_SYNC_TIMEOUT_MS` | `2000` | Per-batch sync timeout (clamped 100–15000 ms) |

Admin bridge endpoints: `POST /portal/v1/admin/users/disable`, `POST /portal/v1/admin/users/enable`, and `POST /portal/v1/admin/byrag/sync-users` (admin JWT or `x-agent-memory-service-key`).


AMF can optionally fuse document evidence from `byrag-rag` `/api/retrieve` (retrieval only — **never** `/api/query`, zero LLM calls) into `/v1/memory/context` and `/v1/memory/retrieve` responses under a separate `data.documents` field, leaving all existing memory fields unchanged:

| Env var | Default | Description |
|---|---|---|
| `AGENT_MEMORY_BYRAG_DOCS_FANOUT_ENABLED` | `false` | Must be explicitly truthy (`1`/`true`) to enable. |
| `AGENT_MEMORY_BYRAG_DOCS_URL` | unset | Base URL of `byrag-rag` (e.g. `http://byrag-api:8000`), **not** `byrag-mem`. |
| `AGENT_MEMORY_BYRAG_TENANT_PROJECTION_KEY` | unset | Sent as `X-Byrag-Tenant-Key` header (never logged or exposed in `Debug`). |
| `AGENT_MEMORY_BYRAG_DOCS_TIMEOUT_MS` | `2000` | Per-request timeout budget (clamped 100–15000 ms). |
| `AGENT_MEMORY_BYRAG_DOCS_TOP_K` | `5` | `top_k` sent to `/api/retrieve` (1–20). |

AMF sends `X-Tenant-Id`, `X-Workspace-Id` and `X-Actor-User-Id` from the **authenticated principal** for JWT callers (body overrides are ignored). If document retrieval fails, the default response preserves available memory and reports the document error. `require_documents=true` returns 424 unless `document_state` is `complete`. Requests stay within the authorized tenant.

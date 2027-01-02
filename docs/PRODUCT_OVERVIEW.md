# Product Overview

Agent-MemoryForge gives an agent continuity across sessions. It selects applicable preferences and decisions by identity, scope and time. An operator can trace the selection, correct a record and repeat the question. The [Chinese product and integration guide](AGENT_EVIDENCE.zh-CN.md) covers the full workflow.

The Rust `simple` profile works independently. The `byrag` profile delegates memory storage and search to `byrag-mem`, including optional vectors and reranking. Both profiles can enable BY_RAG document lookup and reviewed fact publication separately. The agent can ask one question. Memory informs continuity and scoped decisions. Document passages support citations. The application resolves conflicts using authority, time and applicability.

## What The Product Does

- Stores scoped agent memory across `tenant_id + workspace_id`.
- Retrieves relevant `preferences`, `semantic` facts (with optional inline
  entity relationships), and `stm` conversation summary chunks before an LLM call —
  **three memory tiers only**.
- Writes durable memory after useful work through explicit APIs or async
  distillation.
- Opens the portal on connection, calls and the memory library. Administration includes users, quotas, workspaces, MCP secrets and monitoring.
- Provides REST API integration and an official Python SDK so customers can keep
  their own agent orchestration stack.

## What The Product Is Not

- It is not the customer's only possible agent runtime.
- It is not a generic hosted MCP marketplace.
- It does not require customers to rewrite LangChain, LangGraph, OpenAI Agents,
  CrewAI, AutoGen, or custom agent systems.
- It does not use Redis, pgvector, or Neo4j as the authoritative memory store.

## Customer Scenarios

Good fits:

- Data warehouse or BI assistants that need dataset ownership, SLA, schema, and
  business decision memory.
- Support or success copilots that need tenant-specific procedures and customer
  preferences.
- Coding or operations agents that need project decisions across sessions (task
  progress belongs to the agent runtime's own session state, not to a memory tier).
- Multi-agent workflows that need shared workspace knowledge (`semantic`) and auditable artifacts (persisted by the agent runtime, e.g. `amf-task-graph` task-run JSON files).

Poor fits:

- A stateless chatbot that never needs durable state.
- A customer that only wants a tool router with no memory product.
- Workloads that require arbitrary tenant-provided local processes in a hosted
  SaaS environment.

## Product Surfaces

| Surface | Role | Customer contract |
| --- | --- | --- |
| Memory Service | Internal data plane | Scoped `/v1/memory/*`; keep private in production |
| Product Gateway | Public API/control plane | Auth, workspace routing, memory proxy, chat reference, portal APIs |
| Portal | Admin/customer UI | Users, quotas, workspaces, tools, secrets, monitoring |
| Official Python SDK | Integration client | Build memory context and write memory from customer agents |
| Reference runtime | Demo/test runtime | Optional proof environment, not required for customer agents |

## Tenant And Workspace Model

The product scope is `tenant_id + workspace_id`.

- A tenant is the enterprise/customer account.
- A workspace is the operational boundary inside that tenant, for example
  `dw_ops`, `support_cn`, or `platform_engineering`.
- Users are members of workspaces and can have workspace-specific quotas.
- Workspace MCP servers, secrets, tool policy, custom reference-agent prompts,
  and memory are all attached to explicit workspace records.

This is why customer agents should call the Gateway memory proxy or official
Python SDK with a workspace token/header instead of connecting directly to the
Memory Service.

There are three primary isolation levels:

1. **Tenant**: the enterprise/customer account boundary.
2. **Workspace**: the operational boundary inside a tenant.
3. **Actor/user**: the private memory boundary for `preferences` and `stm`.

RBAC, workspace membership, quota enforcement, usage accounting, encrypted MCP
secrets, and tool policy are governance controls layered on top of those data
boundaries.

## Integration Patterns

### Bring Your Own Agent

The expected enterprise integration is:

1. Customer agent receives a user request.
2. Agent calls the official Python SDK or Gateway memory APIs to build context.
3. Agent sends memory context plus the user request to its chosen LLM stack.
4. Agent writes facts (optionally with a `relationship`), preferences, or STM
   summary chunks after useful work. Task state stays in the agent's own runtime.

### Portal Reference Agent

The portal chat validates product behavior quickly:

- memory retrieval and context selection
- async distillation
- token/quota accounting
- workspace MCP configuration
- tool policy and routing behavior

It is intentionally simple. Production customers can use their own agent design.

### MCP

Remote HTTPS MCP servers are workspace configuration. Secrets are entered in the
portal and stored encrypted. Common presets include Context7, Neon, and
Supabase. Local stdio MCP is operator-only and not a normal tenant self-service
feature in hosted multi-tenant deployments.

## Memory Tiers

Agent-MemoryForge supports **exactly three memory tiers: `preferences`, `semantic`, `stm`**.

| Tier | Scope | Purpose | Example |
| --- | --- | --- | --- |
| `preferences` | Actor-private | Durable user preferences (upsert by `(user_id, key)`, native JSON value) | "Reply in Chinese for this user." (`output_language: "zh-CN"`) |
| `semantic` | Workspace-shared | Long-term facts, decisions, constraints, contracts; optional inline `relationship` | "finance_mrr refresh SLA is T+1 by 09:00." |
| `stm` | Actor-private | Conversation **summary chunks** over disjoint turn ranges (`covers_from_turn`..`covers_to_turn`) | "In this thread, the user is planning the DW migration." |

Access model:

- `preferences` and `stm` are private by actor unless the caller is an
  `admin`/`owner`/`system`/`service` actor.
- `semantic` is shared workspace knowledge.
- Automatic distillation is asynchronous. Chat requests enqueue extraction work;
  the worker decides what should become `stm` chunk summaries, `semantic` facts, or
  `preferences` based on grounded evidence and the configured policy.

> **Breaking change (removed tiers):** the old `wm` (working memory) and `graph`
> (`kg_relations` text-triple) memory tiers were removed. Writes/reads with `tier: "wm"` or
> `"graph"` (or `target: "wm"`/`"graph"`, or `/search` `tiers` containing them) return
> HTTP 422 `Unsupported tier: ...`; they are never silently stored into `stm` or `semantic`.
> - Task state / step-mode / plan progress now belongs to skills / agent runtime session
>   state and checkpointers (in AMF: built-in Agent step-mode state in conversation session
>   metadata; `amf-task-graph` persists task artifacts/snapshots to local task-run JSON
>   files), not a memory tier.
> - Entity relationships now live **inside** each `semantic` (or `stm`) record as the
>   optional `relationship` field `{"subject", "relation", "object"}` and are queryable via
>   the `entity` / `relation` search filters — there is no separate `graph` memory tier.
> - BY_RAG can use graph neighbors to locate real document passages. A reviewed project fact may be published to the tenant graph through an explicitly enabled schema check. Graph traversal stays outside memory recall.
> - `stats` now reports only `preferences`, `semantic`, `stm`, `ltm`
>   (`preferences + semantic`), `entries`, and `file_first` — the keys `wm`,
>   `knowledge_graph`, and `graph_enabled` are gone.
>
> See `docs/API_REFERENCE.md` for the canonical 11/15/15-key `data` schemas, bitemporal
> fields (`occurred_at`, `recorded_at`, `valid_from`, `valid_until`), point-in-time
> queries (`as_of`, `valid_at`), `supersedes`/`auto_supersede`, `exclude_recent_turns`,
> and `/context` `stable_prefix` / `dynamic_context`.

## Storage Roles

- Markdown workspace: authoritative memory truth (3 canonical tiers; legacy `wm/` and `graph/` files are ignored).
- SQLite FTS: local derived text index.
- Postgres/pgvector: production semantic vector index.
- Neo4j: BY_RAG's document knowledge graph backend (document-QA capability; not an AMF memory tier).
- Redis: runtime queue, conversation window, observability, and cache.

## Deployment Posture

Production should run:

- Gateway public, Memory Service private.
- `APP_ENV=production`.
- `AGENT_MEMORY_SERVICE_API_KEY` configured for gateway/worker/service calls.
- Strong, distinct `AUTH_JWT_SECRET`, `AUTH_REFRESH_TOKEN_HASH_SECRET`, and
  `PORTAL_SECRETS_KEY`.
- pgvector enabled for enterprise semantic search.
- async distillation worker enabled if automatic memory extraction is required.
- full-chain control endpoints disabled unless used by a trusted operator plane.

See [Architecture](ARCHITECTURE.md), [API Reference](API_REFERENCE.md), and
[Configuration Reference](CONFIG_REFERENCE.md).

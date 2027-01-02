# Memory Layer Slimming Guide

This project supports **exactly three memory tiers**: `preferences`, `semantic`, and `stm`.
Not every deployment needs all of them.

> **Breaking change:** the old `wm` (working memory) and `graph` (`kg_relation` Neo4j graph)
> memory tiers were removed. `POST /v1/memory/write` / `/read` with `tier: "wm"` or
> `"graph"` (or `/search` with explicit `tiers` containing them) returns HTTP 422
> `"Unsupported tier: ..."`; legacy `wm/` and `graph/` data on disk is ignored.

## Recommended default (lean but strong)

Keep these ON by default:

1. **STM summary chunks** (`stm`)
   - Purpose: cheap, stable recap of conversation history over disjoint, immutable turn
     ranges (`covers_from_turn`..`covers_to_turn`, e.g. `[1..5]`, `[6..10]`, `[11..15]`).
   - Used directly by context assembly, in chronological order oldest → newest.
   - Pass `exclude_recent_turns` so summaries never duplicate turns the Agent keeps verbatim.

2. **Semantic facts** (`semantic`)
   - Purpose: durable project/user facts, decisions, constraints, contracts, domain knowledge.
   - High ROI for recall with low token usage.
   - Entity relationships are stored **inline** inside each semantic record via the optional
     `relationship` field `{"subject", "relation", "object"}` — no separate graph tier.
     Single-valued relations (`hosted_in`, `deployed_in`, `reports_to`, `belongs_to`) can be
     kept current with `auto_supersede: true`; multi-valued relations (`depends_on`, `calls`,
     `uses`, ...) are never auto-superseded.

Optional, depending on your product goals:

3. **Preferences** (`preferences`)
   - Purpose: explicit, structured personalization (tone, format, default choices) as
     `key → native JSON value`, upserted per `(user_id, key)`.
   - Recommended if you want strong invariants; can be distilled asynchronously.
   - Deterministically sorted in `/v1/memory/context` → returned as `stable_prefix` for
     Prefix Cache-friendly prompt layout.

## Defer until proven

4. **Event history**
   - Prefer durable evidence (audit logs, traces, commits, tickets) rather than
     model-generated summaries.
   - Store searchable notes as `semantic` facts with provenance metadata.

## Not a memory tier anymore

- **Working memory / task state** (formerly `wm`): use the agent runtime's own session
  state, checkpointer, or skills. In AMF, built-in Agent step-mode state lives in
  conversation session metadata and `amf-task-graph` persists task artifacts/snapshots to
  local task-run JSON files — never to memory.
- **Knowledge graph over memory** (formerly `graph` tier / `kg_relations`): use the inline
  `relationship` field on `semantic`/`stm` records. (BY_RAG's document Neo4j knowledge graph
  for document QA is a separate capability.)

## Operational note

Async distillation is eventually consistent: the current completed turn may not immediately appear in long-term memory until the worker processes it.

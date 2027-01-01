# Memory Decision Policy

The product uses a two-layer memory policy.

## Context Selection

Context selection retrieves candidate memories with deterministic limits and
optional LLM planning. Code then filters unsafe entries before prompt injection.

The context builder expands the candidate window first, removes internal test
markers and synthetic entries, then truncates to the configured context budget.
This prevents noisy test data from crowding out real memories.

Memory context is assembled from **three canonical tiers only**: `preferences`,
`semantic`, and `stm`. The removed `wm` and `graph` memory tiers are never recalled;
`include_wm` / `include_graph` / `graph_top_k` on `/v1/memory/context` are legacy
accepted-and-ignored flags. `/context` returns `stable_prefix` (preferences, sorted by
key) separately from `dynamic_context` (query-ranked semantic facts + STM summary
chunks) so callers can place the cache-stable block in a Prefix Cache-friendly position.

## Distillation

Distillation uses an LLM only to propose `stm` summary chunks (`stm_summary`),
`semantic` facts (`semantic_facts[]`), and `preferences` (`preferences[]`). Service code
then rejects:

- test markers and synthetic seed data
- internal memory keys
- assistant guesses, suggestions, and assumptions
- candidates not grounded in the user's own messages

STM checkpoints are **immutable, append-only, non-overlapping chunk summaries** over
disjoint turn ranges (`[1..5]`, `[6..10]`, `[11..15]`), not overlapping rolling
summaries. Preferences and semantic facts may be persisted automatically when they are
grounded in the user's own message and pass deterministic safety filters. Manual
confirmation is reserved for deployments or fields that explicitly require approval.

Entity relationships are extracted inside `semantic_facts[].relationship` and
`stm_summary.relationship` (preferring `null` over guessing). There is no separate
`kg_relations` output list and no `wm` output list; the `graph` memory tier was removed.

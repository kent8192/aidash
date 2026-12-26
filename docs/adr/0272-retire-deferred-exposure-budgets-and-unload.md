---
status: accepted
---

# Retire deferred exposure byte budgets and `capability_unload`

Decided on 2026-12-26 for #2299. Amends [ADR 0011](0011-loaded-skill-bodies-stay-resident.md), [ADR 0188](0188-exposure-changes-are-appended-in-the-conversation-not-in-the-request-head.md), [ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md), and [ADR 0250](0250-retire-legacy-exposure-policy-in-favor-of-deferred-v1.md), and aligns with [ADR 0143](0143-the-only-brakes-on-agents-are-authority-consent-budgets-and-peoples-approvals.md), [ADR 0146](0146-a-limit-names-what-it-protects-counts-at-its-scope-and-says-so-when-hit.md), and [ADR 0245](0245-provider-responses-are-the-only-context-and-output-limits.md).

## Context

Under `deferred@1`, every Agent carried three configurable exposure budgets (`metadata_bytes: 4096`, `schema_bytes: 16384`, `skill_bytes: 32768`) and a mandatory `capability_unload` tool. When a conducted Subnode Participant received host-injected coordination tools such as `work_return` (~3 KB), those schemas counted against `schema_bytes`, preventing an Agent with the default 16 KiB budget from loading `shell` and `file_read` together and causing Agents with smaller budgets (such as 8 KiB) to fail before their first model call even though registration had succeeded.

Earlier work had already needed repeated exceptions around the same limits: manual Conductor budget bumps from 16 KiB up to 62 KiB, 64 KiB Office Skill tuning, and a `budget_exempt` carve-out for `Memory Lookup` in ADR 0241. Under ADR 0146 and ADR 0245, fixed per-Agent schema and Skill byte caps protect no real resource. Provider responses enforce model context limits, money Budgets (ADR 0143) bound spend, and on-demand loading itself keeps unused tool schemas and Skill bodies out of the initial request. On in-history routes (ADR 0188), hitting a local byte cap forced a Head Rebase and invalidated the prompt cache.

## Decisions

1. **Retire `schema_bytes`, `skill_bytes`, and `metadata_bytes` configuration settings.**
   - `ExposurePolicy::Deferred` serializes only as `{"version": "deferred@1"}`. New Agent registration and `aidash_agent_bindings_is_valid` reject the retired budget keys. A Registry migration prunes stored budget keys from Agent definitions, requests, and drafts, while historical immutable `BindingSnapshot` records decode those retired keys via `AgentBindings::from_stored` so active pre-0138 Runs survive upgrading to the new binary cleanly.
   - Coordinated cutover and rollback contract: deploy the new binary to all readers and workers before admitting new post-0138 `deferred@1` Runs (because newly admitted `deferred@1` snapshots omit `aidash.capability_unload` and pin `1.1.0` exposure declarations, which pre-0138 `BindingSnapshot::validate()` rejects). `registry/0138_retire_exposure_budgets_and_unload` reversal refuses rollback (SQLSTATE `55000`) once any post-0138 `1.1.0` Agent normalization (in `registry`, `registry_requests`, or `agent_drafts`) or post-0138 `deferred@1` Run (in `task_executions` or pre-0150 `runs`) exists. Idempotent registration replay compares canonical Agent definitions without server-owned `binding_normalization` so retrying a pre-0138 keyed registration with the stripped `deferred@1` config returns the original receipt while still rejecting altered user fields.
   - Remove `DeferredBudgets`, `Capability.budget_exempt`, `EXPOSURE_BUDGET_EXCEEDED`, registration single-item byte rejections, and unused schema/Skill budget headroom reserves.
   - Retain `ExposureUsage` (`metadata_bytes`, `schema_bytes`, `skill_bytes`, `exposed`) and `capability_describe.bytes` as measured sent-byte telemetry. Remove `capability_describe.budget`.
2. **Retire `capability_unload` and keep exposure append-only during ordinary turns.**
   - Remove `capability_unload` from `EXPOSURE_TOOLS`, active built-in seeding, new Tool registration (`declared_contract`), and Run execution (`PinnedResolver` and `exposure::catalog` skip retired `capability_unload` bindings in historical snapshots). Exposure becomes append-only (`capability_search`, `capability_describe`, `capability_load`), matching Claude Code and OpenAI Codex.
   - Leave `aidash_descriptor_is_valid` permissive for historical `aidash.capability_unload@1.0.0` storage rows so Cell moves, shared refreshes, and restores copy existing Tenant rows without CHECK constraint failures.
   - Remove `unloaded_eager`, `ExposureUpdate::Unload`, `EntryPlan.unavailable`, `EntryPlan.available_again`, `ExposureEntry.withdrawn`, and `ExposureEntry.available_again` from serialized output and OpenAPI schemas, while retaining backward-compatible deserialization for pre-0138 persisted `ExposureState` and `ExposureEntry` records (triggering a Head Rebase when non-empty historical `unloaded_eager` restores Eager tools).
3. **Use a deterministic 16 KiB three-tier unloaded capability index.**
   - Format hidden capabilities within a fixed `INDEX_BYTES = 16384` JSON-escaped UTF-8 byte ceiling so ordinary Agents (up to `MAX_BINDINGS = 128`) display every tool and Skill with its one-line summary.
   - If full summaries exceed 16 KiB, keep Skill summaries and drop Tool summaries (`<alias> [tool]`) so every tool alias stays visible alongside Skill trigger descriptions.
   - If that still exceeds 16 KiB, drop Skill summaries too (`<alias> [skill]`), and emit `<n> more — use capability_search` only when name-only entries themselves exceed 16 KiB.
4. **Evict dynamically loaded capabilities only during emergency overflow recovery.**
   - Ordinary proactive compaction keeps all loaded tools and resident Skill bodies intact (preserving ADR 0011).
   - After a provider rejection (`ContextOverflow`, `provider_input_too_large`, or `broker_request_body_too_large`), once history compaction and media reductions can shrink the request no further, evict dynamically loaded entries (`ExposureState.loaded`) oldest-first (FIFO) and trigger a Head Rebase before falling through to `ContextUnreducible`. On the final allowed provider retry (`retries_left <= 1`), evict all remaining dynamically loaded entries alongside minimal history compaction before dispatching that retry so no Run fails without trying a mandatory-only request (ADR 0245). Mandatory exposure and Eager bindings are never evicted.
5. **Narrow coordination tool schemas in the model-facing `ToolSpec` projection and rebase on mandatory changes.**
   - Keep Registry tool declarations and versions unchanged. Narrow model-facing `ToolSpec` outputs from the Participant's current Topology, carried live Work obligations, and Task Plan role: omit `work_return.independent_reading` outside isolated independent reading (where `narrow_work_return_spec` supplies it), omit `work_return.question` and its selector `not` block when the Participant cannot reach a Node Participant, omit `work_return.request_id` only when the Participant neither can receive an Ask in the current Topology nor holds an open Ask obligation (including migrated keyed Asks under ADR 0213), omit `work_return.result` and `continue_work` outside planned-Task Exit Points with named results, omit `pass.loop` outside outgoing `break/continue` Back Passes, hoist duplicate `queue_enqueue` subschemas into root `$defs`, and drop redundant UUID regex patterns on `queue_delivery_read` and `queue_delivery_decide`.
   - Share remote Execution Node `queue_delivery_read` and `queue_delivery_decide` injection between dispatch and `intrinsic_subnode_specifications` for every eligible Run, including remote Conductors.
   - On `InHistory` routes, trigger a Head Rebase when the non-Journal Mandatory tool set changes membership or schema digest, or when any head tool or folded lifecycle companion leaves the catalog, without adding new persisted fields to `HeadSnapshot` (keeping `ExposureState`, `HeadSnapshot`, and `ExposureEntry` bidirectionally rolling-upgrade compatible) and without falsely rebasing on Eager Conductor bindings such as `queue_wave_read` or folded lifecycle companions.

## Considered Options

- **Add `budget_exempt` to coordination tools while keeping `schema_bytes` and `skill_bytes`.** Rejected: keeps arbitrary byte caps that violate ADR 0146 and ADR 0245, forces ongoing carve-outs and manual budget tuning, and keeps budget-driven cache-busting Head Rebases alive.
- **Dynamically raise `schema_bytes` for Subnode Participants.** Rejected: exposes a runtime-mutated budget that diverges from the Agent definition while keeping the same arbitrary cap problem.
- **Drop loaded tools and Skills during ordinary proactive compaction.** Rejected: violates ADR 0011 by silently removing Skill instructions the Agent is actively following.

## Consequences

- Agents under `deferred@1` no longer fail at runtime due to host-injected coordination or Journal tools, and Conductor definitions no longer carry version-specific `schema_bytes` / `skill_bytes` bumps.
- Head Rebases now occur only for provider-owned tool loads, mandatory tool set or schema changes across Topology Migrations, or emergency overflow eviction.
- `capability_unload` disappears from `EXPOSURE_TOOLS` and new Tenant Registries, reducing every deferred Agent's permanent tool-schema footprint.

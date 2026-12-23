---
status: accepted
---

# Retire the legacy Exposure policy in favor of `deferred@1`

Decided on 2026-12-22 (tracked in #2136 and #2137). Amends [ADR 0012](0012-exposure-policy-is-part-of-the-agent-definition.md), supersedes [ADR 0014 (load state)](0014-load-state-source-follows-exposure-policy.md), and aligns with [ADR 0188 (exposure entries)](0188-exposure-changes-are-appended-in-the-conversation-not-in-the-request-head.md), [ADR 0203](0203-native-prompt-cache-goals.md), [ADR 0225](0225-select-a-pinned-skill-by-its-id-and-keep-its-digest-from-the-model.md), and [ADR 0241](0241-built-in-memory-uses-versioned-markdown-documents-in-postgresql-navigated-without-rag.md).

An Agent definition that omits `exposure` still defaults to the legacy immediate-exposure policy, while Preinstalled tools and the Built-in Memory tools of ADR 0241 require `deferred@1`. Keeping the legacy path active leaves newly registered Agents and `Tenant Configurator` behind, duplicates Skill load state across Run Skill records and `Run.context.exposure`, and keeps legacy `skill_list` / `skill_load` / `skill_read` contracts alive. However, cutting over before ADR 0188 in-history Exposure Entries are enabled (`#1487`) or before `capability_load` / `skill_asset_read` drop 71-character digest copying (`#1856`) would regress prompt cache reuse and Repeat Pauses.

## Decisions

- **Cutover prerequisites.** Retiring the legacy Exposure policy executes only after all three prerequisites hold:
  1. `!2003` (legacy Hindsight retirement) is merged or reconciled on `exposure.rs` and `bindings.rs`.
  2. `#1487` live probes enable in-history Exposure Entries (`IN_HISTORY_EXPOSURE_ROUTES`) on approved routes, or a measured end-to-end cost evaluation across small Agents, `Tenant Configurator`, and Load-heavy Agents confirms total verified task cost does not regress under head rebuild (accounting for the ADR 0188 / ADR 0115 cache-rewrite break-even of roughly `11.5 × H / S` steps on Claude).
  3. `#1856` lands so `capability_load` and `skill_asset_read` select Pinned Skills without requiring the model to copy a 71-character `sha256:` digest (matching ADR 0225).
- **`deferred@1` is the sole active Exposure policy.**
  - New Agent registrations explicitly write `{"version": "deferred@1"}` via `apply_definition_defaults` (ADR 0249). Explicit retired pins fail with `exposure_retired`.
  - Because registry migration `0098_prune_definition_fields.sql` already stripped explicit `"legacy@1"` strings into omitted `exposure`, stored definitions and Run snapshots from before cutover cannot be distinguished by a string pin alone. Cutover includes a PostgreSQL migration and explicit boundary checks so legacy snapshots fail cleanly with a typed error at the next step and never fall back silently (removing the error-swallowing legacy fallback in `crates/aidash-application/src/capabilities/skills.rs` and `crates/aidash-harness/src/agent.rs`).
- **Uniform `deferred@1` and Skill-only Agent bootstrap guarantee.**
  - Apply `deferred@1` uniformly to all Agents without an implicit small-Agent auto-`eager` heuristic that silently shifts exposure behavior when capabilities are added.
  - Require every Agent definition to provide either non-empty `instructions` or at least one `eager` instructional Skill, preventing a Skill-only Agent (whose `instructions` are empty) from starting its first inference without knowing its role or having its Skill truncated from the 4 KiB index.
- **Single Skill load-state store and legacy tool retirement.**
  - Remove current seeding and execution paths of `skill_list`, `skill_load`, and `skill_read`, and stop writing the Run Skill record's `loaded` flag; all Skill load state lives exclusively in `Run.context.exposure` (superseding ADR `0014-load-state-source-follows-exposure-policy.md`).
  - Update or retire every caller coupled to the legacy path together: `/api/executions/{id}/skills/*` HTTP endpoints and Web Skill UI, `web/src/agent-bindings.tsx`, Federation `DEFAULT_TOOLS` (`federation/tool_lists.rs`), PostgreSQL migrations (including stripping legacy `skill_*` entries from `remove_default`), Workbench legacy sandbox branches, and evaluation scripts (`fixed_task_runner.py`, `projection_evaluation.py`, `evaluate-capability-exposure.py`).
- **Budgets, UI controls, and `Tenant Configurator`.**
  - Retain default budgets (`metadata_bytes: 4096`, `schema_bytes: 16384`, `skill_bytes: 32768`), validated against small-window Task Models and concurrent Mandatory + Eager + largest deferred tool (with lifecycle companions) loads. Expose budget tuning and per-Binding `eager`/`deferred` controls under collapsible advanced settings in the Agent, Workbench, and Generation UIs.
  - Build a new version of `Tenant Configurator` through the shared defaults builder under `deferred@1`, marking its Guide Skill and primary workflow tools (`tenant_overview`, `catalog_review_approve`, `scratch_space_configure`, plus any guide-primary tools validated by measurement such as `browser_handover`, `tenant_secret_set`, and `setting_request`, with tuned budgets if needed) as `eager` and leaving the remaining tools (Browser suite, Sandbox, and infrequent administration tools) `deferred`. Update `configuration-guide.md` to document deferred capability lookup and remove stale Working Area instructions.

## Considered Options

- **Retire `legacy@1` immediately before `#1487` and `#1856`.** Rejected: with `IN_HISTORY_EXPOSURE_ROUTES` empty, every Load currently rebuilds the Request Head and drops cache reads to 0 (ADR 0188), and `capability_load` still invites digest-copying Repeat Pauses (ADR 0225).
- **Auto-promote small Agents to all-`eager` under `deferred@1`.** Rejected: an implicit byte-threshold rule causes a silent behavioral cliff when one Binding pushes an Agent over the threshold. Explicit `eager` Bindings plus `#1487` in-history delivery preserve predictable behavior and cache reuse.
- **Keep `legacy@1` alive for old snapshots.** Rejected: Aidash is undeployed; retaining dual Skill load state and three legacy Skill tools duplicates admission, REST, UI, Federation, and test surfaces (matching ADR 0144).

## Consequences

- Once prerequisites pass and cutover lands, every Agent (including `Tenant Configurator` and Built-in Agents) runs on one exposure contract (`deferred@1`) and one load-state store (`Run.context.exposure`).
- Existing `CONTEXT.md` definitions and operational docs (`registry-capabilities.md`, `registry-harness.md`) move from "omitted means legacy" to "`deferred@1` is the only active Exposure policy".
- `Tenant Configurator` receives a version bump so `system::seed` never mutates bytes of an existing `(id, version)` row.

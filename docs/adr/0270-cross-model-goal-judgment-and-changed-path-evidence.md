---
status: accepted
---

# Select a distinct Model Family for Goal judgment and include changed Task Layer paths in evidence

Amends [ADR 0161](0161-a-goal-judged-by-a-separate-model-replaces-the-completion-gate.md), [ADR 0211](deprecated/0211-evidence-for-a-work-queue-item.md), and [ADR 0238](0238-unified-goal-judgment-state-machine-and-evidence-gated-budgets.md).

When `goal_judge_model` was unset or removed, or when a Run executed under a Remote Grant, Goal judgment fell back silently to the working Agent's own model. Two models from the same vendor family share training blind spots, and the remote branch also contradicted the documented rule that the executing Tenant supplies and pays for the judge on federated work. In addition, the judge received command outcomes, Drive publications, and the compacted transcript, but could not see which files changed inside the Task Layer unless the working Agent chose to report them.

## Decisions

- **Executing Tenant judge resolution on remote Runs.** Remove the remote-authority short circuit in `judge_model` so Runs admitted under a Remote Grant resolve the executing Tenant's Goal judge settings, matching local Runs and `docs/features/goals.md`.
- **Normalized Model Family with optional Keyless declaration.** Derive a normalized `Model Family` identifier, such as `anthropic`, `openai`, `google`, `deepseek`, `qwen`, `meta`, or `mistral`, for Provider Catalog and Plan Connection models. Treat larger and smaller models from one vendor, such as Opus and Sonnet, as members of the same family. Add an optional `model_family` field to Keyless endpoint model definitions. A Keyless endpoint without `model_family` has an unknown family and does not satisfy a distinct-family check.
- **Ordered judge list and distinct-family policy.** Replace the singular `goal_judge_model` setting in Tenant Execution settings with an ordered `goal_judge_models` list of up to three approved models plus `require_distinct_judge_family`, which defaults to `false`. At judgment time, select the first candidate whose known `Model Family` differs from the working model's family. When no candidate has a distinct known family, enter `JudgmentHold` if `require_distinct_judge_family` is `true`. When `require_distinct_judge_family` is `false`, fall back to the first configured judge or the working model and record `same_family_judge: true` on the verdict, `Task Settlement`, and `Card`.
- **Observed Task Layer file-change summary in judge Evidence.** Include a host-observed summary of added, modified, and deleted paths in the Task Layer, with line or byte deltas within the existing 16 KiB system Evidence budget, before calling the Goal judge. Impose no deterministic ban on editing or deleting test files so legitimate test refactoring remains unrestricted while remaining visible to the judge.

## Considered Options

- **Enforce deterministic rules against test edits or removed assertions.** Rejected: valid refactoring and bug fixes often rewrite or replace obsolete tests, so rigid diff rules cause false rejections and do not fit non-coding tasks.
- **Always block execution when no distinct Model Family is configured.** Rejected as the default: a Self-hosted Tenant with credentials for only one provider must remain usable unless its administrator opts into `require_distinct_judge_family`.

## Consequences

- Tenants that register two model families in `goal_judge_models`, such as one Anthropic model and one OpenAI model, automatically cross-check work from either family without manual per-Task configuration.
- Same-family fallbacks remain auditable in `Task Settlement` and visible on the Kanban `Card`.

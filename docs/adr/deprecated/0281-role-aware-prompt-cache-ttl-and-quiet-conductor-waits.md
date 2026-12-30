---
status: superseded by ADR 0283
---

# Select explicit prompt-cache TTL by Stint role and drop Conductor ceiling wakes

Amends [ADR 0019](../0019-explicit-prompt-caching-is-an-agent-opt-in-pinned-per-run.md), [ADR 0115](../0115-prompt-caching-is-on-by-default-and-its-method-follows-the-route.md), and [ADR 0195](0195-a-waiting-conductor-wakes-only-for-its-tasks.md).

Note: Existing implementation comments and migrations reference this decision as ADR 0267 (renumbered to 0281 to avoid colliding with [ADR 0267](0267-tenant-apps-and-app-placements.md)).

ADR 0019 rejected the one-hour explicit prompt-cache TTL because a single-Agent Run usually took its steps within five minutes. Stints, waiting Conductors, and board Threads changed that workload. A Conductor carries a large stable prefix and routinely sleeps between five and sixty minutes while its team or Work Queue runs. On Anthropic routes, a five-minute write costs 1.25 times the base input price, a one-hour write costs 2.00 times, and a cache read costs 0.10 times, or 0.05 times on Claude Opus 5.5 and Sonnet 5.5. One wakeup between five and sixty minutes saves 1.15 to 1.20 times the prefix against a 0.75 extra write surcharge. The expected-wakeup break-even is 0.652 wakeups at 0.10 read cost and 0.625 wakeups at 0.05 read cost. Conversely, single-Stint workers and standalone Model Calls never sleep between steps and would lose 60 percent on every cache write under a blanket one-hour setting.

## Decisions

- **Role-based default Cache TTL with Agent override.** An Agent definition accepts an optional `prompt_cache_ttl` of `auto`, `5m`, or `1h`, defaulting to `auto`. Under `auto`, Aidash selects `1h` on routes that support extended explicit TTL for Runs whose placement expects cross-Stint waits: a Conductor, a board Participant, and a Participant with declared `ask` waits. Single-Stint workers, Work Queue Item execution seats without cross-Stint waits, and standalone Model Calls such as Goal judgment, compaction summaries, and memory operations use `5m`.
- **Route-safe resolution at Run admission.** Because a Task Model can be chosen per Task, Aidash resolves the effective Cache TTL against the effective model's route at Run admission and records it in the Cache Diagnostic. Routes that support only five-minute explicit markers or provider-automatic caching ignore an unsupported `1h` request without failing admission.
- **No quiet one-hour ceiling LLM wake on a waiting Conductor.** ADR 0195 woke a waiting Conductor after one hour of quiet execution with `reason: ceiling`. That wake landed right after a one-hour cache entry expired and forced a full cache rewrite even when no Task changed. Host-side stall and deadlock detection now runs through the 30-second Card reconciliation sweep and `WaitGraph` checks of [ADR 0240](0240-conductor-requests-typed-continuations-and-wait-permits.md). A waiting Conductor wakes only on actionable state changes, Conductor Requests, Duty observations, Interventions, or human input.

## Considered Options

- **Keep five-minute TTL everywhere.** Rejected: a single 5 to 60 minute team wait on a Conductor costs 2.50 times the prefix instead of 2.05 to 2.10 times, and repeated team wakes multiply the rewrite cost.
- **Use one-hour TTL for every Run.** Rejected: single-Stint workers and one-shot Model Calls pay 2.00 times instead of 1.25 times on writes with zero 5 to 60 minute reads.
- **Shorten the Conductor ceiling wake to 50 minutes to keep the cache warm.** Rejected: paying for an empty LLM turn every 50 minutes solely to refresh a cache entry wastes tokens when nothing requires a planning decision.

## Consequences

- `Cache Diagnostic` records the resolved `cache_ttl` alongside `breakpoints` and `resolution` so cost evaluations distinguish `5m` and `1h` writes.
- ADR 0195's `reason: ceiling` Conductor wake is removed for new Conductor admissions.

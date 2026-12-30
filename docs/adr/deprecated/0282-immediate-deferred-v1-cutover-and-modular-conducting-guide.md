---
status: superseded by ADR 0283
---

# Cut over immediately to `deferred@1` and split the Conducting guide into on-demand assets

Amends [ADR 0174](0174-a-conductor-settles-designs-and-judges-every-request-and-never-does-the-work.md) and [ADR 0250](../0250-retire-legacy-exposure-policy-in-favor-of-deferred-v1.md).

Note: Existing implementation comments and migrations reference this decision as ADR 0268 (renumbered to 0282 to avoid colliding with [ADR 0268](0268-reports-app-without-a-model.md)).

The Built-in Conductor accumulated about 56 KiB of eager Skill text in `aidash.conducting-guide` and 62 KiB of eager tool schemas. Most requests need only request clarification, Goal proposal, a split decision, and initial Topology or Task Plan dispatch. At the same time, ADR 0250 kept `ExposurePolicy::Legacy` and the legacy `skill_list`, `skill_load`, and `skill_read` tools in the tree pending `#1487` live route probes. Because Aidash is not yet deployed in production and development databases are recreated on breaking cleanups as in [ADR 0258](../0258-agent-results-are-typed-and-state-facts-not-orders.md), keeping the legacy Skill path alive adds dead code without protecting real deployments.

## Decisions

- **Immediate `deferred@1` cutover and legacy Skill reader removal.** Delete `ExposurePolicy::Legacy` and the `skill_list`, `skill_load`, and `skill_read` tools immediately, together with `#1856` digest-free selection on `capability_load` and `skill_asset_read`, without waiting on `#1487` route probes. Every Agent runs under `deferred@1`.
- **Compact core Conducting guide plus bundled `skill_asset_read` files.** Keep the resident `SKILL.md` of `aidash.conducting-guide` limited to core workflow rules: clarifying the request, writing the five-part Goal brief, applying a three-question split gate before adding Participants, and dispatching basic Topologies or Task Plans. Move specialized procedures such as Topology Migration, Breaker Hold recovery, downstream Work Queue acceptance, Graph View edits, and extended Back Pass examples into bundled Skill files read on demand with `skill_asset_read`. Reading a bundled file appends a tool result in conversation history and leaves the `system` Request Head unchanged, preserving the prompt cache across turns.
- **Defer rare Conductor tool schemas.** Keep only core read, discovery, Goal, basic Topology, Task Plan, handoff, reply, human-request, and outcome tools eager on the Conductor. Move specialized operations such as `task_plan_reject`, `task_plan_confirm`, `task_plan_observe`, `queue_wave_read`, `breaker_resume`, `team_stop`, and `playbook_save` to Discoverable capabilities loaded with `capability_load` when needed.

## Considered Options

- **Split the Conducting guide into separate `deferred@1` Skills loaded with `capability_load`.** Rejected: on routes without in-history Exposure Entries, loading a Skill rewrites `system` and causes a Head Rebase cache miss, whereas `skill_asset_read` never mutates `system`.
- **Keep `skill_list`, `skill_load`, and `skill_read` until `#1487` probes finish.** Rejected: no deployed database depends on `legacy@1`, and maintaining two Skill load-state paths complicates every Registry and Harness change.

## Consequences

- Typical Conductor Runs keep a much smaller resident Request Head and avoid `capability_load` head rewrites unless an exception workflow occurs.
- Earlier pinned Conductor versions in `INSTALLED` retain their historical definitions for test fixtures that explicitly reference them, or are pruned together when development databases are recreated.

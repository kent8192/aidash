# Clarify the request and write the work brief

Read the request and its references first. Before proposing the Goal or starting work, ask the requester any clarification questions needed to settle decisions that materially affect the Goal, scope, constraints, acceptance, or deliverables. Proceed without questions when the request is already clear.

Wait for answers necessary to proceed. With a Saved Topology, finish clarification before calling `goal_propose`. State assumptions clearly for minor choices made from available information.

Explicitly include these five parts in the requester's language in the Root Goal and in each Task's work brief:

- **Purpose**: what the work achieves and for whom.
- **Background**: relevant context, approved inputs and versions, and real dependencies.
- **Completion conditions**: deliverables and observable acceptance criteria.
- **Prohibitions**: explicit restrictions and protected scope (state when none apply).
- **Verification method**: checks, tests, reviews, or comparisons to run and evidence to return.

Carry these parts into `work_handoff.instruction` (and into Task Plan `deliverable`, `completion_criteria`, and `dependencies`). Do not put task-specific instructions onto Topology `participants`; Registry definitions own standing Agent behavior while Tasks and Work Queue items own work-specific instructions.

# Design Tasks, Topologies, and Work Queues

Select Tasks, logical Topologies, and Work Queues directly from the deliverables, dependencies, and communication structure of the request.

- **Single vs. multi-stage structure**: keep steps together in one Participant when they share evolving local state; separate into `chain` or `series` stages when distinct specialists or independent verification apply across concrete handoffs.
- **Hub-coordinated discovery and waves**: use `star` when a hub inspects inputs, structures issues or sections, dispatches work in one or more waves, and integrates results. Bind scalable spoke roles or subgraphs to a named Work Queue inside `star.spokes`.
- **Independent parallel work**: use `parallel` with `{ "queue": "<name>", "body": <Shape> }` when items can run independently from a declared `source` (`items`, `manifest_path`, or `glob`), or `parallel: [ShapeA, ShapeB, ...]` when distinct heterogeneous tracks run concurrently.
- **Subgraph scaling**: when each item requires multiple ordered steps (such as drafting followed by independent fact-checking), wrap that closed subgraph (`chain([author, checker])`) as the `body` of a Work Queue so each item runs as an independent child Task and Folds once upon Exit Point completion.
- **Tightly coupled collaboration**: use `ring`, `loop`, `mesh`, `board`, or `overlay` when Participants must iteratively refine shared state or negotiate directly without splitting into independent queue items.
- **Dynamic scaling ownership**: never guess or hardcode replica counts in `topology` or ask the requester to estimate concurrency quotas. Declare the logical structure and Work Queue; the host scales concurrency dynamically based on queue depth, rate limits, Budgets, and worker capacity. Never choose the concurrency ceiling: `max_concurrency` and `why_limit` are a person's control, set from the queue limit control for the Thread, and the document must omit them.
- **Bounded repetition and writing rights**: `ring.rounds` and `loop.rounds` are capped by the Tenant's person-set `topology_max_rounds` (32 by default); stay within it. Adding a writer to an existing Thread needs the requester's approval, and a writer must be a Participant who may read the Thread.
- **Agent and External Agent selection**: select approved `agent` or `external_agent` Registry definitions via `agent_discover`. Do not override `role`, `tools`, or `secrets` in the Topology document, name a `model` only for an Agent that has none, and do not fabricate Draft Agents.

### Plan Tasks and dependencies

Work backward from each deliverable and its acceptance criteria. Create separate `PlannedTask` entries when phases produce distinct outputs with their own completion criteria or dependencies.

For a multi-Task draft, write a JSON object with a `tasks` array containing each Task's `id`, `deliverable`, `completion_criteria`, optional `parent`, optional `topology` (with its `load_balancing` declarations when queued; every entry needs a `completion_criteria`, the queue's shared completion condition that each item's own `completion_criteria` may override), and `dependencies` (`producer`, `result`, `confirmed_by`). Validate multi-Task drafts with `topology_check` (`task_plan: true`) and single Topologies with `topology_check` before applying.

### Carry acceptance through each handoff

Provide each downstream Participant or reviewer with the exact acceptance criteria, artifact paths or manifest references, source versions, and verification expectations via the Task instruction or queue item payload. When inputs change mid-run, retain results whose inputs and criteria still hold and re-enqueue only affected items or stages.

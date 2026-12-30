---
status: accepted
---

# Agents share a Task and choose their work

A Task has one Goal and one outcome. Each Agent finds unfinished work,
announces what it is taking on and shares what it learns. An Agent can
leave while the Task, its budget and the results remain available to the
other participants.

The execution service admits Runs, enforces limits and records outcomes.
A change of participants must preserve the work already delivered, the
cost already incurred and the outcome of each external action.

[ADR 0284](0284-start-with-independent-workspaces-and-a-new-database.md)
sets the data boundary and compatibility policy.

## Starting a Task

The initial request supplies the first Goal. Start work immediately.
Agents can ask questions or propose a change. A substantive change needs
the Requester's agreement and creates a new Goal revision. Discussion
alone leaves the Goal intact.

Start with three participants by default. The Requester can choose a
different number from 1 through 1,024, and set `max_concurrency` up to
1,024 active Runs for the Task. Apply the Task's limits from the start.
Invite different perspectives on the same Goal. Participants can differ
in model, External Agent harness, Skills and Agent definition. A specialty
gives no authority to assign work or decide that the Task has succeeded.

An Agent can create a Task-local Agent for a particular problem. Use only
models, Skills and connections already available for that work. Creating
a specialist grants no new access, spending allowance or Slot. Apply the
same admission checks as for other help. Once the Task ends, only a
definition explicitly saved by a person is available for future Tasks.

## Shared work

Several Runs of the same Agent version may work concurrently. Each has
its own conversation and scratch files. Resuming a paused Run or recovering
after a process failure keeps its identity. Replacing an Agent starts a
new Run.

Agents discover work inside the Task. A Message can announce what a Run
is working on. Discovery creates no child Task. The Board selects Messages
from the same history used for conversation, so replies, attachments,
search and unread tracking refer to the same records.

A Run may publish an Artifact before it finishes. Publication makes that
version available to peers. Submission asks the Goal judge to assess it.
[ADR 0288](0288-publish-selected-results-and-judge-the-submitted-versions.md)
defines what peers and the judge can rely on.

## Participation and completion

An Agent can ask for help when it discovers more work. The host coalesces
duplicate requests and checks the Task's concurrency limit, remaining
Budget and available capacity before admitting another Run. An eligible
request waiting for a Slot counts toward demand even if all Workers have
stopped. Agents choose their own work. See the
[Work Claim rules](0286-work-claims-have-bounded-ownership.md).

After completing a contribution, an Agent can look for more work or
retire. An Agent with too much context can share its findings and results
and hand over before retiring. A stalled Run receives a warning before
the service reclaims its capacity. A Run waiting for a person gives up
its Slot and can resume later. Pod loss triggers recovery of the same Run.

Any participating Agent can submit a Completion Candidate. The independent
Goal judge assesses a given candidate once, even if multiple Runs submit it
concurrently. Compare the Goal revision and submitted versions again before
adopting a verdict. Once the Goal is met, stop new work and wind down the
remaining Runs. Neither an empty Board nor the departure of all Agents
establishes success.

If everyone retires, let any pending judgment finish. If the Goal remains
unmet and work is possible, admit fresh Runs to review the Board and
published Artifacts for missed work. Bound these attempts per Task and
keep the count across restarts and replacements. When the limit is reached,
ask the Requester how to proceed. Respect existing waits and spending
limits throughout. Waiting for a person requires no Slot.

A [Duty](0290-duties-deliver-events-to-ordinary-tasks.md) uses the same
Task entry point. An External Agent participates or acts as Goal judge
through the unified `Agent` definition and ACP adapter defined in
[ADR 0291](0291-unified-agents-and-shared-context-over-acp.md), with the
same rules for publication, access, spending and `Run Activity`
observability as an internal Model Run. `Dreaming` runs on an internal
Model from the Tenant Registry.
[ADR 0289](0289-connections-and-plugins-use-workspace-access.md) defines
how a Run uses Tenant Registry Connections and tests a Plugin.
The Task page exposes a live and chronological seek-bar `Graph View`
backed by Workspace-scoped `Run Activity`, Messages, Work Claims,
Artifacts and Goal judgments.

## Execution capacity

Kubernetes increases and decreases the available execution Slots as demand
changes. The lifetime of a Pod does not determine whether a Run has ended.
A reduction in capacity must preserve completed actions, costs and the
ability to recover interrupted work without repeating external effects.
[ADR 0287](0287-scale-execution-capacity-independently-of-participation.md)
describes demand, idle capacity and wake-up.

## Order of replacement

1. Mark the affected files and symbols against a fixed revision in a
   temporary inventory. Identify shared responsibilities, their callers
   and the regression cases that must survive. Commit these decisions on
   the implementation branch. Before deletion, freeze the measured
   [benchmark baseline](../evaluation/plugin-benchmark.md), its inputs,
   evaluator and pass criteria. Map the isolation, billing, secret handling,
   Egress shutdown and SSO guarantees to named regression cases.
2. Remove the retired behavior and its dedicated interfaces in bulk.
   Remove its vocabulary from the product, examples and instructions.
   Retain access checks until their replacements enforce the same
   isolation. Keep the inventory out of the released tree.
3. Build the replacement around the shared Task. Verify that two Agents
   can contribute, one can leave and another can finish using the exact
   result already shared. Check that the Task settles once and retains
   the full cost.

Removing the previous execution path first trades an intermediate working
build for a clean boundary. Only a complete, verified tree can be released.

## Acceptance

Run the [Plugin benchmark](../evaluation/plugin-benchmark.md) on the completed
replacement using the original workload and evaluation criteria. Read back
the delivered Plugin and verify its behavior. Record cost, completion
time and output quality.
Exercise Kubernetes scale-out and scale-in and check for lost progress,
duplicate effects and duplicate charges.

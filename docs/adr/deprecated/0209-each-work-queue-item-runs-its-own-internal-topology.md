---
status: deprecated
---

# Each Work Queue Item runs its own internal Topology

Amended by [ADR 0274](../0274-retire-mandatory-evidence-gates-and-add-bounded-delivery-follow-ups.md). Item Goals use written criteria. Recipients can ask the delivering Agent for missing work after settlement.

[ADR 0260](0260-applied-topology-carries-confirmed-plan-inputs-and-queued-revocations-hold.md) pins each attempt's `PinnedRevision` at `ItemDispatched`, reads immutable confirmed plan inputs from `AppliedTopology`, defers their Run Input admission past Independent Reading isolation, and places queues in Authority Hold on deferred revocation.

Amended by [ADR 0240](0240-conductor-requests-typed-continuations-and-wait-permits.md): a Work Queue Item Participant may submit a Conductor Request (`topology_request` or `conductor_ask`) linked through the Subnode Journal to the Card-scoped ledger; preserving the item's `pinned_document` (`continue_item`) is the default, while re-running an in-flight item under an updated Topology revision requires an explicit [ADR 0213](0213-the-conductor-plans-how-work-moves-between-topologies.md) Migration (`migrate_item`).

In the [OCR pilot](https://github.com/kent8192/aidash/issues/1536), two Readers read their pages. Neither could ask its Reviewer. Validation accepted the link, but the team had no delivered work for either Reader. A single shared inbox would let the first Reader consume the second page's review.

## Decisions agreed on 2026-12-12

[ADR 0207](0207-a-topology-is-its-written-threads-and-names-no-shape.md) defines the Work Queue boundary by membership. Each item runs the graph inside that boundary independently. Items share Participant definitions. Each has its own Threads, deliveries, outstanding Asks, replies, joins and Back Pass counts. Start a Participant only when work reaches it.

The ordinary [Topology rules](0175-a-team-is-a-topology-document-that-the-host-validates-whole.md) apply inside each item, including branching, joins, boards and Back Passes. An internal Pass continues the same item. Queues cannot nest and boards cannot cross the boundary. Admission, Thread writing rights and access checks still apply.

An Ask is optional. For a mandatory review, route the Reader's work through the Reviewer by Pass and give only the Reviewer a Pass to the Collector. With an optional Ask, the Reader can send its result directly to the Collector.

## Concurrency and capacity

The dynamic limit and the person's `max_concurrency` count running items. With one slot, a Reader can still ask its Reviewer. Both belong to the same running item. Charging a second slot would make the Reader wait for a slot it holds itself.

Include model responses and congestion signals from all Runs in each Item Task's tree in the queue's existing scaling policy. A throttled Reviewer can slow new dispatch. Reducing the limit leaves running items intact. Item outcomes do not control concurrency. Budget and Pod capacity checks still apply to the work that consumes those resources.

An item slot and an available Pod are separate resources. If a waiting Reader holds the only Pod the Reviewer can use, save the Reader's Task Layer and conversation, release resources that are safe to release, and resume the Reader on reply. If a live process prevents release, identify the holder and the missing capacity. Notify the Conductor if the wait cannot resolve.

## Crossing the boundary

- An upstream Pass hands off the work the sender holds as one item. The sender relinquishes that work.
- An upstream Participant uses `queue_enqueue` to submit a wave of independent items and receive its aggregate manifest.
- Both operations deliver each item to every entry connected by an enabled Pass from that sender. Two Readers comparing the same page receive branches of one item. Their join cannot consume a branch from another page. Reordering Threads cannot change who receives the work.
- For initial items from `load_balancing.source`, deliver each item to every queue entry that is also a Topology Entry Point. This applies equally to `items`, `manifest_path` and `glob`.
- An exit may ask an outside Participant through a declared Ask. Route the reply to the asking Participant in the originating item, even if several items ask the same expert. Refuse an outside Ask into the queue during validation. The target Participant alone cannot identify an item. Name the offending pair and suggest a Pass or `queue_enqueue` to submit new work.

### The Feeder's last submission

`queue_enqueue` defaults to `final: false`. The upstream caller keeps its work so it can submit another wave. With `final: true`, admitting the wave and handing off the caller's work happen together. If admission fails, the caller keeps the work. The submitter still receives the manifest. A Feeder with two pages can finish by submitting both in one final wave. It never needs a third item just to relinquish its work.

A Participant working inside an item cannot call `queue_enqueue`, even if its exit connects to another queue. It can propose new work to the upstream owner or continue the current work through a declared Pass or Back Pass.

## Passes between queues

A forward Pass from one queue's exit to another queue's entry creates a new item in the receiving queue when the sending item succeeds. The rule applies regardless of how the sending item entered the queue. Link the new item to its source item and original work. Each queue controls its own concurrency, Goals and failure handling.

A corrective Back Pass may run before the Goal is met. Record the correction as an intermediate step. Across queues it creates a new item and carries the original work identity and remaining rounds. For example, a translation review can send a page back to OCR for another reading. A fresh item ID cannot reset the loop limit. Only a successful Goal judgment and Fold allow final delivery.

If translation falls behind OCR, completed OCR items release their slots. The translation items wait in their own queue. When storage or Budget limits prevent admission, report the limiting resource and wait before admitting more work. Do not impose a fixed backlog count.

## Tasks and replies

The host manages one Item Task per Work Queue Item without a coordinating Agent. The Item Task owns the Goal and combined output. Each Participant that receives work has a child Task with its own [Task Layer](0180-each-task-writes-to-its-own-task-layer-and-folds-on-completion.md). A second request to the same Reviewer on the same page resumes that Participant Task with its history, files and previous findings.

Agents use their existing Bindings and authority. External Agents run through ACP. Another Node may receive work under the existing delegation rules in a two-party Thread. A Node cannot send work onward and may receive a Pass only as a Topology Exit Point. People participate through questions, approvals and information sharing, without receiving assigned work.

Participants use the ordinary team operations. `ask` waits for an answer. `work_return` answers the requester and leaves the Item Task open. `pass` transfers responsibility and `write_note` shares information without transferring work.

Each Ask has its own return address. When an expert holds multiple requests, the expert must identify the request being answered. Never apply one implicit reply to all of them. This narrows the general return rule in ADR 0175 for requests involving Work Queue Items. For example, an answer about page 2 can arrive first without waking the Reader of page 1.

Apply [Host Return](https://github.com/kent8192/aidash/issues/1524) inside the item when a Participant finishes successfully with a nonempty final answer but still holds work after the usual reminders. Return an unambiguous answer to its asker or use the sole eligible handoff route. Record that the host made the handoff. If the host would have to choose a recipient or route, fail the item. Never invent a submission or bypass a required review. A Participant that has already handed over all its work keeps the returned result as its output, and a final answer that adds to it is recorded with it, so the judge reads both (#2773).

## Files and conflicts

During work, Participants on the same Node exchange selected files as [Thread Attachments](0191-exchange-files-in-threads-and-retain-copies-in-node-drive.md). The recipient can import the exact bytes into its own Task Layer. Node Drive retains a copy under the existing access and publication rules. The Reviewer has no direct write access to the Reader's layer.

When the item meets its Goal, the host completes every Participant Task that is still held, including one whose Run has not begun, because that Task may hold the files of the seat's former one. It abandons a Participant Task that nobody has taken. Completed Participant Tasks Fold into the Item Task. Apply the ordinary Fold rules to concurrent changes to the same path. If they cannot merge, preserve both versions, record `fold_conflict` on the item and let siblings continue.

## Results and waves

Hold final results until every active branch has finished, every Ask has an answer and every join has settled. Judge the combined result against the Item Task's Goal, using the item's Completion Criteria when present and the queue's otherwise. Release the results to their respective downstream recipients only after the Goal is met and the item's Fold succeeds.

[ADR 0211](0211-evidence-for-a-work-queue-item.md) defines Item Evidence. The item's written criteria can replace the queue's wording. The queue's Evidence Requirements always apply, along with any the item adds. A Judgment Hold keeps the wave open and releases the item's slot once its work is safe.

Deliver each completed item's result along its declared downstream Passes as soon as it is ready. A Collector can start on page 2 while page 1 is still under review. Once a wave ends, return the [aggregate manifest](0193-work-queues-separate-dynamic-parallelism-from-topology-and-agents.md) to that wave's submitter. Concurrent submissions must keep their own recipients.

After delivery, each recipient can [verify an answered Ask and record its own decision](../0212-verifying-an-answered-ask-after-delivery.md). A Delivery Hold leaves the completed item and the wave manifest intact.

The host assigns a unique wave ID to each submission. The supplied wave name is a display name. Replaying the same operation returns the original wave without adding items or sending results twice. A new submission with the same name has a separate ID and recipient.

## Failure, recovery and cancellation

Try normal Run recovery first. For a recoverable infrastructure failure, retry only the affected Participant. Retain finished work and deliveries so a lost Reviewer does not cause another transcription. Keep the existing limit of three total attempts per item, including the first attempt. An external operation with an unknown outcome requires `NeedsReconciliation` before retry.

An unrecoverable Participant failure fails its item and cancels the remaining work in that item. Tell downstream recipients which item failed and why, so they can stop waiting for its output. Siblings continue under the existing consecutive-failure circuit breaker.

Cancelling a Participant Task cancels its item. Cancelling the Item Task stops all its Participants. Stopping a queue cancels its pending and running items. Cancelling the parent Task stops its queues. Stopping the Card stops the whole flow. Discard late replies to cancelled items. Cancelled items never Fold or send a success notice.

## Deadlock detection

Reject unavoidable circular waits during validation. At runtime, trace actual waits across queue boundaries, distinguishing each item, Participant and request. Include outstanding Asks, joins, downstream waits for results and [Task Dependencies](0177-tasks-choose-their-own-topologies-and-declare-dependencies.md). A declared Back Pass can make progress. Time spent waiting for capacity or a person alone does not establish a deadlock.

Refuse an operation that would close a wait cycle and explain the wait path to the caller. If a deadlock already prevents progress, stop the affected items and notify the Conductor with the blocking conditions so it can revise the Topology or Task Plan. The host must never drop an outstanding request or skip a required review to break a cycle.

## Topology changes

Pin the Topology revision when the item starts. Running items finish with that revision, including retries. Pending and newly submitted items start with the current revision. Completed results stand. For example, adding a Reviewer affects the pages still waiting to start. Revocations take effect immediately, even for a running item on an earlier revision.

Before accepting a revision, verify that every pending item can still start. Reject changes that would strand items, including removal of their queue. Identify the affected items so the Conductor can revise the plan or explicitly cancel them.

Keep Participants and Threads needed by an earlier revision available until the work that depends on them ends. If a Collector is removed, it can still receive results owed by running items. New work uses the new routes. Explicit cancellation and revoked authority take precedence.

The validator and runtime must agree on executable routes. If a route cannot run, explain which Thread and pair to change before accepting the Topology.

## Graph View and Replay

Graph View initially shows progress, concurrency, congestion and failures for each queue. Opening a queue shows its items with wave, item ID, status, attempt count and reason for waiting. Expand only the selected item to see its actual Topology, Participants, Asks, Passes, replies, joins, Back Pass rounds and outputs.

Replay reconstructs the revision and state at the selected time, including deliveries, replies, waits, retries, cancellations, completions and changes in concurrency. Check the viewer's current access before showing historical data.

## Conductor notifications

The Conductor can query progress without waking for each successful item, routine retry or isolated failure. Wake it when the circuit breaker trips, a deadlock needs intervention, a Topology Request arrives or the Task it oversees ends. Under ADR 0212, also wake it when a required acceptance needs a plan change. The wave manifest goes to its submitter. A wave ending alone does not require a planning decision.

## Acceptance for #1536

These checks describe the implementation required by this decision.

| Check         | Evidence required                                                                                                                                                                                                                                                                                                                   |
| ------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Domain        | Exercise branches, joins, circular waits and cross-queue corrections with a finite round limit. Prove item isolation and agreement between validation and execution for supported and rejected routes.                                                                                                                              |
| Server        | Interleave items and waves, including same-name submissions. Verify return addresses, Host Return, retry, cancellation, revision changes and recovery after a server restart. Check for missing and duplicate deliveries.                                                                                                           |
| Graph View    | Use Playwright to open an item, inspect its wait reason and history, and replay a revision change. Verify current access controls on historical data.                                                                                                                                                                               |
| Live OCR      | Recreate the pilot with a Feeder, Reader, Reviewer and Collector. Submit two distinct pages with `final: true` and run them concurrently. Verify that each Reader actually asks its own Reviewer, receives the correct response and delivers the reviewed result to the Collector once. The Feeder finishes with exactly two items. |
| Failure paths | Exercise a concurrency limit of one, a single available Pod, a delayed reply, a failed Participant and cancellation end to end. Verify that unaffected items progress, no result crosses items and no recipient waits for a result that cannot arrive.                                                                              |
| Regression    | Run a single-Participant queue and a Topology without queues through their normal entry points. Verify the results and completion behavior in both cases.                                                                                                                                                                           |

## Amendment on 2026-12-16 for placement contention

A busy Scratch Space can delay assignment of a Pod even when it has room.
Treat this as placement contention until a capacity check establishes a
shortage. Release the placement and its parent transaction before each
retry. Retry twice, about one second apart. If both attempts encounter
contention, persist the wait without needing the busy Space and return the
worker and database connections. Keep the slot of an already running item.
A pending item still reserves none. No failure attempt is spent.

Wake on release and check every five seconds for missed signals,
including after a restart.
In that Space choose the oldest eligible request. Retain the age of a
skipped request. Recheck eligibility and cancellation before placing it.
This order only governs placement. Work Queue selection and Tenant
fairness retain their own rules.

Show the reason in Graph View. Warn the operator about sustained waits,
group repeats and report recovery. Wake the Conductor when a decision is
needed. The deadlock rules above still require evidence of a cycle.
